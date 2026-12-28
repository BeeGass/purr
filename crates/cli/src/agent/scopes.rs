//! `purr agent`: opening, showing and ending scopes, and the two processes that stay
//! around for one.

use std::os::fd::{AsFd, BorrowedFd};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use purr_conf::grammar;
use purr_core::msg::{ErrorCode, Reply, Request};
use purr_core::outcome::{self, Condition};
use purr_core::scope::{Cost, End, Limits, Race, ScopeView};
use purr_core::time::Span;
use purr_core::view::{Answer, ME, Query, ScopeFilter};
use purr_net::{Listener, gate, paths};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::process::{Pid, Signal};

use crate::args::Args;
use crate::ctl::{Controller, CtlError, Target};
use crate::json::Json;
use crate::launch::Signals;

use super::{Error, SCHEMA, launching, scope, within};

const USAGE: &str = "\
Usage: purr agent COMMAND
  start [NAME] [LIMITS] [--while PID] [--json]
              open a scope and print what a shell has to set to be in it
  run [sbatch options] [--wait TIME] [--tail SIZE] [SCRIPT | -- COMMAND...]
              submit a job, wait for it and print how it went, as one line of JSON
  run --cache git|dir:PATH --cache-context ID [options] -- COMMAND...
              share a pure result with identical inputs in this scope
  show [NAME] what scopes have spent and have left
  stop [NAME] end a scope and cancel its jobs
  resume NAME let a scope go on that was stopped after repeated failures
  gate DIR    a socket in DIR that reaches the controller only as the current scope

Limits of start: --gpu-hours H, --cpu-hours H, --jobs N, --rate N (submissions a minute),
--stop-after N (failures alike in a row), --lease TIME, --first-wins, --partition A,B.
Use --glob to expand wildcards into a fixed partition list when opening a scope.
--win-if NAME.OP.VALUE[:...] ends the scope on the first success meeting every test.
Names are below PURR_SCOPE. See docs/agents.md.
";

const START: &str = "gpu-hours= cpu-hours= jobs= rate= stop-after= lease= first-wins: \
win-if= partition= while= json: help:h version:V +glob:";

const PLAIN: &str = "json: help:h version:V";

/// How long the process of `--while` waits before it asks a controller again.
const RETRY: Duration = Duration::from_secs(1);

/// `purr agent`.
#[must_use]
pub fn run(mut args: Vec<String>) -> i32 {
    let command = if args.is_empty() {
        String::new()
    } else {
        args.remove(0)
    };
    match command.as_str() {
        "start" => start(args),
        "run" => super::hold(|| launching::run(&args)),
        "cache-exec" => super::content::execute(&args),
        "show" => super::hold(|| carry_out("show", args, show)),
        "stop" => super::hold(|| carry_out("stop", args, |args| end(args, true))),
        "resume" => super::hold(|| carry_out("resume", args, |args| end(args, false))),
        "gate" => super::answer(|| carry_out("gate", args, gate)),
        "keep" => keep(&args),
        "help" | "--help" | "-h" => {
            crate::emit(USAGE);
            0
        }
        _ => {
            eprint!("{USAGE}");
            1
        }
    }
}

/// Reads the arguments of a command, carries it out, and says why it failed if it did.
fn carry_out(
    command: &str,
    args: Vec<String>,
    body: impl FnOnce(&Args) -> Result<(), Error>,
) -> i32 {
    let name = format!("purr agent {command}");
    let args = match Args::command(&name, PLAIN, USAGE, args, &[]) {
        Ok(args) => args,
        Err(stop) => return stop.report(),
    };
    match body(&args) {
        Ok(()) => 0,
        Err(error) => {
            error.report(None);
            1
        }
    }
}

fn invalid(what: impl Into<String>) -> Error {
    Error::new(ErrorCode::Invalid.name(), what)
}

/// The one name on a command line, below the scope of this process.
fn named(args: &Args) -> Result<Option<String>, Error> {
    match &args.operands[..] {
        [] => Ok(None),
        [name] => Ok(Some(within(name))),
        _ => Err(invalid("One name at most")), // exhaustive-ok: slice pattern match
    }
}

fn connect() -> Result<Controller, Error> {
    Controller::connect().map_err(|why| Error::from(&why))
}

/// Makes a request about a scope.
fn ask(request: Request) -> Result<(), Error> {
    let reply = connect()?.request(request);
    match reply.map_err(|why| Error::from(&why))? {
        Reply::Refused(why) => Err(Error::refused(&why, None)),
        Reply::Failed(failed) => match failed.into_iter().next() {
            Some((_, why)) => Err(Error::refused(&why, None)),
            None => Ok(()),
        },
        Reply::Submitted { .. }
        | Reply::Estimate { .. }
        | Reply::Reserved(_)
        | Reply::Event(_)
        | Reply::Accounted(_)
        | Reply::Undone { .. }
        | Reply::Service(_)
        | Reply::Sweep(_)
        | Reply::Dispatch(_)
        | Reply::Federation(_)
        | Reply::Artifact(..)
        | Reply::TriggerSet(_) => Err(Error::from(&CtlError::Unexpected)),
    }
}

// --- start ------------------------------------------------------------------------------

/// What it prints is for `eval`, so unlike the other commands it says on standard error what
/// went wrong, unless JSON was asked for.
fn start(args: Vec<String>) -> i32 {
    let args = match Args::command("purr agent start", START, USAGE, args, &[]) {
        Ok(args) => args,
        Err(stop) => return stop.report(),
    };
    let json = args.has("json") || super::structured::enabled();
    match open(&args) {
        Ok(path) if json => {
            crate::emit(&Json::compact(|j| {
                j.str("schema", SCHEMA);
                j.str("scope", &path);
            }));
            0
        }
        // The names of scopes need no quoting.
        Ok(path) => {
            crate::emit(&format!("export PURR_SCOPE={path}\nexport PURR_AGENT=1\n"));
            0
        }
        Err(error) if json => {
            error.report(None);
            1
        }
        Err(error) => {
            let why = error.detail.as_deref().unwrap_or(&error.message);
            eprintln!("purr agent start: error: {why}");
            1
        }
    }
}

/// Opens the scope and returns its path.
fn open(args: &Args) -> Result<String, Error> {
    let path = match named(args)? {
        Some(path) => path,
        None => within(&made_up()?),
    };
    let mut limits = Box::new(limits(args)?);
    if limits.partitions.iter().any(|p| crate::glob::magic(p)) {
        let view = connect()?.cluster().map_err(|why| Error::from(&why))?;
        limits.partitions = crate::glob::partitions(&limits.partitions, &view).map_err(invalid)?;
    }
    let holder = match args.get("while") {
        Some(pid) => Some(process(pid)?.0),
        None => None,
    };
    ask(Request::OpenScope {
        path: path.clone(),
        limits,
    })?;
    if let Some(pid) = holder {
        leave_behind(&path, pid)?;
    }
    Ok(path)
}

/// A name that nobody else will come up with.
fn made_up() -> Result<String, Error> {
    let mut bytes = [0; 4];
    let got = purr_sys::os::random(&mut bytes);
    got.map_err(|e| Error::new(ErrorCode::Internal.name(), e.to_string()))?;
    Ok(format!("agent-{:08x}", u32::from_le_bytes(bytes)))
}

pub(crate) fn winning_rule<'a>(
    values: impl Iterator<Item = &'a str>,
) -> Result<Race, &'static str> {
    let conditions = values
        .flat_map(|word| word.split(':'))
        .take(outcome::MOST + 1)
        .map(Condition::parse)
        .collect::<Option<Vec<_>>>()
        .ok_or("--win-if takes NAME.OP.VALUE conditions separated by ':'")?;
    let race = Race::FirstMatch(conditions);
    race.check()?;
    Ok(race)
}

fn limits(args: &Args) -> Result<Limits, Error> {
    let bad = |name: &str, value: &str| invalid(format!("Invalid --{name} value: {value}"));
    let count = |name: &str| {
        let value = args.get(name);
        value
            .map(|v| v.parse::<u32>().map_err(|_| bad(name, v)))
            .transpose()
    };
    let hours = |name: &str| {
        let value = args.get(name);
        let span = |v: &str| {
            if v.ends_with(|c: char| c.is_ascii_alphabetic()) {
                return grammar::seconds(v)
                    .and_then(|n| i64::try_from(n).ok())
                    .filter(|n| *n < Span::UNLIMITED.secs())
                    .map(Span::from_secs)
                    .ok_or_else(|| bad(name, v));
            }
            let hours = v.parse::<f64>().ok();
            let hours = hours.filter(|h| h.is_finite() && *h >= 0.0);
            let span = hours
                .map(|h| h * 3_600_000.0)
                .filter(|ms| *ms < Span::UNLIMITED.0 as f64)
                .map(|ms| Span(ms as i64));
            span.ok_or_else(|| bad(name, v))
        };
        value.map(span).transpose()
    };
    let lease = args.get("lease");
    let lease = lease.map(|v| grammar::exact(v).map_err(|_| bad("lease", v)));
    let race = if args.has("win-if") {
        winning_rule(args.values("win-if")).map_err(invalid)?
    } else {
        args.has("first-wins").into()
    };
    Ok(Limits {
        gpu: hours("gpu-hours")?,
        cpu: hours("cpu-hours")?,
        jobs: count("jobs")?,
        rate: count("rate")?,
        failures: count("stop-after")?,
        lease: lease.transpose()?.filter(|l| !l.is_unlimited()),
        race,
        partitions: match args.get("partition") {
            Some(value) => {
                crate::glob::consent(value, args.has("glob")).map_err(invalid)?;
                purr_core::hostlist::patterns(value, 64, false)
                    .ok_or_else(|| bad("partition", value))?
            }
            None => Vec::new(),
        },
    })
}

/// The process with this id, which has to be there.
fn process(pid: &str) -> Result<(Pid, rustix::fd::OwnedFd), Error> {
    let found = pid.parse().ok().and_then(Pid::from_raw);
    let open = |pid| Some((pid, purr_sys::os::process_end(pid).ok()?));
    let none = || invalid(format!("There is no process {pid}"));
    found.and_then(open).ok_or_else(none)
}

// --- the process of `--while` -----------------------------------------------------------

/// Starts `purr agent keep`, which holds none of the caller's streams.
fn leave_behind(path: &str, pid: Pid) -> Result<(), Error> {
    let mut command = std::process::Command::new(purr_sys::os::this_program());
    command
        .arg0("purr")
        .args(["agent", "keep", path, &pid.as_raw_nonzero().to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .current_dir("/");
    let started = command.spawn();
    started.map(drop).map_err(|e| {
        let why = format!("Unable to start the process that keeps the scope: {e}");
        Error::new(ErrorCode::Internal.name(), why)
    })
}

/// Waits for the process to end, for something to arrive on `other`, or for `limit` to pass.
/// True if the process has ended.
fn ended(holder: BorrowedFd<'_>, other: Option<BorrowedFd<'_>>, limit: Option<Duration>) -> bool {
    let mut watched = vec![PollFd::from_borrowed_fd(holder, PollFlags::IN)];
    watched.extend(other.map(|fd| PollFd::from_borrowed_fd(fd, PollFlags::IN)));
    let limit = limit.map(|l| Timespec {
        tv_sec: l.as_secs() as i64,
        tv_nsec: l.subsec_nanos().into(),
    });
    while poll(&mut watched, limit.as_ref()) == Err(rustix::io::Errno::INTR) {}
    !watched[0].revents().is_empty()
}

/// Is in the scope for as long as the process lives and the scope is there.
fn keep(args: &[String]) -> i32 {
    let [path, pid] = args else {
        return 1;
    };
    // So that what ends the caller and its process group leaves this alone.
    // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort setsid; caller may already be session leader
    let _ = rustix::process::setsid();
    let Ok((_, holder)) = process(pid) else {
        return 0;
    };
    let home = Target::own();
    loop {
        // Nothing but that is ever sent, which is how the controller knows to close the
        // connection when the scope ends.
        let entered = home.enter(Some(path)).and_then(|mut ctl| {
            ctl.entered()?;
            Ok(ctl)
        });
        match entered {
            // The scope is over, or gone, and this with it.
            Err(CtlError::Refused(_)) => return 0,
            // Until the process ends or the controller closes the connection.
            Ok(ctl) => {
                if ended(holder.as_fd(), Some(ctl.conn().stream().as_fd()), None) {
                    return 0;
                }
            }
            Err(_) => {}
        }
        // Not at once again.
        if ended(holder.as_fd(), None, Some(RETRY)) {
            return 0;
        }
    }
}

// --- show, stop, resume, gate -----------------------------------------------------------

fn show(args: &Args) -> Result<(), Error> {
    let wanted = named(args)?.or_else(scope);
    let filter = ScopeFilter {
        uid: Some(ME),
        within: wanted.clone(),
    };
    let answer = connect()?.ask(Query::Scopes(filter));
    let Answer::Scopes(_, views) = answer.map_err(|why| Error::from(&why))? else {
        return Err(Error::from(&CtlError::Unexpected));
    };
    if let (true, Some(path)) = (views.is_empty(), wanted) {
        let code = ErrorCode::ScopeUnknown;
        return Err(Error::new(code.name(), code.text()).because(path));
    }
    for view in &views {
        crate::emit(&Json::compact(|j| line(j, view)));
    }
    Ok(())
}

/// One scope, as `agent show` writes it.
fn line(j: &mut Json, view: &ScopeView) {
    let (scope, limits) = (&view.scope, &view.scope.limits);
    let cost = |j: &mut Json, key: &str, cost: Cost| {
        j.obj(key, |j| {
            j.raw("gpu_s", super::seconds(cost.gpu.0));
            j.raw("cpu_s", super::seconds(cost.cpu.0));
        });
    };
    j.str("schema", SCHEMA);
    j.str("scope", &view.path);
    j.obj("limits", |j| {
        let spans = [
            ("gpu_s", limits.gpu),
            ("cpu_s", limits.cpu),
            ("lease_s", limits.lease),
        ];
        for (name, span) in spans {
            if let Some(span) = span {
                j.raw(name, super::seconds(span.0));
            }
        }
        let counts = [
            ("jobs", limits.jobs),
            ("rate", limits.rate),
            ("stop_after", limits.failures),
        ];
        for (name, count) in counts {
            if let Some(count) = count {
                j.raw(name, count);
            }
        }
        if limits.race != Race::None {
            j.raw("first_wins", true);
        }
        if let Race::FirstMatch(conditions) = &limits.race {
            j.str("win_if", &outcome::written(conditions));
        }
        if !limits.partitions.is_empty() {
            j.strs("partitions", &limits.partitions);
        }
    });
    cost(j, "spent", scope.spent);
    cost(j, "promised", view.promised);
    if limits.gpu.is_some() || limits.cpu.is_some() || limits.jobs.is_some() {
        j.obj("left", |j| {
            let rest = |budget: Span, spent: Span, promised: Span| {
                super::seconds(budget.0 - spent.0 - promised.0)
            };
            if let Some(gpu) = limits.gpu {
                j.raw("gpu_s", rest(gpu, scope.spent.gpu, view.promised.gpu));
            }
            if let Some(cpu) = limits.cpu {
                j.raw("cpu_s", rest(cpu, scope.spent.cpu, view.promised.cpu));
            }
            if let Some(jobs) = limits.jobs {
                j.raw("jobs", jobs.saturating_sub(view.pending + view.running));
            }
        });
    }
    j.obj("jobs", |j| {
        j.raw("pending", view.pending);
        j.raw("running", view.running);
        j.raw("succeeded", scope.succeeded);
        j.raw("failed", scope.failed);
    });
    if scope.in_a_row > 0 {
        j.raw("in_a_row", scope.in_a_row);
    }
    if scope.stopped {
        j.raw("stopped", true);
    }
    if let Some(at) = view.expires {
        j.raw("expires", at.secs());
    }
    if let Some((end, at)) = scope.ended {
        j.obj("ended", |j| {
            let why = match end {
                End::Stopped(uid) => {
                    j.raw("by", uid);
                    "STOPPED"
                }
                End::LeaseExpired => "LEASE_EXPIRED",
                End::Won(job) => {
                    j.raw("job", job);
                    "WON"
                }
                End::Unused => "UNUSED",
            };
            j.str("why", why);
            j.raw("at", at.secs());
        });
    }
}

/// `stop` and `resume`.
fn end(args: &Args, stop: bool) -> Result<(), Error> {
    let Some(path) = named(args)?.or_else(|| scope().filter(|_| stop)) else {
        return Err(invalid(if stop {
            "Which scope? Give a name"
        } else {
            "Which scope? A scope is resumed from outside, by its name"
        }));
    };
    ask(if stop {
        Request::EndScope(path)
    } else {
        Request::ResumeScope(path)
    })?;
    super::ok();
    Ok(())
}

fn gate(args: &Args) -> Result<(), Error> {
    let [dir] = &args.operands[..] else {
        return Err(invalid("The directory for the socket is needed"));
    };
    let Some(path) = scope() else {
        let why = "PURR_SCOPE is not set: the gate lets through what belongs to a scope";
        return Err(invalid(why));
    };
    // Better said now than to whoever uses the gate.
    connect()?.entered().map_err(|why| Error::from(&why))?;
    let socket = Path::new(dir).join("ctl.sock");
    let failed = |e: std::io::Error| {
        let why = format!("Unable to serve {}: {e}", socket.display());
        Error::new(ErrorCode::Internal.name(), why)
    };
    let listener = Listener::bind(&socket, 0o600).map_err(failed)?;
    let stop = Signals::watch(&[Signal::INT, Signal::TERM, Signal::HUP]).map_err(failed)?;
    let controller = paths::controller(&paths::find_run_dir());
    let job = super::surrounding_job();
    let served = gate::serve(listener, controller, path, job, stop.waker());
    // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort socket cleanup before returning served error
    let _ = std::fs::remove_file(&socket);
    served.map_err(failed)
}

#[cfg(test)]
mod tests {
    use purr_core::ids::JobId;
    use purr_core::scope::Scope;
    use purr_core::time::Time;

    use super::*;

    #[test]
    fn a_scope_is_one_line_with_what_is_left() {
        let limits = Limits {
            gpu: Some(Span::from_mins(60)),
            jobs: Some(4),
            lease: Some(Span::from_secs(90)),
            race: Race::FirstSuccess,
            ..Limits::default()
        };
        let spent = Cost {
            gpu: Span::from_mins(10),
            cpu: Span::from_secs(5),
        };
        let view = ScopeView {
            uid: 1000,
            path: "a/b".into(),
            scope: Scope {
                limits,
                spent,
                failed: 2,
                in_a_row: 2,
                ended: Some((End::Won(JobId(7)), Time::from_secs(100))),
                ..Scope::default()
            },
            promised: Cost {
                gpu: Span::from_mins(20),
                cpu: Span(0),
            },
            pending: 1,
            running: 1,
            attended: false,
            expires: None,
        };
        assert_eq!(
            Json::compact(|j| line(j, &view)),
            concat!(
                r#"{"schema":"purr/1","scope":"a/b","#,
                r#""limits":{"gpu_s":3600,"lease_s":90,"jobs":4,"first_wins":true},"#,
                r#""spent":{"gpu_s":600,"cpu_s":5},"promised":{"gpu_s":1200,"cpu_s":0},"#,
                r#""left":{"gpu_s":1800,"jobs":2},"#,
                r#""jobs":{"pending":1,"running":1,"succeeded":0,"failed":2},"in_a_row":2,"#,
                r#""ended":{"job":7,"why":"WON","at":100}}"#,
                "\n"
            )
        );
    }

    #[test]
    fn limits_are_read_from_the_line() {
        let read = |line: &str| {
            let args = line.split_whitespace().map(str::to_owned).collect();
            limits(&Args::command("x", START, USAGE, args, &[]).unwrap())
        };
        let all = "--gpu-hours 0.5 --cpu-hours=2 --jobs 3 --rate 4 --stop-after 5 --lease 90s \
                   --first-wins --partition a,b";
        let expected = Limits {
            gpu: Some(Span::from_mins(30)),
            cpu: Some(Span::from_mins(120)),
            jobs: Some(3),
            rate: Some(4),
            failures: Some(5),
            lease: Some(Span::from_secs(90)),
            race: Race::FirstSuccess,
            partitions: vec!["a".into(), "b".into()],
        };
        assert_eq!(read(all).unwrap(), expected);
        let won = read("--win-if loss.lt.0.5:stage.eq.done --win-if=score.ge.1").unwrap();
        let Race::FirstMatch(conditions) = won.race else {
            panic!("expected a race")
        };
        assert_eq!(
            outcome::written(&conditions),
            "loss.lt.0.5:stage.eq.done:score.ge.1"
        );
        assert_eq!(
            read("--first-wins --win-if=stage.eq.done").unwrap(),
            read("--win-if=stage.eq.done").unwrap()
        );
        assert_eq!(read("").unwrap(), Limits::default());
        assert_eq!(read("--lease 2").unwrap().lease, Some(Span::from_mins(2)));
        assert_eq!(
            read("--cpu-hours 2h30m").unwrap().cpu,
            Some(Span::from_mins(150))
        );
        assert_eq!(read("--partition p[1,2]").unwrap().partitions, ["p1", "p2"]);
        assert!(read("--glob --partition p*").is_ok());
        for wrong in [
            "--gpu-hours=1e90",
            "--partition=p*",
            "--partition=p1,,p2",
            "--gpu-hours=-1",
            "--cpu-hours=inf",
            "--jobs=x",
            "--lease=soon",
            "--win-if=score",
            "--win-if=tag.eq.OK:",
            "--win-if=x.gt.NaN",
            "--win-if=x.le.1::y.gt.2",
            "--win-if=stage.ne.",
            "--win-if=a.eq.yes --win-if=b.ge.bad",
        ] {
            assert_eq!(read(wrong).map_err(|e| e.code), Err("INVALID"), "{wrong}");
        }
    }
}
