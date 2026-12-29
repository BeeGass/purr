//! `purr agent run`: submits a job, waits for it, and says in one object how it went.

use std::sync::Arc;
use std::time::{Duration, Instant};

use purr_core::ids::JobId;
use purr_core::job::{Exit, Job, JobState, Reason};
use purr_core::msg::{ErrorCode, JobEvent, JobSel, Reply, Request};
use purr_core::view::{HistoryFilter, JobFilter};
use purr_net::ServerMsg;

use crate::ctl::{Controller, CtlError, Target};
use crate::facts::{self, Facts, People};
use crate::json::Json;
use crate::launch::{self, Cmd, Halt};
use crate::sbatch;

use super::Error;

/// The end of the output that the record keeps unless `--tail` says otherwise.
const TAIL: u32 = 8 * 1024;

/// How long to wait before a controller that went away is asked again.
const AGAIN: Duration = Duration::from_millis(200);

pub(super) fn run(args: &[String]) -> i32 {
    launch::status(go(args))
}

fn go(args: &[String]) -> Result<i32, Halt> {
    let mut job = sbatch::read(Cmd::AgentRun, args)?;
    // Nobody but this command wants the result, unless somebody joins it by its key.
    job.spec.tied = true;
    job.spec.tail = job.set.tail.unwrap_or(TAIL);
    job.prepare_cache()?;
    let limited = job.set.give_up.filter(|t| !t.is_unlimited());
    let until = limited.map(|t| Instant::now() + Duration::from_millis(t.0.max(0) as u64));
    let sbatch::Submitted {
        mut ctl,
        cluster,
        reply,
    } = job.submit(Cmd::AgentRun)?;
    let home = cluster.unwrap_or_else(Target::own);
    match reply {
        Reply::Submitted { job: id, known, .. } if !job.set.test_only => {
            let done = follow(&mut ctl, &home, id, known, until);
            done.and_then(|done| report(&mut ctl, done, known))
                .or_else(|error| {
                    error.report(Some(&id.to_string()));
                    Ok(1)
                })
        }
        Reply::Estimate {
            start,
            partition,
            nodes,
            cost,
            left,
            credits,
            ..
        } if job.set.test_only => {
            let quote = |j: &mut Json| {
                super::quote(j, start, &partition, &nodes, cost, left, credits);
                super::notes(j);
            };
            crate::emit(&Json::compact(quote));
            Ok(0)
        }
        Reply::Submitted { .. }
        | Reply::Estimate { .. }
        | Reply::Refused(_)
        | Reply::Reserved(_)
        | Reply::Failed(_)
        | Reply::Event(_)
        | Reply::Accounted(_)
        | Reply::Undone { .. }
        | Reply::Service(_)
        | Reply::Sweep(_)
        | Reply::Dispatch(_)
        | Reply::Federation(_)
        | Reply::Artifact(..)
        | Reply::TriggerSet(_) => {
            Error::from(&CtlError::Unexpected).report(None);
            Ok(1)
        }
    }
}

/// The next thing the controller says about the job, asking for it first if it has to be.
fn next(
    ctl: &mut Controller,
    job: JobId,
    watch: bool,
    until: Option<Instant>,
) -> Result<Reply, CtlError> {
    if let Some(until) = until {
        let left = until.saturating_duration_since(Instant::now());
        let limit = left.max(Duration::from_millis(1));
        ctl.conn().stream().set_read_timeout(Some(limit))?;
    }
    if watch {
        return ctl.request(Request::Watch(job));
    }
    match ctl.receive()? {
        ServerMsg::Reply(reply) => Ok(reply),
        ServerMsg::WrongVersion { .. }
        | ServerMsg::Answer(_)
        | ServerMsg::Done(_)
        | ServerMsg::Note(_)
        | ServerMsg::Token(_)
        | ServerMsg::SiteDirectory(_) => Err(CtlError::Unexpected),
    }
}

/// Watches the job to its end. The controller may be restarted meanwhile.
fn follow(
    ctl: &mut Controller,
    home: &Target,
    job: JobId,
    known: bool,
    until: Option<Instant>,
) -> Result<Arc<Job>, Error> {
    // A job that was there before has to be asked for; a new one is watched already.
    let mut watch = known;
    loop {
        match next(ctl, job, std::mem::take(&mut watch), until) {
            Ok(Reply::Event(JobEvent::Finished(done))) if done.id == job => {
                return Ok(Arc::from(done));
            }
            Ok(Reply::Event(JobEvent::Waiting(Reason::ScopeStopped))) => {
                let why = "the job waits for the scope to be resumed, and is cancelled unless \
                           somebody else waits for it";
                let code = ErrorCode::ScopeStopped;
                return Err(Error::new(code.name(), code.text()).because(why));
            }
            // It ended long enough ago to be only on record.
            Ok(Reply::Refused(why)) => {
                return record(ctl, job).ok_or_else(|| Error::refused(&why, None));
            }
            Ok(_) => {}
            Err(_) if until.is_some_and(|t| Instant::now() >= t) => {
                let standing = standing(home, job).unwrap_or_default();
                let why = format!(
                    "{standing}a job of this command's own is cancelled unless somebody else \
                     waits for it"
                );
                return Err(Error::new("WAIT_TIMEOUT", "Gave up waiting for the job").because(why));
            }
            // The scope is over, or the controller was replaced by another version.
            Err(why @ (CtlError::Refused(_) | CtlError::Version(_))) => {
                return Err(Error::from(&why));
            }
            // It went away, and comes back knowing the job.
            Err(_) => {
                std::thread::sleep(AGAIN);
                if let Ok(new) = home.try_connect() {
                    (*ctl, watch) = (new, true);
                }
            }
        }
    }
}

/// What a job was doing that was waited for in vain, to tell a full cluster from a broken one:
/// `it was still pending (Resources); `.
fn standing(home: &Target, job: JobId) -> Option<String> {
    let mut ctl = home.try_connect().ok()?;
    let limit = Some(Duration::from_secs(1));
    ctl.conn().stream().set_read_timeout(limit).ok()?;
    let filter = JobFilter {
        jobs: vec![JobSel::job(job)],
        brief: true,
        ..JobFilter::default()
    };
    let view = ctl.jobs(filter).ok()?;
    let job = view.jobs.first()?;
    let state = facts::state(job).0.to_ascii_lowercase();
    Some(if job.state == JobState::Pending {
        format!("it was still {state} ({}); ", facts::reason(job))
    } else {
        format!("it was still {state}; ")
    })
}

/// The record of a job that is over and no longer in memory.
fn record(ctl: &mut Controller, job: JobId) -> Option<Arc<Job>> {
    let filter = HistoryFilter {
        jobs: vec![JobSel::job(job)],
        ..HistoryFilter::default()
    };
    let view = ctl.history(filter).ok()?;
    view.jobs.last().filter(|j| j.end.is_some()).cloned()
}

/// Writes the object about a job that is over and returns its exit status as ours.
fn report(ctl: &mut Controller, done: Arc<Job>, known: bool) -> Result<i32, Error> {
    // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort clearing of read timeout; following query reports I/O errors
    let _ = ctl.conn().stream().set_read_timeout(None);
    write_result(ctl, &done, Some(known)).map_err(|why| Error::from(&why))?;
    // The exit status is the job's, and there is nothing more to say about it.
    super::told();
    Ok(status(&done))
}

/// Writes the object about a job that is over.
pub(crate) fn write(ctl: &mut Controller, done: &Arc<Job>) -> Result<(), CtlError> {
    write_result(ctl, done, None)
}

fn write_result(
    ctl: &mut Controller,
    done: &Arc<Job>,
    known: Option<bool>,
) -> Result<(), CtlError> {
    super::structured::ended(done);
    // For the names of partitions and nodes.
    let filter = JobFilter {
        jobs: vec![JobSel::job(done.id)],
        brief: true,
        ..JobFilter::default()
    };
    let mut view = ctl.jobs(filter)?;
    view.jobs = vec![Arc::clone(done)];
    let cluster = super::nodes_for_shares(ctl, &view)?;
    let people = People::default();
    let facts = Facts {
        view: &view,
        config: None,
        people: &people,
    };
    let ended = (done.reason == Reason::ScopeEnded).then(|| {
        let code = ErrorCode::ScopeEnded;
        Error::new(code.name(), code.text())
    });
    crate::emit(&Json::compact(|j| {
        super::job(j, done, &facts, cluster.as_ref());
        if let Some(digest) = done.spec.content_key() {
            j.str("content_key", digest);
            if let Some(known) = known {
                j.raw("shared", known);
            }
        }
        if let Some(error) = &ended {
            error.member(j);
        }
        super::notes(j);
    }));
    Ok(())
}

/// The exit status of the job as ours: its exit code, 128 and its signal, or 1 if it has no
/// result.
fn status(job: &Job) -> i32 {
    match (job.state, job.exit) {
        (JobState::Completed, _) => 0,
        (_, Exit { signal: 0, code: 0 }) => 1,
        (_, Exit { signal: 0, code }) => code.into(),
        (_, Exit { signal, .. }) => 128 + i32::from(signal),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_exit_status_is_the_jobs() {
        let job = |state, code, signal| {
            let mut job = crate::facts::fixture::job(1, state);
            job.exit = Exit { code, signal };
            status(&job)
        };
        assert_eq!(job(JobState::Completed, 0, 0), 0);
        assert_eq!(job(JobState::Failed, 101, 0), 101);
        assert_eq!(job(JobState::Timeout, 0, 15), 143);
        assert_eq!(job(JobState::Cancelled, 0, 9), 137);
        // No result.
        assert_eq!(job(JobState::Cancelled, 0, 0), 1);
        assert_eq!(job(JobState::NodeFail, 0, 0), 1);
    }
}
