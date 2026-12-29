//! Controller side of the supervised worker protocol. Each member has one
//! ordinary allocation, so retiring a rank never frees its node early.

use super::{Caller, Core};
use crate::event::Event;
use crate::ids::{JobId, Run};
use crate::job::{EndCause, Job, JobState};
use crate::msg::{ApiError, ErrorCode, Reply};
use crate::service::{Command, View};

impl Core {
    pub(super) fn parked(&self, job: &Job) -> bool {
        job.spec.service.is_some()
            && job
                .array
                .and_then(|a| self.st.services.get(&a.base))
                .is_none_or(|s| !s.enabled.contains(&job.id))
    }

    fn live_member(&self, base: JobId, run: Run) -> bool {
        self.st.jobs.get(run.job).is_some_and(|j| {
            j.run() == run
                && j.array.is_some_and(|a| a.base == base)
                && j.state == JobState::Running
                && j.ending.is_none()
                && j.active.contains(0)
                && !self.parked(j)
        })
    }

    pub(super) fn service(
        &mut self,
        who: &Caller,
        base: JobId,
        cmd: Command,
    ) -> Result<Reply, ApiError> {
        let previous = self.st.services.get(&base).ok_or(ErrorCode::InvalidJobId)?;
        let first = previous
            .slots()
            .find_map(|id| self.job(id))
            .ok_or(ErrorCode::InvalidJobId)?;
        let owner = first.spec.cred.uid == who.cred.uid;
        if !(self.is_in_reach(who, &first) && (owner || self.is_operator(who))) {
            return Err(ErrorCode::AccessDenied.into());
        }
        let mut members = previous.clone();
        let mut adjust = false;
        let mut proposed = None;
        match cmd {
            Command::Status => {}
            Command::Balance(generation, total, apply) => {
                if generation != members.generation || !members.plan.elastic || !members.formed() {
                    return Err(ErrorCode::JobState.into());
                }
                let rates = members
                    .active()
                    .iter()
                    .map(|&run| {
                        if !self.live_member(base, run) {
                            return None;
                        }
                        let sample = self
                            .st
                            .jobs
                            .get(run.job)?
                            .work
                            .as_ref()?
                            .sample(run.attempt)?;
                        let (_, before) = members.baselines.iter().find(|(r, _)| *r == run)?;
                        (sample.steps > *before
                            && sample.at <= self.now
                            && self.now - sample.at < crate::time::Span::from_secs(60))
                        .then_some((run, sample.rate?))
                    })
                    .collect::<Option<Vec<_>>>()
                    .ok_or_else(|| {
                        ApiError::new(
                            ErrorCode::Invalid,
                            "each active rank needs a recent progress rate",
                        )
                    })?;
                let split = crate::service::balance::distribute(rates, total).ok_or_else(|| {
                    ApiError::new(
                        ErrorCode::Invalid,
                        "use positive rates and at least one item per rank",
                    )
                })?;
                if apply {
                    if members.confirmed != Some(generation) || members.saved.is_none() {
                        return Err(ApiError::new(
                            ErrorCode::JobState,
                            "the current leader must first confirm a checkpoint",
                        ));
                    }
                    members.install(split);
                } else {
                    proposed = Some(split);
                }
            }
            Command::Stop => {
                if members.desired > 0 {
                    members.stop();
                    adjust = true;
                }
            }
            Command::Scale(generation, n) => {
                let available: Vec<_> = members
                    .slots()
                    .filter(|id| {
                        self.st.jobs.get(*id).is_some_and(|j| {
                            j.end.is_none()
                                && j.ending.as_ref().is_none_or(|e| {
                                    !matches!(
                                        e.cause,
                                        EndCause::Cancelled(_) | EndCause::ScopeEnded
                                    )
                                })
                        })
                    })
                    .collect();
                if generation != members.generation {
                    return Err(ErrorCode::JobState.into());
                }
                if !members.resize(n, &available) {
                    return Err(ApiError::new(
                        ErrorCode::Invalid,
                        "requested replicas and spares exceed the available slots or the service has stopped",
                    ));
                }
                adjust = true;
            }
            Command::Ready(run)
            | Command::Join(run, _)
            | Command::Check(run, _)
            | Command::Save(run, _, _) => {
                if !owner {
                    return Err(ErrorCode::AccessDenied.into());
                }
                if !self.live_member(base, run) {
                    return Err(ErrorCode::JobState.into());
                }
                match cmd {
                    Command::Ready(_) => members.warm(run),
                    Command::Join(_, generation)
                        if generation == members.generation && members.active().contains(&run) =>
                    {
                        if !members.joined.contains(&run) {
                            if members.plan.elastic {
                                members.baselines.push((run, self.service_offset(run)));
                            }
                            members.joined.push(run);
                        }
                    }
                    Command::Check(_, generation) if members.permits(run, generation) => {}
                    Command::Save(_, generation, saved)
                        if members.permits(run, generation)
                            && members.active().first() == Some(&run) =>
                    {
                        if saved.id.trim().is_empty()
                            || saved.id.len() > crate::work::MAX_ID
                            || saved.id.chars().any(char::is_control)
                            || members
                                .saved
                                .as_ref()
                                .is_some_and(|old| old != &saved && old.sequence >= saved.sequence)
                        {
                            return Err(ErrorCode::Invalid.into());
                        }
                        members.saved = Some(saved);
                        members.confirmed = Some(generation);
                    }
                    _ => return Err(ErrorCode::JobState.into()),
                }
            }
        }
        if &members != previous {
            self.emit(Event::Service(Box::new(members.clone())));
        }
        if adjust {
            for id in members.slots() {
                let Some(job) = self.job(id).filter(|j| j.end.is_none()) else {
                    continue;
                };
                if members.desired == 0 {
                    if !job.holds_resources() {
                        self.finish_pending(&job, Some(who.cred.uid), crate::job::Reason::None);
                    } else if job.ending.is_none() || self.requeues(&job) {
                        self.end(&job, EndCause::Cancelled(who.cred.uid));
                    }
                } else if job.state == JobState::Pending {
                    self.refresh(id);
                } else if self.parked(&job) && job.ending.is_none() {
                    self.end(&job, EndCause::Requeue { hold: false });
                }
            }
        }
        let nodes = members
            .ready
            .iter()
            .map(|run| {
                let job = self.st.jobs.get(run.job).ok_or(ErrorCode::JobState)?;
                let n = job
                    .alloc
                    .as_ref()
                    .and_then(|a| a.nodes.first())
                    .ok_or(ErrorCode::JobState)?;
                self.st
                    .node_names
                    .get(n.node.idx())
                    .cloned()
                    .ok_or(ErrorCode::JobState)
            })
            .collect::<Result<_, _>>()?;
        Ok(Reply::Service(Box::new(View {
            offsets: members
                .ready
                .iter()
                .map(|&run| self.service_offset(run))
                .collect(),
            members,
            nodes,
            proposed,
        })))
    }

    fn service_offset(&self, run: Run) -> u64 {
        self.st
            .jobs
            .get(run.job)
            .and_then(|job| job.work.as_ref())
            .and_then(|work| work.sample(run.attempt))
            .map_or(0, |p| p.steps)
    }
}
