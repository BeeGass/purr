//! A job waiting for a guest is already charged. Between that decision
//! and its launch a later job can use different QOS limits. Check the
//! ordered decisions, then tie every launch to exactly one checked grant.

use std::collections::{BTreeMap, VecDeque};

use purr_core::event::Event;
use purr_core::ids::{JobId, Run};
use purr_core::job::{Job, JobState};
use purr_core::machine::Core;
use purr_core::sched::Start;
use purr_core::time::{Span, Time};

use super::{Takes, Whose, association, groups_in, holding, limits_on, of_submission, over};
use crate::world::check::licenses;

type Counts = BTreeMap<Whose, (u64, u64)>;

fn add(counts: &mut Counts, groups: &[Whose], cpus: u64) {
    for &group in groups {
        let used = counts.entry(group).or_default();
        used.0 += 1;
        used.1 += cpus;
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Grant {
    run: Run,
    start: Start,
    assoc: u32,
    groups: Vec<Whose>,
    requested: Span,
    wall: Span,
}

impl Grant {
    fn of(core: &Core, job: &Job, start: &Start) -> Result<Self, String> {
        if job.state != JobState::Pending || job.holds_resources() || job.id != start.job {
            return Err(format!("job {} is not waiting for a grant", job.id));
        }
        let db = &core.state().accounts;
        let part = Some(start.part);
        let assoc = association(core, db, job, part);
        Ok(Self {
            run: job.run(),
            start: start.clone(),
            assoc,
            groups: groups_in(core, db, job, assoc, part),
            requested: job.limit,
            wall: start.cut.unwrap_or(job.limit),
        })
    }

    fn count(&self, counts: &mut Counts) {
        let cpus = self
            .start
            .alloc
            .nodes
            .iter()
            .map(|n| u64::from(n.cpus))
            .sum();
        add(counts, &self.groups, cpus);
    }

    fn check(&self, core: &Core, job: &Job, counts: &Counts) -> Result<(), String> {
        if !core.accounting_active() || !core.config().params.accounting.enforce.limits {
            return Ok(());
        }
        let each = self.start.alloc.nodes.iter().map(|n| u64::from(n.cpus));
        let takes = Takes {
            all: each.clone().sum(),
            most: each.max().unwrap_or_default(),
        };
        let db = &core.state().accounts;
        let limits = limits_on(core, db, job, Some(self.start.part));
        for limit in limits.into_iter().filter(|l| !of_submission(l.bound)) {
            if over(limit, takes, self.wall, |g| {
                counts.get(&g).copied().unwrap_or_default()
            }) {
                return Err(format!("{} was granted resources over {limit:?}", self.run));
            }
        }
        Ok(())
    }
}

/// Like the scheduler's queue, pending grants disappear in a controller crash.
/// Recovery has to obtain a fresh grant for each owner still waiting.
#[derive(Debug, Default)]
pub(in crate::world) struct Grants {
    waiting: BTreeMap<JobId, Grant>,
    launching: VecDeque<Grant>,
}

impl Grants {
    pub(in crate::world) fn pass(
        &mut self,
        core: &Core,
        now: Time,
        prior: &[Start],
        order: &[JobId],
        starts: &[Start],
    ) -> Result<(), String> {
        let state = core.state();
        let find = |id| {
            state
                .jobs
                .get(id)
                .ok_or_else(|| format!("no job {id} to grant"))
        };
        // Changes, cancellation or a rebuild can withdraw a reservation. A
        // surviving one must be the same allocation for the same attempt.
        let mut old = std::mem::take(&mut self.waiting);
        for start in prior {
            let id = start.job;
            let Some(earlier) = old.remove(&id) else {
                return Err(format!("job {id} holds an unchecked reservation"));
            };
            if earlier != Grant::of(core, find(id)?, start)? {
                return Err(format!(
                    "reservation of {} changed while waiting",
                    earlier.run
                ));
            }
            self.waiting.insert(id, earlier);
        }
        if !order.is_empty() {
            let mut counts = Counts::new();
            let active = state.jobs.iter().filter(|j| j.holds_resources());
            for job in active {
                let Some((groups, cpus)) = holding(core, &state.accounts, job) else {
                    return Err(format!("job {} has no accounting group", job.id));
                };
                add(&mut counts, &groups, cpus);
            }
            for grant in self.waiting.values() {
                grant.count(&mut counts);
            }
            for &id in order {
                let selected = starts
                    .iter()
                    .find(|s| s.job == id)
                    .or_else(|| core.scheduler().arrival(id));
                let start = selected.ok_or_else(|| format!("grant for {id} has no allocation"))?;
                let job = find(id)?;
                let grant = Grant::of(core, job, start)?;
                grant.check(core, job, &counts)?;
                let earlier = self.waiting.values().map(|g| &g.start.alloc);
                licenses::granted(core, job, &start.alloc, now, earlier)?;
                grant.count(&mut counts);
                if self.waiting.insert(id, grant).is_some() {
                    return Err(format!("job {id} was granted resources twice"));
                }
            }
        }
        for start in starts {
            let id = start.job;
            let Some(mut approved) = self.waiting.remove(&id) else {
                return Err(format!("job {id} has no checked grant"));
            };
            let actual = Grant::of(core, find(id)?, start)?;
            // A deadline may shorten the duration while the guest leaves.
            if actual.wall < approved.wall && find(id)?.spec.deadline.is_some() {
                approved.wall = actual.wall;
                approved.start.cut = actual.start.cut;
            }
            if approved != actual {
                return Err(format!("job {id} changed between its grant and launch"));
            }
            self.launching.push_back(approved);
        }
        // A reservation omitted from the grant stream must not go unchecked,
        // even if it is cancelled before the next scheduling pass.
        for job in state.jobs.iter() {
            let seen = self.waiting.get(&job.id).map(|g| &g.start);
            if core.scheduler().arrival(job.id) != seen {
                return Err(format!(
                    "job {} has a different reserved allocation",
                    job.id
                ));
            }
        }
        Ok(())
    }

    pub(in crate::world) fn published(&mut self, event: &Event) -> Result<(), String> {
        let Event::Started {
            run,
            part,
            alloc,
            cut,
            ..
        } = event
        else {
            return Ok(());
        };
        let Some(grant) = self.launching.pop_front() else {
            return Err(format!("{run} started without an observed grant"));
        };
        let mut expected = grant.start.alloc;
        // The controller supplies the applicable association and the
        // owner's preemption grace after the scheduling decision.
        expected.assoc = grant.assoc;
        if !expected.guest {
            expected.grace = alloc.grace;
        }
        if grant.run != *run
            || grant.start.part != *part
            || **alloc != expected
            || cut.unwrap_or(grant.requested) > grant.wall
        {
            return Err(format!("{run} started outside the grant for {}", grant.run));
        }
        Ok(())
    }

    pub(in crate::world) fn complete(&self) -> Result<(), String> {
        if let Some(grant) = self.launching.front() {
            return Err(format!("missing start of {}", grant.run));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use purr_core::acct::Bound;
    use purr_core::job::Alloc;

    use super::*;
    use crate::world::{World, play};

    #[test]
    fn a_later_qos_override_cannot_invalidate_an_earlier_reservation() {
        // These histories exposed the difference between admission and launch
        // for GrpJobs and MaxJobs respectively.
        for seed in [13_752, 202_650_013] {
            assert_eq!(play(seed, None).failure, None, "seed {seed}");
        }
    }

    #[test]
    fn reversing_the_two_admissions_would_violate_the_group_limit() {
        let mut world = World::new(13_752, None);
        world.boot();
        let end = world.now + world.setup.horizon;
        while world.failure.is_none() && world.step(end) {
            let Some(ctl) = &world.ctl else { continue };
            let core = &ctl.core;
            let Some(reserved) = core.scheduler().arrival(JobId(98)) else {
                continue;
            };
            let state = core.state();
            let second = state.jobs.get(JobId(42)).unwrap();
            if second.attempt != 1 || !second.holds_resources() {
                continue;
            }
            let first = state.jobs.get(reserved.job).unwrap();
            let grant = Grant::of(core, first, reserved).unwrap();
            let mut counts = Counts::new();
            grant.check(core, first, &counts).unwrap();
            let (groups, cpus) = holding(core, &state.accounts, second).unwrap();
            add(&mut counts, &groups, cpus);
            let why = grant.check(core, first, &counts).unwrap_err();
            assert!(why.contains("GrpJobs"), "{why}");
            let second_limits =
                limits_on(core, &state.accounts, second, second.parts.first().copied());
            assert!(second_limits.iter().any(|l| l.bound == Bound::GrpJobs
                && matches!(l.group, Some(Whose::Qos(_)))
                && l.max == 2));
            // A freshly recovered observer has no proof for an old arrival.
            let missing =
                Grants::default().pass(core, world.now, std::slice::from_ref(reserved), &[], &[]);
            assert!(missing.unwrap_err().contains("unchecked"));
            return;
        }
        panic!("the concurrent grants did not occur: {:?}", world.failure);
    }

    #[test]
    fn each_launch_needs_the_approved_attempt_partition_and_allocation_once() {
        let id = JobId(8);
        let run = Run {
            job: id,
            attempt: 2,
        };
        let reservation = || Grant {
            run,
            start: Start {
                job: id,
                part: purr_core::ids::PartIdx(0),
                alloc: Alloc::default(),
                cut: None,
            },
            assoc: 6,
            groups: vec![Whose::Assoc(6)],
            requested: Span::from_mins(5),
            wall: Span::from_mins(5),
        };
        let launch = |attempt, part, assoc| Event::Started {
            attachments: Vec::new(),
            inventory: Vec::new(),
            run: Run { job: id, attempt },
            part: purr_core::ids::PartIdx(part),
            alloc: Arc::new(Alloc {
                assoc,
                ..Alloc::default()
            }),
            eligible: Time(1),
            at: Time(2),
            cut: None,
        };
        let mut journal = Grants::default();
        for wrong in [launch(1, 0, 6), launch(2, 1, 6), launch(2, 0, 7)] {
            journal.launching.push_back(reservation());
            assert!(journal.published(&wrong).is_err());
        }
        let valid = launch(2, 0, 6);
        let mut shortened = reservation();
        shortened.wall = Span::from_mins(3);
        shortened.start.cut = Some(shortened.wall);
        journal.launching.push_back(shortened);
        assert!(
            journal.published(&valid).is_err(),
            "the grant was shortened"
        );
        journal.launching.push_back(reservation());
        assert!(journal.complete().is_err());
        journal.published(&valid).unwrap();
        journal.complete().unwrap();
        assert!(journal.published(&valid).is_err());
    }
}
