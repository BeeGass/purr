//! Values as the specification writes them: runs, sets, sequences and the names of things.

use purr_core::ids::{JobId, Run};
use purr_core::job::{EndCause, JobState, NodeEnd};

use crate::Res;

/// A run as `(job, attempt)`, ordered the way the controller walks them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct R {
    pub(crate) j: u32,
    pub(crate) a: u32,
}

impl From<Run> for R {
    fn from(r: Run) -> Self {
        Self {
            j: r.job.0,
            a: r.attempt,
        }
    }
}

impl R {
    pub(crate) fn run(self) -> Run {
        Run {
            job: JobId(self.j),
            attempt: self.a,
        }
    }

    pub(crate) fn tla(self) -> String {
        format!("[j |-> {}, a |-> {}]", self.j, self.a)
    }
}

pub(crate) fn set<T: std::fmt::Display>(items: impl IntoIterator<Item = T>) -> String {
    let items: Vec<String> = items.into_iter().map(|i| i.to_string()).collect();
    format!("{{{}}}", items.join(", "))
}

pub(crate) fn seq(items: &[String]) -> String {
    format!("<<{}>>", items.join(", "))
}

pub(crate) const fn tla_bool(b: bool) -> &'static str {
    if b { "TRUE" } else { "FALSE" }
}

fn end_name(end: NodeEnd) -> Res<&'static str> {
    Ok(match end {
        NodeEnd::Ended => "ended",
        NodeEnd::Lost => "lost",
        NodeEnd::BadNode => "badnode",
        NodeEnd::ClientGone => "clientgone",
        NodeEnd::Yielded => "yielded",
        NodeEnd::CleanupFailed => "cleanup-failed",
        other => return Err(format!("unexpected node end {other:?}")),
    })
}

pub(crate) fn state_name(state: JobState) -> Res<&'static str> {
    Ok(match state {
        JobState::Pending => "pending",
        JobState::Running => "running",
        JobState::Suspended => "suspended",
        JobState::Completed => "completed",
        JobState::Cancelled => "cancelled",
        JobState::NodeFail => "nodefail",
        JobState::Failed => "failed",
        JobState::Preempted => "preempted",
        other => return Err(format!("unexpected job state {other:?}")),
    })
}

/// A cause the model has no name for fails the run, not the build: the core grows them.
#[allow(clippy::match_wildcard_for_single_variants)]
pub(crate) fn cause_name(cause: EndCause) -> Res<&'static str> {
    Ok(match cause {
        EndCause::Done => "done",
        EndCause::Released(_) => "released",
        EndCause::Cancelled(_) => "cancel",
        EndCause::Requeue { .. } => "requeue",
        EndCause::ClientGone => "clientgone",
        EndCause::NodeFail => "nodefail",
        EndCause::Yield => "yield",
        other => return Err(format!("unexpected end cause {other:?}")),
    })
}

/// Processes that ran to their end and failed are a kind of report of their own.
pub(crate) fn how(end: NodeEnd, code: u8) -> Res<&'static str> {
    if end == NodeEnd::Ended && code != 0 {
        return Ok("failed");
    }
    end_name(end)
}

pub(crate) fn report_tla(r: R, end: NodeEnd, code: u8) -> Res<String> {
    Ok(format!(
        "[j |-> {}, a |-> {}, x |-> \"{}\"]",
        r.j,
        r.a,
        how(end, code)?
    ))
}
