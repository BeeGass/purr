//! Following jobs to their ends, whatever becomes of the controller meanwhile.

use std::collections::BTreeSet;
use std::time::Duration;

use purr_core::ids::JobId;
use purr_core::job::Job;
use purr_core::msg::{JobEvent, JobSel, Reply, Request};
use purr_core::view::HistoryFilter;
use purr_net::ServerMsg;

use crate::ctl::{Controller, CtlError};

/// How long to wait before a controller that went away is asked again.
const AGAIN: Duration = Duration::from_millis(500);

/// Waits until these jobs are over and tells of each as it ends: its final record, or `None`
/// for one that nobody knows anything about any more.
///
/// # Errors
/// The controller was replaced by another version, and nothing more will be understood.
pub(crate) fn to_the_end(
    mut ctl: Controller,
    connect: &impl Fn() -> Result<Controller, CtlError>,
    jobs: impl IntoIterator<Item = JobId>,
    mut ended: impl FnMut(JobId, Option<&Job>),
) -> Result<(), CtlError> {
    let mut open: BTreeSet<JobId> = jobs.into_iter().collect();
    loop {
        match watch(&mut ctl, connect, &mut open, &mut ended) {
            Ok(()) => return Ok(()),
            Err(why @ CtlError::Version(_)) => return Err(why),
            // The controller went away. It comes back knowing the jobs.
            Err(_) => {
                ctl = loop {
                    std::thread::sleep(AGAIN);
                    if let Ok(ctl) = connect() {
                        break ctl;
                    }
                };
            }
        }
    }
}

/// Watches the jobs that are still open until none is left.
fn watch(
    ctl: &mut Controller,
    connect: &impl Fn() -> Result<Controller, CtlError>,
    open: &mut BTreeSet<JobId>,
    ended: &mut impl FnMut(JobId, Option<&Job>),
) -> Result<(), CtlError> {
    let mut heard = |reply: Reply, open: &mut BTreeSet<JobId>| {
        if let Reply::Event(JobEvent::Finished(job)) = reply
            && open.remove(&job.id)
        {
            ended(job.id, Some(&job));
        }
    };
    let mut forgotten = false;
    for job in open.clone() {
        match ctl.request(Request::Watch(job))? {
            Reply::Refused(_) => forgotten = true,
            reply => heard(reply, open),
        }
    }
    if forgotten {
        // On a connection of its own: news of other jobs may still be on the way on this one,
        // and then it is not even certain which job was refused.
        settle(&mut connect()?, open, ended)?;
    }
    while !open.is_empty() {
        if let ServerMsg::Reply(reply) = ctl.receive()?
            && let Reply::Event(JobEvent::Finished(job)) = reply
            && open.remove(&job.id)
        {
            ended(job.id, Some(&job));
        }
    }
    Ok(())
}

/// The controller has purged some of these jobs, of which nothing more will be heard: their
/// records say how they went.
fn settle(
    ctl: &mut Controller,
    open: &mut BTreeSet<JobId>,
    ended: &mut impl FnMut(JobId, Option<&Job>),
) -> Result<(), CtlError> {
    let filter = HistoryFilter {
        jobs: open.iter().map(|&job| JobSel::job(job)).collect(),
        ..HistoryFilter::default()
    };
    let records = ctl.history(filter)?.jobs;
    for id in open.clone() {
        let record = records.iter().rfind(|record| record.id == id);
        // One that is still there will be heard of.
        if record.is_none_or(|record| record.end.is_some()) {
            open.remove(&id);
            ended(id, record.map(|record| &**record));
        }
    }
    Ok(())
}
