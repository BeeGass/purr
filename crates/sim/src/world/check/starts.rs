//! Whether a start was allowed: by the partition, the state of the nodes, and what was left
//! of them.

use std::collections::BTreeMap;
use std::sync::Arc;

use purr_core::cluster::NodeAdmin;
use purr_core::event::Event;
use purr_core::ids::{JobId, NodeIdx};
use purr_core::job::{Job, JobState};
use purr_core::machine::Core;
use purr_core::spec::Constraint;
use purr_core::spec::DepTerm;
use purr_core::state::State;
use purr_core::time::{Span, Time};

use super::{Facts, lends, network};
use crate::world::books::Books;

/// A node that has lost a run although it answers is probably going down. It gets nothing new for
/// this long.
const LOSING: Span = Span::from_secs(10);

/// A guest goes onto a GPU that owners hold only while they do not compute. If it takes more
/// than they leave of the device's units, it must fit into the memory that the last
/// measurement left, a margin kept free: what jobs that lend have used at most once they have
/// run for five minutes, what they were given before, and what every guest and every owner
/// that does not lend was given. `borrowed` is the number of units of the device if so.
fn measured_room(
    core: &Core,
    replay: &State,
    facts: &Facts,
    now: Time,
    node: NodeIdx,
    device: u16,
    borrowed: Option<u32>,
) -> Result<(), String> {
    let Some(report) = facts.reports.get(&node) else {
        return Err("nothing was measured".into());
    };
    let Some(Some(gpu)) = report.devices.get(usize::from(device)) else {
        return Err("the device was not measured".into());
    };
    if !gpu.quiet {
        return Err("an owner was computing".into());
    }
    let Some(units) = borrowed else {
        return Ok(());
    };
    let unit = gpu.mem_mb / u64::from(units.max(1));
    let on_it = report.runs.iter().flat_map(|r| &r.memory);
    let known: u64 = on_it
        .filter(|m| m.device == device)
        .map(|m| m.used_mb)
        .sum();
    let mut taken = gpu.used_mb.saturating_sub(known) + core.config().params.node.spare_margin_mb;
    for job in replay.jobs.iter().filter(|j| j.holds_resources()) {
        let Some(alloc) = &job.alloc else {
            continue;
        };
        let held: u32 = (alloc.nodes.iter().enumerate())
            .filter(|(i, n)| n.node == node && job.active.contains(*i))
            .flat_map(|(_, n)| &n.devices)
            .filter(|d| d.device == device)
            .map(|d| d.units)
            .sum();
        if held == 0 {
            continue;
        }
        let peak = (report.runs.iter())
            .find(|r| r.run == job.run())
            .and_then(|r| r.memory.iter().find(|m| m.device == device))
            .map(|m| m.peak_mb.max(m.used_mb));
        let given = u64::from(held) * unit;
        let settled = job.start.is_some_and(|at| at + Span::from_mins(5) <= now);
        taken += match peak {
            Some(peak) if settled && !alloc.guest && lends(core, job) => peak,
            peak => given.max(peak.unwrap_or(0)),
        };
    }
    if taken > gpu.mem_mb {
        return Err(format!("{taken} of {} MB would be promised", gpu.mem_mb));
    }
    Ok(())
}

/// A job that waits for what others find starts only once they have found it.
fn found_first(replay: &State, job: &Job, books: &Books) -> Result<(), String> {
    let all = job.spec.dependency.iter().filter(|d| d.all);
    for term in all.flat_map(|d| &d.terms) {
        let DepTerm::AfterIf(t, conditions) = term else {
            continue;
        };
        let targets = match t.task {
            None => replay.array_ids(t.job).unwrap_or(t.job.0..t.job.0 + 1),
            Some(task) => {
                let meta = replay.arrays.get(&t.job);
                let id = meta.and_then(|m| replay.array_task(t.job, m, task));
                id.map_or(0..0, |id| id.0..id.0 + 1)
            }
        };
        for target in targets.map(JobId) {
            // A retried consumer may already have run before its producer was forgotten.
            // For a retried producer, require evidence that an earlier attempt matched.
            let met = replay.jobs.get(target).map_or(job.attempt > 0, |o| {
                let succeeded = o.end.is_some() && o.state == JobState::Completed;
                succeeded && conditions.iter().all(|c| c.holds(&o.spec.labels))
            });
            if !met && !books.previously_met(target, job.id, conditions) {
                let id = job.id;
                return Err(format!(
                    "job {id} started although job {target} did not find what {term:?} asks"
                ));
            }
        }
    }
    Ok(())
}

/// True if nodes with these features satisfy a constraint together, counted the simple way:
/// each node on its own, all on one side of a matching OR, and every set of counts with as many
/// nodes as its counts add up to.
fn satisfies(wanted: &Constraint, nodes: &[&[String]]) -> bool {
    let parts = wanted.parts();
    let each = nodes.iter().all(|features| wanted.matches(features));
    let one_of = parts.one_of;
    let side = one_of.is_empty()
        || (one_of.iter()).any(|side| nodes.iter().all(|features| side.matches(features)));
    let counts = &parts.counts;
    let counted = (1..1_u32 << counts.len()).all(|set| {
        let chosen = |i: usize| set & (1 << i) != 0;
        let wanted = counts.iter().enumerate().filter(|(i, _)| chosen(*i));
        let wanted: u32 = wanted.map(|(_, (_, n))| *n).sum();
        let there = nodes.iter().filter(|features| {
            let mut each = counts.iter().enumerate();
            each.any(|(i, (of, _))| chosen(i) && of.matches(features))
        });
        there.count() >= wanted as usize
    });
    each && side && counted
}

/// A start must respect the partition, the node's state and what is left of the node.
pub(in crate::world) fn decision(
    core: &Core,
    replay: &State,
    facts: &Facts,
    books: &Books,
    now: Time,
    event: &Event,
) -> Result<(), String> {
    let Event::Started {
        run, part, alloc, ..
    } = event
    else {
        return Ok(());
    };
    let id = run.job;
    let Some(part) = core.part_config(*part) else {
        return Err(format!("job {id} started in a partition that is gone"));
    };
    if !part.state.starts() {
        return Err(format!(
            "job {id} started in partition {} while {:?}",
            part.name, part.state
        ));
    }
    let Some(job) = replay.jobs.get(id) else {
        return Err(format!("job {id} started but does not exist"));
    };
    if job.hold.is_some() {
        return Err(format!("job {id} started while held"));
    }
    found_first(replay, job, books)?;
    network::placed(core, job, alloc, now)?;
    let res = &job.spec.res;
    if let Some(wanted) = &res.constraint {
        let features = |node: NodeIdx| {
            let name = core.state().node_names.get(node.idx());
            let mut nodes = core.config().nodes.iter();
            let config = name.and_then(|name| nodes.find(|c| c.name == *name));
            config.map_or(&[][..], |c| &c.features)
        };
        let nodes: Vec<&[String]> = alloc.nodes.iter().map(|a| features(a.node)).collect();
        // What it prefers stands in place of the constraint.
        let preferred = res.prefer().is_some_and(|prefer| satisfies(prefer, &nodes));
        if !preferred && !satisfies(wanted, &nodes) {
            return Err(format!(
                "job {id} asks for {wanted} and started on {:?}",
                alloc.nodes.iter().map(|a| a.node.0).collect::<Vec<_>>()
            ));
        }
    }
    if let Some(a) = job.array
        && let Some(max) = replay.arrays.get(&a.base).and_then(|m| m.max_running)
    {
        let of_array =
            |j: &&Arc<Job>| j.array.is_some_and(|b| b.base == a.base) && j.holds_resources();
        let running = replay.jobs.iter().filter(of_array).count();
        if running > max as usize {
            let base = a.base;
            return Err(format!(
                "array {base} runs {running} tasks at once, its limit is {max}"
            ));
        }
    }
    for a in &alloc.nodes {
        let Some(name) = replay.node_names.get(a.node.idx()) else {
            return Err(format!("job {id} started on an unknown node"));
        };
        let Some(cfg) = core.node_config(a.node) else {
            return Err(format!(
                "job {id} started on {name}, which is not configured"
            ));
        };
        // Inspect the actual configured node independently of the scheduler's
        // candidate list, including placements reached through preferences.
        let minimum = res.node_minimum();
        if a.cpus < res.min_cpus() {
            return Err(format!(
                "job {id} started on {name} below its processor floor"
            ));
        }
        if cfg.sockets < minimum.sockets
            || cfg.cores_per_socket < minimum.cores
            || cfg.threads_per_core < minimum.threads
            || cfg.tmp_mb < minimum.tmp_mb
        {
            return Err(format!("job {id} started on {name} below {minimum:?}"));
        }
        // Also drains a node whose jobs do not fit its new configuration.
        let admin = core.node_status(a.node).admin;
        if admin != NodeAdmin::Up {
            return Err(format!("job {id} started on {name}, which is {admin:?}"));
        }
        if core.link(a.node).is_none_or(|l| l.conn.is_none()) {
            return Err(format!("job {id} started on {name}, which is not there"));
        }
        if let Some(since) = facts.losing.get(&a.node).filter(|t| now < **t + LOSING) {
            return Err(format!(
                "job {id} started on {name}, which has lost others {:?} ago",
                now - *since
            ));
        }
        let mine = lends(core, job);
        let mut mem = 0;
        let mut units: BTreeMap<u16, u32> = BTreeMap::new();
        // What owners hold of each device, and whether all of them lend.
        let mut owned: BTreeMap<u16, (u32, bool)> = BTreeMap::new();
        let mut counts: BTreeMap<u16, u32> = BTreeMap::new();
        for other in replay.jobs.iter().filter(|j| j.holds_resources()) {
            let Some(held) = &other.alloc else {
                continue;
            };
            let theirs = lends(core, other);
            for (_, n) in (held.nodes.iter().enumerate())
                .filter(|(i, n)| n.node == a.node && other.active.contains(*i))
            {
                // Only a guest and a job that lends may share a core.
                let lent = alloc.guest != held.guest && if alloc.guest { theirs } else { mine };
                if other.id != id && !lent && n.cores.intersects(&a.cores) {
                    return Err(format!("jobs {id} and {} share a core of {name}", other.id));
                }
                mem += n.mem_mb;
                for d in &n.devices {
                    *units.entry(d.device).or_default() += d.units;
                    if !held.guest {
                        let o = owned.entry(d.device).or_insert((0, true));
                        *o = (o.0 + d.units, o.1 && theirs);
                    }
                }
                for c in &n.counts {
                    *counts.entry(c.item).or_default() += c.units;
                }
            }
        }
        if let Some(c) = a.cores.iter().find(|c| *c >= cfg.cores() as usize) {
            return Err(format!("job {id} got core {c}, which {name} does not have"));
        }
        let attached = alloc
            .licenses
            .iter()
            .find(|(key, _)| key.starts_with("purr.budget.cxl.") && key.ends_with(".attached_mib"))
            .map_or(0, |(_, amount)| {
                u64::from(*amount) / alloc.nodes.len() as u64
            });
        if a.mem_mb > 0 && mem > cfg.mem_mb.saturating_add(attached) {
            return Err(format!(
                "job {id} brings the memory held on {name} to {mem} of {} MB",
                cfg.mem_mb
            ));
        }
        for d in &a.devices {
            let have = cfg
                .devices
                .get(usize::from(d.device))
                .map_or(0, |c| c.units);
            let held = units.get(&d.device).copied().unwrap_or(0);
            let (by_owners, all_lend) = owned.get(&d.device).copied().unwrap_or((0, true));
            // Beyond the device only on memory that is lent.
            let lent = all_lend && if alloc.guest { by_owners > 0 } else { mine };
            if by_owners > have || held > have && !lent {
                return Err(format!(
                    "job {id} brings GPU {} of {name} to {held} of {have} units",
                    d.device
                ));
            }
            if alloc.guest && by_owners > 0 {
                let device = d.device;
                // Free units are taken as they are; lent memory only as far as measured.
                let borrowed = (held > have).then_some(have);
                measured_room(core, replay, facts, now, a.node, device, borrowed)
                    .map_err(|e| format!("guest {id} on GPU {device} of {name}: {e}"))?;
            }
        }
        for c in &a.counts {
            let what = replay.gres_names.get(usize::from(c.kind.0));
            let have = cfg.counts.get(usize::from(c.item));
            let have = have
                .filter(|h| Some(&h.kind) == what)
                .map_or(0, |h| h.count);
            let held = counts.get(&c.item).copied().unwrap_or(0);
            if held > have {
                return Err(format!(
                    "job {id} brings {what:?} on {name} to {held} of {have}"
                ));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use purr_core::job::{Exit, Reason};
    use purr_core::outcome::Condition;
    use purr_core::spec::{Dependency, JobSpec};

    #[test]
    fn a_queued_consumer_can_start_after_the_next_producer_attempt_is_purged() {
        let report = crate::world::play(20_261_541_421, None);
        assert_eq!(report.failure, None);
        assert_eq!(
            report.counts.get("jobs started on what another found"),
            Some(&1)
        );
    }

    #[test]
    fn an_earlier_result_only_covers_matching_consumers_present_before_requeue() {
        let mut replay = State::default();
        let mut books = Books::default();
        let producer = JobId(1);
        let submit = |first, spec| Event::Submitted {
            first: JobId(first),
            spec: Arc::new(spec),
            tasks: vec![],
            parts: vec![],
            limit: Span::from_secs(60),
            priority: 1,
            at: Time(0),
        };
        let consumer = |text| JobSpec {
            dependency: Some(Dependency {
                all: true,
                terms: vec![DepTerm::AfterIf(
                    producer.into(),
                    vec![Condition::parse(text).unwrap()],
                )],
            }),
            ..JobSpec::default()
        };
        replay
            .apply(&submit(
                1,
                JobSpec {
                    labels: vec![("outcome.acc".into(), "1".into())],
                    ..JobSpec::default()
                },
            ))
            .unwrap();
        replay.apply(&submit(2, consumer("acc.eq.1"))).unwrap();
        replay.apply(&submit(3, consumer("acc.eq.0"))).unwrap();
        let run = replay.jobs.get(producer).unwrap().run();
        replay
            .apply(&Event::Finished {
                run,
                state: JobState::Completed,
                exit: Exit::default(),
                reason: Reason::None,
                by: None,
                at: Time(0),
            })
            .unwrap();
        let requeue = Event::Requeued {
            run,
            hold: None,
            reason: Reason::None,
            launch_failures: 0,
            at: Time(0),
        };
        books.before_requeue(&replay, &requeue);
        replay.apply(&requeue).unwrap();
        replay.apply(&submit(4, consumer("acc.eq.1"))).unwrap();
        let check = |id| found_first(&replay, replay.jobs.get(JobId(id)).unwrap(), &books);
        assert_eq!(check(2), Ok(()));
        assert!(check(3).is_err());
        assert!(check(4).is_err());
    }
}
