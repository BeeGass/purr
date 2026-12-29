//! What can be done with a job by its id: ask how it is, wait for it, read what it printed,
//! cancel it.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{ErrorKind, Seek};
use std::path::Path;
use std::sync::Arc;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::Duration;

use purr_core::ids::JobId;
use purr_core::job::{Exit, Job, JobState};
use purr_core::msg::{ErrorCode, JobSel, Reply, Request, SignalScope};
use purr_core::spec::JobKind;
use purr_core::view::{JobFilter, JobsView};

use super::{cluster, failed, job, jobs};
use crate::args::Args;
use crate::ctl::{Controller, CtlError, Target};
use crate::facts::{self, Facts, People, Row, Stream, covers};
use crate::{agent, follow, sacct, scontrol, why};

/// Ends the command with a status after saying why.
macro_rules! or_end {
    ($result:expr, $end:expr) => {
        match $result {
            Ok(value) => value,
            Err(why) => return $end(why),
        }
    };
}

fn unknown(cmd: &str, sel: &JobSel) -> i32 {
    failed(cmd, format_args!("There is no job {sel}"))
}

// --- status -----------------------------------------------------------------------------

const STATUS: &str = "\
Usage: purr status [-M cluster] JOB

Prints all that is known about a job, waiting, running or over, as JSON. Its state is in
.jobs[0].job_state and its exit status in .jobs[0].exit_code.return_code.number.
";

/// `purr status`: the document of `scontrol show job --json`, or of `sacct --json` for a job
/// that is only on record.
#[must_use]
pub fn status(args: Vec<String>) -> i32 {
    const CMD: &str = "purr status";
    let read = Args::command(CMD, "clusters=M help:h version:V", STATUS, args, &[]);
    let args = or_end!(read, |stop: crate::Stop| stop.report());
    let sel = or_end!(job(CMD, &args), |stop: crate::Stop| stop.report());
    let home = or_end!(cluster(CMD, &args), |status| status);
    let known = home.connect().and_then(|mut ctl| {
        let filter = JobFilter {
            jobs: vec![sel.clone()],
            brief: true,
            ..JobFilter::default()
        };
        let there = ctl.jobs(filter)?.missing.is_empty();
        Ok((there, !ctl.look_up(vec![sel.clone()])?.jobs.is_empty()))
    });
    let (in_memory, on_record) = or_end!(known, |why| failed(CMD, why));
    let mut line: Vec<String> = Vec::new();
    line.extend(args.get("clusters").map(|c| format!("--clusters={c}")));
    if !agent::on() {
        line.push("--json".into());
    }
    if in_memory {
        line.extend(["show".into(), "job".into(), sel.to_string()]);
        scontrol::run(line)
    } else if on_record {
        line.push(format!("--jobs={sel}"));
        sacct::run(line)
    } else {
        unknown(CMD, &sel)
    }
}

// --- wait -------------------------------------------------------------------------------

const WAIT: &str = "\
Usage: purr wait [-M cluster] JOB...

Waits until these jobs are over. The exit status is 0 if all of them succeeded. Otherwise it is
that of the first in the list that did not: what the job itself returned, 124 if it ran out
of time, 137 if it ran out of memory, 143 if it was cancelled. Why it did not succeed, and
what would help, is printed on standard error.
";

/// The exit status of a job as that of a command that waited for it. A job that was stopped
/// for its time or its memory never looks like one that went well.
pub(crate) fn exit_status(job: &Job) -> i32 {
    match (job.state, job.exit) {
        (JobState::Completed, _) => 0,
        // As `timeout` has it, and as a shell has it for what the kernel killed.
        (JobState::Timeout, _) => 124,
        (JobState::OutOfMemory, _) => 137,
        (_, Exit { signal, .. }) if signal > 0 => 128 + i32::from(signal),
        (_, Exit { code, .. }) if code > 0 => code.into(),
        (JobState::Cancelled, _) => 143,
        _ => 1,
    }
}

/// Waits for jobs and returns their final records, by id. Those nobody knows anything about any
/// more are not among them.
fn ends(home: &Target, ctl: Controller, view: &JobsView) -> Result<BTreeMap<JobId, Job>, CtlError> {
    let over = view.jobs.iter().filter(|j| j.end.is_some());
    let mut ended: BTreeMap<JobId, Job> = over.map(|j| (j.id, Job::clone(j))).collect();
    let open = view.jobs.iter().filter(|j| j.end.is_none()).map(|j| j.id);
    follow::to_the_end(ctl, &|| home.try_connect(), open, |id, job| {
        ended.extend(job.map(|job| (id, job.clone())));
    })?;
    Ok(ended)
}

/// `purr wait`.
#[must_use]
pub fn wait(args: Vec<String>) -> i32 {
    const CMD: &str = "purr wait";
    let read = Args::command(CMD, "clusters=M help:h version:V", WAIT, args, &[]);
    let args = or_end!(read, |stop: crate::Stop| stop.report());
    let sels = or_end!(jobs(CMD, &args), |stop: crate::Stop| stop.report());
    let home = or_end!(cluster(CMD, &args), |status| status);
    let mut ctl = or_end!(home.connect(), |why| failed(CMD, why));
    let view = or_end!(ctl.look_up(sels.clone()), |why| failed(CMD, why));
    for sel in &sels {
        if !view.jobs.iter().any(|j| covers(sel, j)) {
            return unknown(CMD, sel);
        }
    }
    let ended = or_end!(ends(&home, ctl, &view), |why| failed(CMD, why));
    let named = |sel: &JobSel| {
        let jobs = view.jobs.iter().filter(|j| covers(sel, j));
        jobs.map(|j| j.id).collect::<Vec<_>>()
    };
    let mut status = 0;
    for id in sels.iter().flat_map(named) {
        let Some(job) = ended.get(&id) else {
            status = status.max(failed(
                CMD,
                format_args!("The result of job {id} is not known"),
            ));
            continue;
        };
        if agent::on() {
            or_end!(tell(&home, job), |why| failed(CMD, why));
        } else if job.state != JobState::Completed {
            eprint!("{}", said(&home, &JobSel::job(id)));
        }
        if status == 0 {
            status = exit_status(job);
        }
    }
    if agent::on() {
        agent::told();
    }
    status
}

/// The record of a job for a program, on a line of its own.
fn tell(home: &Target, job: &Job) -> Result<(), CtlError> {
    agent::write(&mut home.connect()?, &Arc::new(job.clone()))
}

/// What `purr why` says about a job.
pub(crate) fn said(home: &Target, sel: &JobSel) -> String {
    let said = home.connect().and_then(|mut ctl| why::told(&mut ctl, sel));
    said.unwrap_or_default()
}

// --- logs -------------------------------------------------------------------------------

const LOGS: &str = "\
Usage: purr logs [-f] [-e] [-M cluster] [filters] JOB

Prints what a job in the background has printed, one of purr batch or of sbatch.

  -f, --follow   wait for more, and for the job to start, until it is over
  -e, --error    what it wrote to standard error, if that has a file of its own

Use --indexed or any filter to read steps started with --indexed-logs.
      --step N         one numbered step
      --rank N         one task rank
      --node NAME      one node
      --stream NAME    stdout, stderr or both (default)
      --severity NAME  trace, debug, info, warn, error, fatal or unknown
      --grep REGEX     lines matching a regular expression
      --raw            omit tags and preserve the original bytes

What purr batch started is kept for two weeks after the last word of the job, in
~/.local/state/purr/logs. What purr run started has shown it where it was started.
";

/// How often it is looked whether there is more to read.
const LOOK: Duration = Duration::from_millis(200);

/// `purr logs`.
#[must_use]
pub fn logs(args: Vec<String>) -> i32 {
    const CMD: &str = "purr logs";
    let options = "clusters=M error:e follow:f help:h version:V +indexed: +step= +rank= +node= +stream= +severity= +grep= +raw:";
    let read = Args::command(CMD, options, LOGS, args, &[]);
    let args = or_end!(read, |stop: crate::Stop| stop.report());
    let selection = or_end!(
        crate::indexed::Selection::parse(&args),
        |stop: crate::Stop| stop.report()
    );
    let sel = or_end!(job(CMD, &args), |stop: crate::Stop| stop.report());
    let home = or_end!(cluster(CMD, &args), |status| status);
    let mut ctl = or_end!(home.connect(), |why| failed(CMD, why));
    let view = or_end!(ctl.look_up(vec![sel.clone()]), |why| failed(CMD, why));
    let people = People::default();
    let facts = Facts {
        view: &view,
        config: None,
        people: &people,
    };
    let job = match &view.jobs[..] {
        [] => return unknown(CMD, &sel),
        [job] => &**job,
        [first, .., last] => {
            let id = |job| facts.id_text(&Row { job, folded: None }, 0);
            let (first, last) = (id(first), id(last));
            return failed(
                CMD,
                format_args!("Which of {first} to {last}? One at a time"),
            );
        }
    };
    if let Some(selection) = selection {
        if job.spec.cred.uid != view.me {
            return failed(CMD, "indexed output belongs to the job owner");
        }
        return match selection.show(ctl, &home, job, &view.names.cluster) {
            Ok(()) => 0,
            Err(e) if e.kind() == ErrorKind::BrokenPipe => 0,
            Err(e) => failed(CMD, e),
        };
    }
    let stream = if args.has("error") {
        Stream::Err
    } else {
        Stream::Out
    };
    let pattern = facts::stream_pattern(job, stream);
    if pattern.is_empty() {
        let start = if job.spec.kind == JobKind::Alloc {
            "is a session"
        } else {
            "was not in the background"
        };
        let why = format!("Job {sel} {start}: what it printed was shown where it was started");
        return failed(CMD, why);
    }
    let path = facts.expand(job, &pattern);
    let shown = if args.has("follow") {
        read_on(&home, ctl, job, Path::new(&path))
    } else {
        File::open(&path).and_then(|mut file| show(&mut file))
    };
    match shown {
        Ok(_) => 0,
        Err(e) if e.kind() == ErrorKind::BrokenPipe => 0,
        Err(e) if e.kind() == ErrorKind::NotFound && job.start.is_none() => {
            let state = facts::state(job).0.to_ascii_lowercase();
            failed(
                CMD,
                format_args!("Job {sel} has printed nothing: it is {state}"),
            )
        }
        Err(e) => {
            let node = facts.batch_host(job).unwrap_or("another host");
            failed(
                CMD,
                format_args!("Cannot read {path} here, which job {sel} wrote on {node}: {e}"),
            )
        }
    }
}

/// Copies the rest of a file to standard output and returns how much that was.
fn show(file: &mut File) -> std::io::Result<u64> {
    std::io::copy(file, &mut std::io::stdout().lock())
}

/// Shows a file as it grows, until the job is over.
fn read_on(home: &Target, ctl: Controller, job: &Job, path: &Path) -> std::io::Result<u64> {
    let (over, ended) = mpsc::channel();
    let (id, home) = (job.id, home.clone());
    let open = job.end.is_none().then_some(id);
    std::thread::spawn(move || {
        let connect = || home.try_connect();
        // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort job-end watcher; channel signal below wakes reader
        let _ = follow::to_the_end(ctl, &connect, open, |_, _| {});
        // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=receiver may already have exited on file open error
        let _ = over.send(());
    });
    let (mut file, mut at, mut last) = (None, 0, false);
    loop {
        if file.is_none() {
            file = match File::open(path) {
                Ok(file) => Some(file),
                Err(e) if e.kind() == ErrorKind::NotFound && !last => None,
                Err(e) => return Err(e),
            };
        }
        if let Some(file) = &mut file {
            // A job that begins anew empties it.
            if file.metadata()?.len() < at {
                file.rewind()?;
                at = 0;
            }
            at += show(file)?;
        }
        // What was printed before the end is read after it is known.
        if last {
            return Ok(at);
        }
        last = !matches!(ended.recv_timeout(LOOK), Err(RecvTimeoutError::Timeout));
    }
}

// --- cancel -----------------------------------------------------------------------------

const CANCEL: &str = "\
Usage: purr cancel [-M cluster] JOB...

Ends jobs, whether they wait or run. What runs is asked to stop (SIGTERM), and killed if it does
not within half a minute.
";

/// `purr cancel`.
#[must_use]
pub fn cancel(args: Vec<String>) -> i32 {
    const CMD: &str = "purr cancel";
    let read = Args::command(CMD, "clusters=M help:h version:V", CANCEL, args, &[]);
    let args = or_end!(read, |stop: crate::Stop| stop.report());
    let jobs = or_end!(jobs(CMD, &args), |stop: crate::Stop| stop.report());
    let home = or_end!(cluster(CMD, &args), |status| status);
    let request = Request::Cancel {
        jobs,
        signal: None,
        scope: SignalScope::default(),
    };
    let reply = home.connect().and_then(|mut ctl| ctl.request(request));
    let refused = match or_end!(reply, |why| failed(CMD, why)) {
        Reply::Failed(refused) => refused,
        Reply::Refused(why) => return failed(CMD, why),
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
        | Reply::Artifact(_, _)
        | Reply::TriggerSet(_) => return failed(CMD, CtlError::Unexpected),
    };
    let mut status = 0;
    for (sel, why) in refused {
        match why.code {
            // What was wanted is the case.
            ErrorCode::AlreadyDone => eprintln!("{CMD}: job {sel} is over already"),
            ErrorCode::InvalidJobId => status = unknown(CMD, &sel),
            ErrorCode::AccessDenied
            | ErrorCode::InvalidPartition
            | ErrorCode::PartitionUnavailable
            | ErrorCode::PartitionAccess
            | ErrorCode::NodeConfig
            | ErrorCode::Memory
            | ErrorCode::Gres
            | ErrorCode::InvalidNodeName
            | ErrorCode::TimeLimit
            | ErrorCode::NodeCount
            | ErrorCode::Dependency
            | ErrorCode::Array
            | ErrorCode::TooManyJobs
            | ErrorCode::Pending
            | ErrorCode::BatchOnly
            | ErrorCode::NotRequeueable
            | ErrorCode::NotRunning
            | ErrorCode::NodeState
            | ErrorCode::NodeTransition
            | ErrorCode::JobState
            | ErrorCode::WrongUser
            | ErrorCode::Unsupported
            | ErrorCode::Invalid
            | ErrorCode::Internal
            | ErrorCode::Feature
            | ErrorCode::ScopeUnknown
            | ErrorCode::ScopeEnded
            | ErrorCode::ScopeStopped
            | ErrorCode::Budget
            | ErrorCode::ScopeJobs
            | ErrorCode::Rate
            | ErrorCode::ScopeRequired
            | ErrorCode::KeyReused
            | ErrorCode::Reservation
            | ErrorCode::ReservationAccess
            | ErrorCode::ReservationBusy
            | ErrorCode::InvalidAccount
            | ErrorCode::InvalidQos
            | ErrorCode::AccountingPolicy
            | ErrorCode::License
            | ErrorCode::PreferFeature
            | ErrorCode::Topology
            | ErrorCode::Rejected
            | ErrorCode::Authentication
            | ErrorCode::InvalidDeadline
            | ErrorCode::Credits => status = failed(CMD, format_args!("job {sel}: {why}")),
        }
    }
    if status == 0 && agent::on() {
        agent::ok();
    }
    status
}
