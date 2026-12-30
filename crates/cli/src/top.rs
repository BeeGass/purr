//! `purr top`: the cluster on one screen, for as long as it is watched. It shows what `squeue`,
//! `purr gpus` and `purr why` say, from the same code. The queue changes with the events of
//! the controller; what is measured rather than happens is read again every few seconds.

pub mod dashboard;
mod data;
mod draw;
mod keys;
mod model;
mod output;
mod term;
#[cfg(test)]
mod tests;

use std::collections::BTreeSet;
use std::io;
use std::os::fd::AsFd;
use std::time::{Duration, Instant};

use purr_core::hostlist;
use purr_core::time::Time;
use purr_net::poll::{Poller, Ready};
use rustix::io::Errno;
use rustix::process::Signal;
use rustix::termios::isatty;

use self::dashboard::{
    DashboardFilter, DashboardSnapshot, render_dashboard, render_dashboard_json,
};
use self::data::Source;
use self::keys::Key;
use self::model::{Command, Model, Screen};
use self::term::Terminal;
use crate::args::Args;
use crate::ctl::Target;
use crate::facts::People;
use crate::launch::Signals;
use crate::{Stop, multi, text};

const CMD: &str = "purr top";

const OPTIONS: &str =
    "clusters=M delay=d me: partition=p user=u state=s json: dashboard: help:h version:V";

const HELP: &str = "\
Usage: purr top [OPTIONS]

The queue, every GPU and the nodes that are out of service on one screen, for as long as it
is watched. Choose a job with the arrows and press enter for why it waits and for the end of
its output; c cancels it, h holds it and r releases it, after a question; / filters by name,
user or state; ? lists the keys.

  -d, --delay=SECONDS     how often what jobs and GPUs use is read again (default 3)
      --me                only your own jobs
  -M, --clusters=NAME     of this cluster
  -p, --partition=NAME    filter dashboard snapshot by partition
  -u, --user=USER         filter by login name or UID
  -s, --state=STATE       filter by job state or short code (e.g. R, PENDING)
      --dashboard         print one SSH-friendly headless dashboard snapshot and exit
      --json              print one JSON dashboard snapshot and exit

With NO_COLOR set there are no colours.
";

/// At least this long between two readings that events ask for.
const GAP: Duration = Duration::from_millis(500);
/// How often the output of an open job is read again.
const OUTPUT: Duration = Duration::from_secs(1);
/// How long what happened is shown at the bottom.
const NOTE: Duration = Duration::from_secs(5);
/// A sequence of the terminal that does not go on for this long is the ESC key.
const ESCAPE: Duration = Duration::from_millis(100);

/// Tokens of the poller.
const KEYS: u64 = 0;
const SIGNALS: u64 = 1;
const NEWS: u64 = 2;

struct Options {
    clusters: Option<String>,
    delay: Duration,
    me: bool,
    filter: DashboardFilter,
    json: bool,
    dashboard: bool,
}

fn parse(args: Vec<String>) -> Result<Options, Stop> {
    let args = Args::command(CMD, OPTIONS, HELP, args, &[])?;
    let fail = |m: String| Stop::error(CMD, m);
    if let Some(word) = args.operands.first() {
        return Err(fail(format!("unexpected argument '{word}'")));
    }
    let delay = match args.get("delay") {
        None => Duration::from_secs(3),
        Some(value) => purr_conf::grammar::seconds(value)
            .filter(|s| *s > 0)
            .map(Duration::from_secs)
            .filter(|d| Instant::now().checked_add(*d).is_some())
            .ok_or_else(|| fail(format!("Invalid delay: {value}")))?,
    };
    let me = args.has("me");
    let user = args
        .get("user")
        .map(str::to_owned)
        .or_else(|| me.then(|| rustix::process::getuid().as_raw().to_string()));
    Ok(Options {
        clusters: args.get("clusters").map(str::to_owned),
        delay,
        me,
        filter: DashboardFilter {
            partition: args.get("partition").map(str::to_owned),
            user,
            state: args.get("state").map(str::to_owned),
        },
        json: args.has("json"),
        dashboard: args.has("dashboard"),
    })
}

/// What goes on while the screen is shown.
struct Watch {
    source: Source,
    model: Model,
    delay: Duration,
    /// When to read everything again.
    due: Instant,
    /// Something has happened since the queue was read.
    stale: bool,
    /// When that was, and how long it took.
    read: (Instant, Duration),
    /// When to read the output of the open job again.
    output_due: Instant,
    /// The uid of whoever watches.
    own: u32,
    /// Bytes of the terminal that are not yet a whole key, and when they came.
    typed: Vec<u8>,
    typed_at: Instant,
    /// How far the controller's clock is ahead of ours, in milliseconds.
    skew: i64,
}

impl Watch {
    fn now(&self) -> Time {
        Time(text::now().0 + self.skew)
    }

    fn note(&mut self, words: String) {
        self.model.note = Some((words, Instant::now() + NOTE));
    }

    /// Reads the queue, the GPUs and the nodes.
    fn read_cluster(&mut self) {
        let started = Instant::now();
        match self.source.shot() {
            Ok(shot) => {
                self.skew = shot.now.0 - text::now().0;
                self.model.shot = shot;
                self.model.settle();
                self.stale = false;
            }
            Err(why) => self.note(why.to_string()),
        }
        let done = Instant::now();
        self.read = (done, done - started);
    }

    /// What the jobs on the screen use.
    fn read_usage(&mut self) {
        let mut nodes = BTreeSet::new();
        let rows = self.model.visible();
        for row in rows.into_iter().filter(|r| r.holds()) {
            nodes.extend(hostlist::expand(&row.nodes).unwrap_or_default());
        }
        self.model.used = self.source.usage(&nodes);
    }

    fn read_detail(&mut self) {
        let Some(id) = self.model.opened else {
            return;
        };
        match self.source.detail(id) {
            Ok(detail) => self.model.detail = Some(detail),
            Err(why) => self.note(why.to_string()),
        }
        self.output_due = Instant::now() + OUTPUT;
    }

    /// Reads what is due.
    fn refresh(&mut self) {
        let now = Instant::now();
        let tick = now >= self.due;
        let gap = GAP.max(self.read.1 * 5);
        let events = self.stale && now.duration_since(self.read.0) >= gap;
        if tick || events {
            self.read_cluster();
        }
        if tick {
            self.due = Instant::now() + self.delay;
            self.read_usage();
            if self.source.following().is_none() {
                let _ = self.source.follow();
            }
            if self.model.screen == Screen::Job {
                self.read_detail();
            }
        } else if self.model.screen == Screen::Job && now >= self.output_due {
            self.output_due = now + OUTPUT;
            if let Some(detail) = &mut self.model.detail
                && !detail.path.is_empty()
            {
                detail.output = output::tail(&detail.path);
            }
        }
        if self
            .model
            .note
            .as_ref()
            .is_some_and(|(_, until)| *until <= now)
        {
            self.model.note = None;
        }
    }

    /// Until the next thing to do, and at most the second after which the clock moves.
    fn timeout(&self) -> Duration {
        let now = Instant::now();
        let gap = GAP.max(self.read.1 * 5);
        let next = [
            Some(self.due),
            self.stale.then(|| self.read.0 + gap),
            (self.model.screen == Screen::Job).then_some(self.output_due),
            (!self.typed.is_empty()).then(|| self.typed_at + ESCAPE),
        ];
        let next = next.into_iter().flatten().min();
        let wait = next.map_or(OUTPUT, |t| t.saturating_duration_since(now));
        wait.min(Duration::from_secs(1))
    }

    /// Does what the keys ask. False to leave.
    fn typed(&mut self, keys: Vec<Key>, terminal: &mut Terminal) -> io::Result<bool> {
        for key in keys {
            if key == Key::Ctrl('z') {
                terminal.stop()?;
                continue;
            }
            match self.model.key(key, self.own) {
                None => {}
                Some(Command::Quit) => return Ok(false),
                Some(Command::Open(_)) => self.read_detail(),
                Some(Command::Act(action)) => {
                    let said = self.source.act(&action);
                    self.note(said);
                    self.due = Instant::now();
                }
            }
        }
        Ok(true)
    }

    /// Reads what the terminal has sent. False once it is gone.
    fn listen(&mut self, terminal: &mut Terminal) -> io::Result<bool> {
        let mut buffer = [0_u8; 256];
        match rustix::io::read(rustix::stdio::stdin(), &mut buffer) {
            Ok(0) => return Ok(false),
            Ok(read) => {
                self.typed.extend_from_slice(&buffer[..read]);
                self.typed_at = Instant::now();
            }
            Err(Errno::INTR | Errno::AGAIN) => {}
            Err(e) => return Err(e.into()),
        }
        let (keys, read) = keys::read(&self.typed, false);
        self.typed.drain(..read);
        self.typed(keys, terminal)
    }

    fn run(&mut self, terminal: &mut Terminal, signals: &Signals) -> io::Result<()> {
        let poller = Poller::new()?;
        poller.add(rustix::stdio::stdin(), KEYS, false)?;
        poller.add(signals, SIGNALS, false)?;
        let mut following = None;
        let mut ready: Vec<Ready> = Vec::new();
        loop {
            // A connection that was lost is gone from the poller with its descriptor.
            let news = self.source.following().map(|c| c.conn().stream().as_fd());
            let number = news.map(|fd| std::os::fd::AsRawFd::as_raw_fd(&fd));
            if let Some(fd) = news.filter(|_| number != following) {
                poller.add(fd, NEWS, false)?;
            }
            following = number;
            let size = term::size();
            let screen = draw::screen(&self.model, size.0, size.1, self.now());
            terminal.show(size, &screen)?;
            poller.wait(Some(self.timeout()), &mut ready)?;
            for event in &ready {
                match event.token {
                    KEYS => {
                        if !self.listen(terminal)? {
                            return Ok(());
                        }
                    }
                    SIGNALS => {
                        let came = signals.take();
                        let end = [Signal::INT, Signal::TERM, Signal::HUP, Signal::QUIT];
                        if end.into_iter().any(&came) {
                            return Ok(());
                        }
                        if came(Signal::WINCH) || came(Signal::CONT) {
                            terminal.forget();
                        }
                    }
                    NEWS => self.stale |= self.source.hear(),
                    _ => {}
                }
            }
            // An ESC that nothing followed is the key.
            if !self.typed.is_empty() && self.typed_at.elapsed() >= ESCAPE {
                let (keys, _) = keys::read(&self.typed, true);
                self.typed.clear();
                if !self.typed(keys, terminal)? {
                    return Ok(());
                }
            }
            self.refresh();
        }
    }
}

fn watch(target: Target, options: &Options) -> Result<(), String> {
    let failed = |e: io::Error| e.to_string();
    let mut source = Source::new(target);
    // The first answer before the terminal is taken, so that a missing controller is said as
    // everywhere else.
    let shot = source.shot().map_err(|e| e.to_string())?;
    let wanted = [
        Signal::INT,
        Signal::TERM,
        Signal::HUP,
        Signal::QUIT,
        Signal::WINCH,
        Signal::CONT,
    ];
    let signals = Signals::watch(&wanted).map_err(failed)?;
    let own = rustix::process::getuid().as_raw();
    let skew = shot.now.0 - text::now().0;
    let mut initial_filter = Vec::new();
    if !options.me
        && let Some(user) = options.filter.user.as_deref()
    {
        initial_filter.push(format!("u:{user}"));
    }
    if let Some(state) = options.filter.state.as_deref() {
        initial_filter.push(format!("s:{state}"));
    }
    let mut model = Model {
        shot,
        mine: options.me.then_some(own),
        filter: initial_filter.join(" "),
        ..Model::default()
    };
    model.settle();
    let now = Instant::now();
    let mut watch = Watch {
        source,
        model,
        delay: options.delay,
        // Soon, so that how busy the jobs are is known.
        due: now + Duration::from_secs(1),
        stale: false,
        read: (now, Duration::ZERO),
        output_due: now,
        own,
        typed: Vec::new(),
        typed_at: now,
        skew,
    };
    watch.read_usage();
    let color = std::env::var_os("NO_COLOR").is_none_or(|v| v.is_empty());
    let mut terminal = Terminal::enter(color).map_err(failed)?;
    let _ = watch.source.follow();
    watch.run(&mut terminal, &signals).map_err(failed)
}

fn snapshot_once(target: Target, options: &Options) -> Result<(), String> {
    use purr_core::job::JobState;
    use purr_core::view::{Answer, JobFilter, Query};

    let mut ctl = target.connect().map_err(|e| e.to_string())?;
    let cluster = ctl.cluster().map_err(|e| e.to_string())?;
    let mut jobs = ctl
        .jobs(JobFilter {
            states: vec![JobState::Pending, JobState::Running, JobState::Suspended],
            brief: true,
            ..JobFilter::default()
        })
        .map_err(|e| e.to_string())?;
    let ended = ctl
        .jobs(JobFilter {
            states: vec![
                JobState::Cancelled,
                JobState::Failed,
                JobState::Completed,
                JobState::Timeout,
                JobState::NodeFail,
                JobState::Preempted,
                JobState::OutOfMemory,
            ],
            brief: true,
            ..JobFilter::default()
        })
        .map_err(|e| e.to_string())?;
    jobs.jobs
        .extend(ended.jobs.into_iter().filter(|j| j.ending.is_some()));
    let stats = match ctl.ask(Query::Stats) {
        Ok(Answer::Stats(view)) => Some(*view),
        _ => None,
    };
    let people = People::default();
    let snapshot = DashboardSnapshot::from_views(
        &cluster,
        &jobs,
        stats.as_ref(),
        None,
        &people,
        &options.filter,
    );
    let rendered = if options.json {
        render_dashboard_json(&snapshot, &options.filter)
    } else {
        let width = if isatty(rustix::stdio::stdout()) {
            term::size().0
        } else {
            80
        };
        render_dashboard(&snapshot, &options.filter, width)
    };
    crate::emit(&rendered);
    Ok(())
}

/// Runs the command and returns its exit status.
pub fn run(args: Vec<String>) -> i32 {
    let options = match parse(args) {
        Ok(options) => options,
        Err(stop) => return stop.report(),
    };
    let target = match multi::single(CMD, options.clusters.as_deref()) {
        Ok(target) => target,
        Err(status) => return status,
    };
    if options.json || options.dashboard {
        return match snapshot_once(target, &options) {
            Ok(()) => 0,
            Err(why) => {
                crate::complain!(CMD, "{why}");
                1
            }
        };
    }
    let terminal = isatty(rustix::stdio::stdin()) && isatty(rustix::stdio::stdout());
    if !terminal || std::env::var_os("TERM").is_some_and(|t| t == "dumb") {
        crate::complain!(CMD, "it needs a terminal that can move the cursor");
        return 1;
    }
    match watch(target, &options) {
        Ok(()) => 0,
        Err(why) => {
            crate::complain!(CMD, "{why}");
            1
        }
    }
}
