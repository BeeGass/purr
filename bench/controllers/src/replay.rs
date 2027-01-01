//! Whole-slot experimental adapter for the real Purr placement engine.
//! The event driver owns durations. Only the explicit oracle may schedule with one.
use crate::advice::{Advisor, Bus, Interval, Policy, Request, View};
use crate::filter::Observation;
use crate::tier;
use crate::workload::Job;
use purr_core::cluster::{NodeConfig, PartitionConfig, SelectBy};
use purr_core::ids::{JobId, NodeIdx, PartIdx};
use purr_core::job::Alloc;
use purr_core::sched::{NodeInput, Scheduler};
use purr_core::spec::Resources;
use purr_core::time::{Span, Time};
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::sync::Arc;
use std::time::Instant;

const PERIOD: u64 = 60;
const TTL: u64 = 90;

#[cfg(test)]
mod tests;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Fault {
    None,
    Restart,
    Capacity,
    Stale,
    Corrupt,
}

#[derive(Default)]
pub(crate) struct ResultRow {
    pub start: Vec<u64>,
    pub finish: Vec<u64>,
    pub idle_pending: u64,
    pub available: u64,
    pub work: u64,
    pub wasted: u64,
    pub retries: usize,
    pub promised: usize,
    pub slip: Vec<u64>,
    pub fallback_s: u64,
    pub recovery: Option<u64>,
    pub peak_excess: usize,
    pub settle: Option<u64>,
    pub variation: f64,
    pub interventions: usize,
    pub ticks: usize,
    pub control_ns: u128,
    pub placement_ns: u128,
    pub passes: usize,
    pub forecast_ticks: usize,
    pub corrections: usize,
    pub rejected: usize,
    pub steady_work: u64,
    pub steady_supply: u64,
    pub checksum: u64,
}

struct Active {
    start: u64,
    allocation: Alloc,
}

fn request(j: &Job) -> Request {
    Request {
        id: j.id,
        submit: j.submit,
        nodes: j.nodes,
        limit: j.limit,
        signature: j.signature,
    }
}
fn id(i: usize) -> JobId {
    JobId(i as u32 + 1)
}
fn time(now: u64) -> Time {
    Time((now * 1000) as i64)
}

fn engine(count: usize, policy: Policy, now: u64) -> Scheduler {
    let inputs: Vec<_> = (0..count)
        .map(|i| NodeInput {
            cfg: Some(Arc::new(NodeConfig::simple(&format!("n{i}"), 1, 1, 4096))),
            caches: vec![],
            usable: true,
        })
        .collect();
    let names = (0..count).map(|i| format!("n{i}")).collect();
    let indices = (0..count).map(|i| NodeIdx(i as u32)).collect();
    let parts = [Some((PartitionConfig::simple("", names), indices))];
    let depth = policy.depth();
    Scheduler::new(
        &inputs,
        &parts,
        SelectBy::Core,
        true,
        depth,
        &|_| None,
        time(now),
    )
}

fn enqueue(engine: &mut Scheduler, job: &Job, policy: Policy) {
    let width = job.nodes as u32;
    let resources = Resources {
        min_nodes: width,
        max_nodes: Some(width),
        ntasks: Some(width),
        cpus_per_task: Some(1),
        ..Resources::default()
    };
    let limit = if policy == Policy::Oracle {
        job.actual
    } else {
        job.limit
    };
    engine.enqueue(
        id(job.id),
        1,
        &[PartIdx(0)],
        &resources,
        Span(time(limit).0),
        false,
        None,
        time(job.submit),
        &|_| None,
        &|_| None,
    );
}

// A synthetic instrument can see the work fraction. It cannot expose a finish timestamp.
// Noise is indexed by task and elapsed time so policies see the same sensor for a given age.
fn observe(j: &Job, elapsed: u64, load: f64, telemetry: bool) -> Observation {
    let mut obs = Observation {
        elapsed: elapsed as f64,
        load,
        progress: None,
        throughput: None,
    };
    if telemetry && elapsed > 0 {
        let mut rand = purr_sim::rng::Rng::new((j.id as u64).wrapping_mul(3011) ^ elapsed);
        let mut noise = || (rand.below(10001) as f64 - 5000.0) / 100_000.0;
        let fraction = elapsed as f64 / j.actual as f64;
        let k = 1.2 + 0.35 * (j.signature % 6) as f64;
        obs.progress = Some(
            (19.0 * fraction.powf(k) / (1.0 + 19.0 * fraction.powf(k)) + noise())
                .clamp(0.001, 0.999),
        );
        obs.throughput = Some((1.0 - 0.10 * load + noise()).clamp(0.01, 1.1));
    }
    obs
}

fn release(s: &mut Scheduler, r: &Active, i: usize, now: u64, occupied: &mut [bool]) {
    for node in &r.allocation.nodes {
        assert!(std::mem::replace(&mut occupied[node.node.idx()], false));
        s.free_node(id(i), node.node, time(now));
    }
}

/// Simultaneous completions precede outages and arrivals. The only synthetic
/// time grid is for observing a running job. Every launch and finish uses exact seconds.
pub(crate) fn play(
    jobs: &[Job],
    capacity: usize,
    policy: Policy,
    fault: Fault,
    telemetry: bool,
) -> ResultRow {
    assert!(!jobs.is_empty() && capacity > 0);
    let mut s = engine(capacity, policy, 0);
    let mut pending = BTreeSet::<usize>::new();
    let mut live = BTreeMap::<usize, Active>::new();
    let mut occupied = vec![false; capacity];
    let mut delayed = BTreeSet::new();
    let mut pins = BTreeMap::<usize, u64>::new();
    let mut head = None;
    let mut next = 0;
    let mut healthy = capacity;
    let mut now = 0;
    let mut epoch = 0;
    let mut tick = 0;
    let mut controller = Advisor::new(policy, capacity);
    let bus = Bus::default();
    let mut last_control: Option<u64> = None;
    let mut recent = VecDeque::<f64>::new();
    let mut interval = Interval::default();
    let mut row = ResultRow {
        start: vec![u64::MAX; jobs.len()],
        finish: vec![0; jobs.len()],
        ..ResultRow::default()
    };
    let shock = jobs[jobs.len() / 2].submit;
    let restore = shock + if fault == Fault::Restart { 90 } else { 600 };
    let mut broken = false;
    let mut recovered = false;
    let mut before = 0;
    let mut below_since = None;
    let mut fallback = false;
    let mut old_command = [0.8, 1.0, 0.0, 1.0];
    let window = (
        jobs[jobs.len() / 10].submit,
        jobs[jobs.len() * 9 / 10].submit,
    );
    while next < jobs.len() || !pending.is_empty() || !live.is_empty() {
        let busy = live
            .values()
            .map(|a| a.allocation.nodes.len())
            .sum::<usize>();
        let finish = live
            .iter()
            .map(|(&i, r)| r.start + jobs[i].actual)
            .min()
            .unwrap_or(u64::MAX);
        let arrival = jobs.get(next).map_or(u64::MAX, |j| j.submit);
        let change = if fault == Fault::None || recovered {
            u64::MAX
        } else if broken {
            restore
        } else {
            shock
        };
        let mut at = arrival.min(finish).min(change);
        // An age threshold can expire without any submission or completion.
        let mut next_age = u64::MAX;
        if policy.tiered() && !pending.is_empty() {
            for &i in &pending {
                if tier::wide(jobs[i].nodes, capacity) {
                    for bound in [tier::GATE, tier::CAP] {
                        let when = jobs[i].submit + bound;
                        if when > now {
                            next_age = next_age.min(when);
                        }
                    }
                }
            }
            at = at.min(next_age);
        }
        if policy.adaptive() && busy > 0 && tick > now {
            at = at.min(tick);
        }
        if policy.adaptive()
            && !fallback
            && (busy > 0 || !pending.is_empty())
            && let Some(stamp) = last_control
        {
            at = at.min(stamp + TTL + 1);
        }
        assert!(at != u64::MAX && at >= now, "a runnable queue cannot stall");
        let elapsed = at - now;
        if let Some(stamp) = below_since
            && at - stamp >= 3 * PERIOD
            && row.settle.is_none()
        {
            row.settle = Some(stamp - restore);
        }
        let steady = at.min(window.1).saturating_sub(now.max(window.0));
        row.steady_work += steady * busy as u64;
        row.steady_supply += steady * healthy as u64;
        row.work += elapsed * busy as u64;
        row.available += elapsed * healthy as u64;
        if fallback && (busy > 0 || !pending.is_empty()) {
            row.fallback_s += elapsed
        }
        if !pending.is_empty() {
            row.idle_pending += elapsed * (healthy - busy) as u64
        }
        interval.service += elapsed as f64 * busy as f64;
        now = at;
        let entering = fault != Fault::None && !broken && !recovered && now == shock;
        let leaving = broken && now == restore;
        let mut changed = entering || leaving || now == arrival || now == finish || now == next_age;
        if entering {
            broken = true;
            before = pending.len();
            if fault == Fault::Capacity {
                let lost = (capacity / 3).max(1);
                interval.failures = lost;
                healthy -= lost;
                for i in healthy..capacity {
                    s.set_usable(NodeIdx(i as u32), false)
                }
            }
        }
        let mut retired = Vec::new();
        for (&i, r) in &live {
            let completed = r.start + jobs[i].actual == now;
            if completed
                || (entering
                    && fault == Fault::Capacity
                    && r.allocation.nodes.iter().any(|n| n.node.idx() >= healthy))
            {
                retired.push((i, completed));
            }
        }
        for (i, completed) in retired {
            let r = live.remove(&i).unwrap();
            release(&mut s, &r, i, now, &mut occupied);
            let j = &jobs[i];
            if completed {
                row.finish[i] = now;
                if recent.len() == 50 {
                    recent.pop_front();
                }
                recent.push_back(((now - j.submit) as f64 / j.actual.max(10) as f64).max(1.0));
            } else {
                row.wasted += (now - r.start) * j.nodes as u64;
                row.retries += 1;
                delayed.insert(i);
                pending.insert(i);
                enqueue(&mut s, j, policy);
            }
            if policy.adaptive() {
                let start = Instant::now();
                controller.ended(request(j), completed.then_some(now - r.start));
                row.control_ns += start.elapsed().as_nanos();
            }
        }
        if leaving {
            broken = false;
            recovered = true;
            if fault == Fault::Capacity {
                for i in healthy..capacity {
                    s.set_usable(NodeIdx(i as u32), true)
                }
                healthy = capacity;
            }
            if fault == Fault::Restart {
                // Rebuild from the public queue and surviving assignments, discarding
                // learned state. Attempts in progress keep their original hard deadline.
                s = engine(capacity, policy, now);
                for (&i, r) in &live {
                    let limit = if policy == Policy::Oracle {
                        jobs[i].actual
                    } else {
                        jobs[i].limit
                    };
                    s.hold(id(i), &r.allocation, time(now), time(r.start + limit), None);
                }
                for &i in &pending {
                    enqueue(&mut s, &jobs[i], policy)
                }
                epoch += 1;
                controller = Advisor::new(policy, capacity);
                last_control = Some(now);
                old_command = [0.8, 1.0, 0.0, 1.0];
                recent.clear();
                interval = Interval::default();
                tick = now;
            }
        }
        let first = next;
        let mut demand = 0.0;
        while next < jobs.len() && jobs[next].submit == now {
            assert_eq!(jobs[next].id, next);
            let j = &jobs[next];
            assert!(j.actual > 0 && j.actual <= j.limit && j.nodes <= capacity && j.nodes > 0);
            pending.insert(next);
            demand += j.nodes as f64 * j.limit as f64;
            enqueue(&mut s, j, policy);
            next += 1;
        }
        if next - first >= 4 {
            interval.bursts += demand
        } else {
            interval.arrivals += demand
        }
        if leaving {
            // Track the cohort waiting at restoration. A quiet cluster contributes zero.
            delayed.extend(pending.iter().copied());
            if delayed.is_empty() {
                row.recovery = Some(0)
            }
        }
        if broken || (recovered && now <= restore + 600) {
            row.peak_excess = row.peak_excess.max(pending.len().saturating_sub(before));
        }
        let paused = broken && fault == Fault::Restart;
        let frozen = broken && fault == Fault::Stale;
        if policy.adaptive() && tick <= now {
            tick = now + PERIOD;
            let invalid = broken
                && fault == Fault::Corrupt
                && !crate::advice::valid_observation(&Observation {
                    elapsed: now as f64,
                    load: f64::NAN,
                    progress: Some(2.0),
                    throughput: None,
                });
            if invalid {
                bus.clear();
                epoch += 1;
                row.rejected += 1;
            } else if !paused && !frozen {
                let began = Instant::now();
                let mut queue: Vec<_> = pending.iter().map(|&i| request(&jobs[i])).collect();
                if let Some(pin) = head
                    && let Ok(pos) = queue.binary_search_by_key(&pin, |j| j.id)
                {
                    queue.swap(0, pos);
                }
                let load = occupied.iter().filter(|x| **x).count() as f64 / healthy.max(1) as f64;
                let active: Vec<_> = live
                    .iter()
                    .map(|(&i, r)| {
                        (
                            request(&jobs[i]),
                            observe(&jobs[i], now - r.start, load, telemetry),
                        )
                    })
                    .collect();
                let slowdown = if recent.is_empty() {
                    1.0
                } else {
                    recent.iter().sum::<f64>() / recent.len() as f64
                };
                interval.seconds = (now - last_control.unwrap_or(0)).max(1) as f64;
                assert!(
                    active
                        .iter()
                        .all(|(_, obs)| crate::advice::valid_observation(obs))
                );
                let snapshot = controller.advise(View {
                    now,
                    epoch,
                    healthy,
                    pending: &queue,
                    running: &active,
                    interval: std::mem::take(&mut interval),
                    slowdown,
                });
                let cmd = controller.command;
                let current = [cmd.quantile, cmd.age, cmd.size, cmd.power];
                row.variation += current
                    .iter()
                    .zip(old_command)
                    .map(|(a, b)| (a - b).abs())
                    .sum::<f64>();
                old_command = current;
                row.ticks += 1;
                row.forecast_ticks += usize::from(controller.risk > 0.5 && controller.reserve > 0);
                row.corrections += std::mem::take(&mut controller.corrections);
                row.rejected += std::mem::take(&mut controller.rejected);
                last_control = Some(now);
                bus.publish(snapshot);
                row.control_ns += began.elapsed().as_nanos();
                changed = true;
            }
        }
        let previous = fallback;
        let read = bus.read();
        let snapshot = read.as_ref().as_ref();
        fallback = policy.adaptive()
            && snapshot.is_none_or(|snap| snap.epoch != epoch || now > snap.at + TTL);
        if changed || fallback != previous {
            let timer = Instant::now();
            if !paused {
                if policy.tiered()
                    && let Some(&first) = pending.first()
                {
                    let protected = head.unwrap_or(first);
                    let extras = tier::select(jobs, &pending, protected, capacity, now);
                    s.set_extra_reservations(&extras);
                    let scores: HashMap<_, _> = pending
                        .iter()
                        .map(|&i| {
                            let rank = if i == protected {
                                u32::MAX
                            } else if let Some(position) = extras.iter().position(|&j| j == id(i)) {
                                u32::MAX - 1 - position as u32
                            } else {
                                let raw = snapshot
                                    .and_then(|snap| snap.lookup(now, epoch, TTL, i))
                                    .unwrap_or(400_000);
                                let delta = (raw as f64 - 400_000.0) / 100_000.0;
                                tier::priority(
                                    now - jobs[i].submit,
                                    tier::wide(jobs[i].nodes, capacity),
                                    delta,
                                    0.0,
                                )
                            };
                            (id(i), rank)
                        })
                        .collect();
                    s.reprioritize(&scores);
                } else if policy.adaptive() && !pending.is_empty() {
                    let scores: HashMap<_, _> = pending
                        .iter()
                        .map(|&i| {
                            let score = if head == Some(i) {
                                u32::MAX
                            } else {
                                snapshot
                                    .and_then(|snap| snap.lookup(now, epoch, TTL, i))
                                    .unwrap_or(400_000)
                            };
                            (id(i), score)
                        })
                        .collect();
                    s.reprioritize(&scores);
                }
                let mut starts = Vec::new();
                let mut waits = Vec::new();
                s.run(time(now), usize::MAX, &mut starts, &mut waits);
                row.passes += 1;
                for start in starts {
                    let i = (start.job.0 - 1) as usize;
                    let j = &jobs[i];
                    assert_eq!(start.alloc.nodes.len(), j.nodes);
                    for n in &start.alloc.nodes {
                        assert!(
                            n.node.idx() < healthy
                                && !std::mem::replace(&mut occupied[n.node.idx()], true)
                        );
                    }
                    assert!(pending.remove(&i));
                    assert_eq!(row.finish[i], 0);
                    if let Some(planned) = pins.remove(&i) {
                        row.slip.push(now.saturating_sub(planned));
                    }
                    if head == Some(i) {
                        head = None
                    }
                    if pending.first().is_some_and(|&old| old < i) {
                        row.interventions += 1;
                    }
                    delayed.remove(&i);
                    row.start[i] = row.start[i].min(now);
                    row.checksum = row
                        .checksum
                        .wrapping_mul(0x9e3779b97f4a7c15)
                        .wrapping_add((i as u64) ^ now.rotate_left(17));
                    assert!(
                        live.insert(
                            i,
                            Active {
                                start: now,
                                allocation: start.alloc
                            }
                        )
                        .is_none()
                    );
                }
                if let Some(&(jid, when)) = s.planned().first() {
                    let i = (jid.0 - 1) as usize;
                    if pending.contains(&i) && !when.is_far() {
                        if head.is_none() {
                            head = Some(i)
                        }
                        if let std::collections::btree_map::Entry::Vacant(v) = pins.entry(i) {
                            v.insert((when.0 / 1000).max(0) as u64);
                            row.promised += 1;
                        }
                    }
                }
                row.placement_ns += timer.elapsed().as_nanos();
            }
        }
        if recovered {
            if row.recovery.is_none() && delayed.is_empty() {
                row.recovery = Some(now - restore)
            }
            if pending.len() <= before {
                below_since.get_or_insert(now);
            } else {
                below_since = None;
            }
        }
        assert_eq!(s.queued(), pending.len());
        assert_eq!(
            live.values()
                .map(|r| r.allocation.nodes.len())
                .sum::<usize>(),
            occupied.iter().filter(|v| **v).count()
        );
    }
    assert_eq!(
        row.work,
        row.wasted + jobs.iter().map(|j| j.actual * j.nodes as u64).sum::<u64>()
    );
    assert!(row.work <= row.available);
    assert_eq!(row.promised, row.slip.len());
    assert!(row.finish.iter().all(|t| *t != 0));
    row
}
