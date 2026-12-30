//! The connections of one `sattach` to the nodes of its step, and its own streams. One loop
//! around `poll`, so that neither a quiet node nor a full pipe keeps the other side waiting.
//! A node never waits for us: what is not taken in time, it leaves out.

use std::collections::BTreeSet;
use std::fs::File;
use std::io::{self, Write};
use std::os::fd::{AsFd, BorrowedFd};
use std::os::unix::fs::FileExt as _;
use std::time::{Duration, Instant};

use purr_core::ids::JobId;
use purr_core::job::Exit;
use purr_core::step::{FromStep, Knock, ToStep, Watched};
use purr_net::Endpoint;
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::io::Errno;
use rustix::termios::{self, OptionalActions, Termios};

use super::Options;
use crate::complain;
use crate::ctl::Target;
use crate::launch::in_foreground;
use crate::reach;

/// How long a node may take to answer the knock.
const PATIENCE: Duration = Duration::from_secs(10);
/// How often the files of a step are looked at.
const LOOK: Duration = Duration::from_millis(200);
/// Unsent input beyond which nothing more is read.
const FULL: usize = 1 << 20;
/// How much of a file is shown from before we came.
const BEFORE: u64 = 4096;

/// Connects to a node and returns what it answers first.
pub(super) fn open(home: &Target, node: &str, knock: &Knock) -> io::Result<(Endpoint, FromStep)> {
    let conn = reach::connect(home, node)?;
    let mut end = Endpoint::new(conn.stream().try_clone()?)?;
    end.queue(knock);
    let until = Instant::now() + PATIENCE;
    loop {
        let sent = end.flush()?;
        if let Some(message) = end.take::<FromStep>().map_err(io::Error::other)? {
            return Ok((end, message));
        }
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        let mut wanted = PollFlags::IN;
        wanted.set(PollFlags::OUT, !sent);
        let mut fds = [PollFd::new(&end, wanted)];
        match poll(&mut fds, Timespec::try_from(left).ok().as_ref()) {
            Ok(_) | Err(Errno::INTR) => {}
            Err(e) => return Err(e.into()),
        }
        if !end.fill()? && end.buffered() == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
    }
}

struct Link {
    node: String,
    /// Gone once nothing more comes.
    end: Option<Endpoint>,
}

/// A file that tasks write to themselves.
struct Followed {
    file: File,
    at: u64,
    err: bool,
}

/// Where what is typed goes.
#[derive(Clone, Copy)]
enum Typed {
    All,
    /// To one task, over the connection of its node.
    Task(u32, usize),
    Nobody,
}

/// Puts the terminal back when the session ends, however it does.
struct Raw(Option<Termios>);

impl Drop for Raw {
    fn drop(&mut self) {
        if let Some(saved) = self.0.take() {
            let stdin = rustix::stdio::stdin();
            // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort termios restore in Drop
            let _ = termios::tcsetattr(stdin, OptionalActions::Drain, &saved);
        }
    }
}

pub(super) struct Session<'a> {
    options: &'a Options,
    job: JobId,
    /// Digits of the highest task number, for the labels.
    width: usize,
    /// The task whose line is not over, by stream.
    open_lines: BTreeSet<(bool, u32)>,
    worst: Exit,
    lost: bool,
    /// Nobody reads what we write any more.
    closed: bool,
}

impl<'a> Session<'a> {
    pub(super) fn new(options: &'a Options, job: JobId, watched: &Watched) -> Self {
        let tasks: u32 = watched.layout.iter().map(|n| n.tasks).sum();
        Self {
            options,
            job,
            width: tasks.saturating_sub(1).to_string().len(),
            open_lines: BTreeSet::new(),
            worst: Exit::default(),
            lost: false,
            closed: false,
        }
    }

    /// The exit status once the streams are over: that of the worst task.
    fn status(&self) -> i32 {
        match self.worst {
            Exit { code, .. } if code > 0 => code.into(),
            Exit { signal, .. } if signal > 0 => 128 + i32::from(signal),
            _ => i32::from(self.lost),
        }
    }

    fn write(&mut self, err: bool, data: &[u8]) {
        let written = if err {
            io::stderr().write_all(data)
        } else {
            let mut out = io::stdout().lock();
            out.write_all(data).and_then(|()| out.flush())
        };
        if let Err(e) = written {
            // A reader that went away is no reason to complain.
            if e.kind() != io::ErrorKind::BrokenPipe {
                complain!("sattach", "cannot write: {e}");
                self.lost = true;
            }
            self.closed = true;
        }
    }

    /// Output of a task, as the filters and `--label` have it.
    fn show(&mut self, err: bool, task: u32, data: &[u8]) {
        let only = if err {
            self.options.error
        } else {
            self.options.output
        };
        if only.is_some_and(|one| one != task) || data.is_empty() {
            return;
        }
        if !self.options.label {
            return self.write(err, data);
        }
        let width = self.width;
        // GUARDRAIL-ALLOW(DA-RS-UNTRUSTED-PREALLOC): owner=ALLOC-AUDIT reason=bounded by received output chunk data.len() + 16
        let mut labelled = Vec::with_capacity(data.len() + 16);
        for line in data.split_inclusive(|&b| b == b'\n') {
            if !self.open_lines.contains(&(err, task)) {
                labelled.extend_from_slice(format!("{task:>width$}: ").as_bytes());
            }
            labelled.extend_from_slice(line);
            if line.ends_with(b"\n") {
                self.open_lines.remove(&(err, task));
            } else {
                self.open_lines.insert((err, task));
            }
        }
        self.write(err, &labelled);
    }

    fn ended(&mut self, task: u32, exit: Exit) {
        self.worst = self.worst.worst(exit);
        if exit.code != 0 {
            complain!("sattach", "task {task} exited with exit code {}", exit.code);
        } else if exit.signal != 0 {
            complain!("sattach", "task {task} was ended by signal {}", exit.signal);
        }
    }

    /// Deals with a message. True if the node has said all it had to say.
    fn hear(&mut self, node: &str, message: FromStep) -> bool {
        match message {
            FromStep::Output { err, task, data } => self.show(err, task, &data),
            FromStep::TaskExit { task, exit } => self.ended(task, exit),
            FromStep::Skipped(bytes) if !self.options.quiet => {
                let why = "they were not read in time";
                complain!("sattach", "{bytes} bytes of output were left out: {why}");
            }
            FromStep::Ended { .. } => return true,
            FromStep::Refused(why) => {
                complain!("sattach", "{node}: {why}");
                self.lost = true;
                return true;
            }
            FromStep::Skipped(_)
            | FromStep::Waiting
            | FromStep::Granted { .. }
            | FromStep::Started
            | FromStep::Mpi(_)
            | FromStep::Took(_)
            | FromStep::Usage(_)
            | FromStep::Residents(_)
            | FromStep::Holder(_)
            | FromStep::Adopted
            | FromStep::Ready(..)
            | FromStep::Notified(_)
            | FromStep::StepUsage(_)
            | FromStep::MeasuredSteps(_)
            | FromStep::RankSlots(_)
            | FromStep::DebugPin(..)
            | FromStep::Watching(_)
            | FromStep::X11Open { .. }
            | FromStep::X11Data { .. }
            | FromStep::X11Close { .. } => {}
        }
        false
    }

    /// Takes what has come from a node.
    fn read(&mut self, link: &mut Link) {
        let Some(end) = &mut link.end else {
            return;
        };
        let open = matches!(end.fill(), Ok(true));
        let (mut over, mut broken) = (false, None);
        while !over && broken.is_none() {
            match end.take::<FromStep>() {
                Ok(Some(message)) => over = self.hear(&link.node, message),
                Ok(None) if open => break,
                Ok(None) => broken = Some(format!("Lost connection to node {}", link.node)),
                Err(e) => broken = Some(format!("{}: {e}", link.node)),
            }
        }
        if let Some(why) = broken {
            complain!("sattach", "{why}");
            self.lost = true;
            over = true;
        }
        if over {
            link.end = None;
        }
    }

    /// Passes on what the files have gained.
    fn catch_up(&mut self, files: &mut [Followed], task: u32) {
        for f in files {
            let len = f.file.metadata().map_or(f.at, |m| m.len());
            // One that was emptied starts again.
            f.at = f.at.min(len);
            while f.at < len && !self.closed {
                let mut data = vec![0; (len - f.at).min(64 << 10) as usize];
                match f.file.read_at(&mut data, f.at) {
                    Ok(n) if n > 0 => {
                        f.at += n as u64;
                        self.show(f.err, task, &data[..n]);
                    }
                    _ => break,
                }
            }
        }
    }

    /// Why a step whose tasks write for themselves cannot be joined.
    fn unreadable(&self, why: impl std::fmt::Display) -> i32 {
        complain!(
            "sattach",
            "StepId={}.{} cannot be joined: {why}",
            self.job,
            self.options.step
        );
        1
    }

    /// Opens what the tasks write to, a little before its end.
    fn followed(&self, files: &[(bool, String)]) -> Result<Vec<Followed>, i32> {
        if files.is_empty() {
            let why = "its tasks write straight to the terminal or pipe of its srun; start it with \
                       srun -l, or with PURR_ATTACHABLE=1, to join it";
            return Err(self.unreadable(why));
        }
        let open = |(err, path): &(bool, String)| {
            let cannot = |e: io::Error| self.unreadable(format_args!("cannot read {path}: {e}"));
            let file = File::open(path).map_err(cannot)?;
            let meta = file.metadata().map_err(cannot)?;
            if !meta.is_file() {
                return Err(self.unreadable(format_args!("{path} is not a file")));
            }
            let at = meta.len().saturating_sub(BEFORE);
            let at = after_a_line(&file, at).map_err(cannot)?;
            Ok(Followed {
                file,
                at,
                err: *err,
            })
        };
        files.iter().map(open).collect()
    }

    /// Where typed input goes: to everyone, to the task of `--input-filter`, or nowhere.
    fn typed(&self, watched: &Watched) -> Typed {
        if !watched.input {
            if !self.options.quiet && termios::isatty(rustix::stdio::stdin()) {
                let why = "what is typed here does not reach the tasks";
                complain!("sattach", "warning: {why}");
            }
            return Typed::Nobody;
        }
        match self.options.input {
            None => Typed::All,
            Some(task) => {
                let holds = |n: &purr_core::step::StepNode| {
                    (n.first_task..n.first_task + n.tasks).contains(&task)
                };
                let at = watched.layout.iter().position(holds);
                at.map_or(Typed::Nobody, |at| Typed::Task(task, at))
            }
        }
    }

    /// Joins every node of the step and follows it to its end.
    pub(super) fn run(
        mut self,
        home: &Target,
        knock: &Knock,
        names: &[&str],
        first: Endpoint,
        watched: &Watched,
    ) -> i32 {
        let mut files = match watched.files.as_deref().map(|f| self.followed(f)) {
            Some(Ok(files)) => files,
            Some(Err(status)) => return status,
            None => Vec::new(),
        };
        let mut first = Some(first);
        let mut links = Vec::new();
        for part in &watched.layout {
            let Some(&node) = names.get(part.rank as usize) else {
                continue;
            };
            let end = if part.rank == 0 {
                first.take()
            } else {
                match open(home, node, knock) {
                    Ok((end, FromStep::Watching(_))) => Some(end),
                    Ok(_) => {
                        eprintln!("sattach: Node {node}: no tasks running");
                        None
                    }
                    Err(e) => {
                        complain!("sattach", "{node}: {e}");
                        self.lost = true;
                        None
                    }
                }
            };
            // One without a connection keeps its place, for `--input-filter`.
            links.push(Link {
                node: node.to_owned(),
                end,
            });
        }
        let task = watched.layout.first().map_or(0, |n| n.first_task);
        let mut typed = self.typed(watched);
        let _raw = self.raw();
        // What came with the answer.
        for link in &mut links {
            self.read(link);
        }
        let stdin = rustix::stdio::stdin();
        let terminal = termios::isatty(stdin);
        let mut next_look = Instant::now();
        while !self.closed && links.iter().any(|l| l.end.is_some()) {
            if !files.is_empty() && next_look <= Instant::now() {
                self.catch_up(&mut files, task);
                next_look = Instant::now() + LOOK;
            }
            // A terminal is only read while we are in the foreground.
            let background = terminal && !in_foreground(stdin);
            let full = links
                .iter()
                .filter_map(|l| l.end.as_ref())
                .any(|e| e.backlog() >= FULL);
            let listen = !matches!(typed, Typed::Nobody) && !background && !full;
            let mut wanted: Vec<(BorrowedFd<'_>, PollFlags)> = Vec::new();
            let mut at = Vec::new();
            for (i, link) in links.iter().enumerate() {
                if let Some(end) = &link.end {
                    let mut flags = PollFlags::IN;
                    flags.set(PollFlags::OUT, end.backlog() > 0);
                    wanted.push((end.as_fd(), flags));
                    at.push(Some(i));
                }
            }
            if listen {
                wanted.push((stdin, PollFlags::IN));
                at.push(None);
            }
            let again = !files.is_empty() || background && !matches!(typed, Typed::Nobody);
            let timeout = again
                .then_some(LOOK)
                .and_then(|t| Timespec::try_from(t).ok());
            let mut fds: Vec<PollFd<'_>> = wanted
                .iter()
                .map(|(fd, flags)| PollFd::from_borrowed_fd(*fd, *flags))
                .collect();
            match poll(&mut fds, timeout.as_ref()) {
                Ok(_) | Err(Errno::INTR) => {}
                Err(e) => {
                    complain!("sattach", "poll: {e}");
                    return 1;
                }
            }
            let ready: Vec<(Option<usize>, PollFlags)> = fds
                .iter()
                .zip(at)
                .filter(|(fd, _)| !fd.revents().is_empty())
                .map(|(fd, at)| (at, fd.revents()))
                .collect();
            for (at, events) in ready {
                match at {
                    Some(i) => {
                        // A broken connection shows when it is read.
                        if events.contains(PollFlags::OUT)
                            && let Some(end) = &mut links[i].end
                        {
                            // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort flush on writable poll; broken link surfaces on read
                            let _ = end.flush();
                        }
                        if events.intersects(PollFlags::IN | PollFlags::HUP | PollFlags::ERR) {
                            self.read(&mut links[i]);
                        }
                    }
                    None => type_in(&mut links, &mut typed),
                }
            }
        }
        self.catch_up(&mut files, task);
        for (err, _) in std::mem::take(&mut self.open_lines) {
            self.write(err, b"\n");
        }
        self.status()
    }

    /// `--pty`: keys go to the task as they are typed.
    fn raw(&self) -> Raw {
        let stdin = rustix::stdio::stdin();
        if !self.options.pty || !in_foreground(stdin) {
            return Raw(None);
        }
        let saved = termios::tcgetattr(stdin).ok().filter(|saved| {
            let mut raw = saved.clone();
            raw.make_raw();
            termios::tcsetattr(stdin, OptionalActions::Drain, &raw).is_ok()
        });
        Raw(saved)
    }
}

/// Reads standard input once and queues it for the tasks that are to have it.
fn type_in(links: &mut [Link], typed: &mut Typed) {
    let mut buffer = vec![0; 64 << 10];
    let data = match rustix::io::read(rustix::stdio::stdin(), &mut buffer) {
        Ok(n) if n > 0 => {
            buffer.truncate(n);
            Some(buffer)
        }
        Err(Errno::AGAIN | Errno::INTR) => return,
        // End of input, or a terminal that cannot be read any more.
        _ => None,
    };
    let (message, one) = match (*typed, data) {
        (Typed::Nobody, _) => return,
        (Typed::All, Some(data)) => (ToStep::Stdin(data), None),
        (Typed::All, None) => (ToStep::StdinEnd, None),
        (Typed::Task(task, at), Some(data)) => (ToStep::StdinFor(task, data), Some(at)),
        (Typed::Task(task, at), None) => (ToStep::StdinEndFor(task), Some(at)),
    };
    if matches!(message, ToStep::StdinEnd | ToStep::StdinEndFor(_)) {
        *typed = Typed::Nobody;
    }
    for (i, link) in links.iter_mut().enumerate() {
        if let Some(end) = &mut link.end
            && one.is_none_or(|one| one == i)
        {
            end.queue(&message);
            // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort flush after queueing stdin; poll loop drains backlog
            let _ = end.flush();
        }
    }
}

/// The first line that begins at or after `at`, or `at` if the file starts there.
fn after_a_line(file: &File, at: u64) -> io::Result<u64> {
    if at == 0 {
        return Ok(0);
    }
    let mut window = [0; BEFORE as usize];
    let n = file.read_at(&mut window, at - 1)?;
    let line = window[..n].iter().position(|&b| b == b'\n');
    Ok(line.map_or(at, |end| at + end as u64))
}
