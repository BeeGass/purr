//! Controller-side sizing of an explicitly identified single-node workload.
//! A measured peak is evidence about previous runs, never an upper bound on
//! the next one. Only a user-specified floor authorizes a smaller request.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;

use crate::job::{Job, JobState};
use crate::spec::{JobKind, MemReq};
use crate::time::{Span, Time};

/// A request marker. The controller replaces this with the effective identity.
pub const REQUEST: &str = "purr.size.request";
/// Immutable receipt for one program, environment, registered machine and shape.
pub const RECEIPT: &str = "purr.size.v1";
const WINDOW: Span = Span::from_secs(30 * 86_400);
const MAX_RUNS: usize = 20;
const MAX_PROFILES: usize = 8192;
const PER_USER: usize = 512;

/// Never go below the user floor, half the request, one and a half times
/// the largest observed peak, or the peak plus 128 MiB. A refusal leaves
/// the user's original request in place.
#[must_use]
pub fn reduction(request: u64, floor: u64, peak: u64, count: usize, blocked: bool) -> Option<u64> {
    if blocked || count < 5 || floor == 0 || peak == 0 || peak.checked_mul(2)? >= request {
        return None;
    }
    let buffer = peak.div_ceil(2).max(128);
    let proposed = floor
        .max(request.div_ceil(2))
        .max(peak.checked_add(buffer)?);
    (proposed < request).then_some(proposed)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Sample {
    at: Time,
    memory: u64,
    millicores: u64,
    cpus: u32,
    milliseconds: u64,
    vram: u64,
    gpu_us: u64,
    complete: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct History {
    latest: Time,
    blocked: Option<Time>,
    samples: VecDeque<Sample>,
}

type Key = (u32, String);

/// Fixed-size histories derived only from opted-in attempts.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Book(BTreeMap<Key, History>);

/// A failed/requeued attempt blocks automatic reductions for the whole
/// window, even if it would roll out of the last twenty successes.
fn sample(job: &Job, now: Time, seen: Option<Time>) -> Option<Sample> {
    let [node] = &job.alloc.as_ref()?.nodes[..] else {
        return None;
    };
    let usage = job.usage;
    let time = job.elapsed(now).0;
    let cpu = usage.user_us.checked_add(usage.sys_us)?;
    let gpu = job
        .spec
        .res
        .gres
        .iter()
        .any(|g| matches!(g.kind.as_str(), "gpu" | "shard"));
    if job.spec.kind != JobKind::Batch
        || job.state != JobState::Completed
        || !job.exit.success()
        || job.attempt != 0
        || job.end != Some(now)
        || job.start.is_none()
        || time < 1000
        || node.cpus == 0
        || node.mem_mb == 0
        || job.machines.len() != 1
        || usage.max_rss_kb == 0 && usage.mem_peak_kb == 0
    {
        return None;
    }
    let receipt = &job.spec.labels.iter().find(|l| l.0 == RECEIPT)?.1;
    let expected = receipt.rsplit_once('/')?.1.parse::<i64>().ok()?;
    let complete = expected >= 0
        && seen == Some(Time(expected))
        && matches!(job.spec.res.mem,Some(MemReq::PerNode(m)) if m == node.mem_mb)
        && cpu > 0
        && usage.max_rss_kb > 0
        && usage.mem_peak_kb > 0
        && (!gpu || usage.gpu_mem_mb > 0 && usage.gpu_us > 0);
    let milliseconds = time as u64;
    Some(Sample {
        at: now,
        memory: usage.mem_peak_kb.max(usage.max_rss_kb).div_ceil(1024),
        millicores: cpu.div_ceil(milliseconds),
        cpus: node.cpus,
        milliseconds,
        vram: usage.gpu_mem_mb,
        gpu_us: usage.gpu_us,
        complete,
    })
}

/// What to report at the next submission.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Advice {
    /// A strictly smaller, authorized request in MiB.
    pub reduced: Option<u64>,
    /// The measured high-water marks and decision.
    pub note: String,
}

impl Book {
    pub(crate) fn observation(
        job: &Job,
        now: Time,
        nodes: Option<&[crate::state::NodeRecord]>,
    ) -> Option<Observation> {
        let value = &job.spec.labels.iter().find(|l| l.0 == RECEIPT)?.1;
        let (digest, _) = value.split_once('/')?;
        if digest.len() != 64 || !digest.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        let point = nodes.and_then(|nodes| {
            let allocation = job.alloc.as_ref()?.nodes.first()?;
            let seen = nodes.get(allocation.node.idx())?.seen;
            sample(job, now, seen)
        });
        Some(Observation {
            key: (job.spec.cred.uid, digest.into()),
            sample: point,
        })
    }

    pub(crate) fn record(index: &mut Arc<Self>, event: Option<Observation>, now: Time) {
        let Some(Observation { key, sample }) = event else {
            return;
        };
        let table = &mut Arc::make_mut(index).0;
        if !table.contains_key(&key) {
            let full = |t: &BTreeMap<Key, History>| {
                t.len() >= MAX_PROFILES
                    || t.range((key.0, String::new())..)
                        .take_while(|((u, _), _)| *u == key.0)
                        .take(PER_USER)
                        .count()
                        == PER_USER
            };
            if full(table) {
                table.retain(|_, h| h.latest + WINDOW >= now);
                if full(table) {
                    return;
                }
            }
        }
        let history = table.entry(key).or_default();
        history.latest = history.latest.max(now);
        if sample.is_none_or(|s| !s.complete) {
            history.blocked = Some(history.latest);
        }
        if let Some(point) = sample {
            if history.samples.len() == MAX_RUNS {
                history.samples.pop_front();
            }
            history.samples.push_back(point);
        }
    }

    /// A test submission observes exactly the same history but records nothing.
    #[must_use]
    pub fn advise(
        &self,
        uid: u32,
        digest: &str,
        now: Time,
        asked: u64,
        floor: Option<u64>,
    ) -> Advice {
        let row = self.0.get(&(uid, digest.to_owned()));
        let blocked =
            row.is_some_and(|h| h.latest > now || h.blocked.is_some_and(|at| at + WINDOW >= now));
        let mut peak = Sample::default();
        let mut count = 0;
        for m in row
            .into_iter()
            .flat_map(|h| &h.samples)
            .filter(|s| s.at + WINDOW >= now && s.at <= now)
        {
            peak.memory = peak.memory.max(m.memory);
            peak.millicores = peak.millicores.max(m.millicores);
            peak.cpus = peak.cpus.max(m.cpus);
            peak.milliseconds = peak.milliseconds.max(m.milliseconds);
            peak.vram = peak.vram.max(m.vram);
            peak.gpu_us = peak.gpu_us.max(m.gpu_us);
            count += 1;
        }
        let reduced = floor.and_then(|f| reduction(asked, f, peak.memory, count, blocked));
        let summary = if count == 0 {
            "no complete samples".to_owned()
        } else {
            format!(
                "{count} runs, peak {} MiB, busiest run averaged {}.{:03} of {} CPUs, GPU peak {} MiB, GPU time {} ms, longest {} ms",
                peak.memory,
                peak.millicores / 1000,
                peak.millicores % 1000,
                peak.cpus,
                peak.vram,
                peak.gpu_us.div_ceil(1000),
                peak.milliseconds
            )
        };
        let why = match reduced {
            Some(mb) => format!("--mem reduced from {asked} to {mb} MiB"),
            None if blocked => "unchanged after a failed, retried or incomplete sample".into(),
            None if floor.is_none() => "advisory only".into(),
            None if count < 5 => "unchanged until five complete matching runs".into(),
            None => "unchanged at this floor or peak".into(),
        };
        Advice {
            reduced,
            note: format!("sizing: {summary}, {why}"),
        }
    }
}

pub(crate) struct Observation {
    key: Key,
    sample: Option<Sample>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_veto_outlives_the_last_twenty_runs_and_is_local_to_the_template_and_user() {
        let mut book = Arc::new(Book::default());
        let sample = |uid: u32, name: &str, at: Time, complete: bool| Observation {
            key: (uid, name.into()),
            sample: Some(Sample {
                at,
                memory: 200,
                millicores: 500,
                cpus: 8,
                vram: 1234,
                gpu_us: 1000,
                milliseconds: 2000,
                complete,
            }),
        };
        Book::record(&mut book, Some(sample(1, "work", Time(1), false)), Time(1));
        for run in 2..28 {
            for (uid, name) in [(1, "work"), (2, "work"), (1, "other")] {
                Book::record(
                    &mut book,
                    Some(sample(uid, name, Time(run), true)),
                    Time(run),
                );
            }
        }
        let advice = |uid, name, when| book.advise(uid, name, when, 4096, Some(1024));
        assert_eq!(advice(1, "work", Time(30)).reduced, None);
        assert_eq!(advice(1, "work", Time(1) + WINDOW).reduced, None);
        assert_eq!(advice(2, "work", Time(30)).reduced, Some(2048));
        assert_eq!(advice(1, "other", Time(30)).reduced, Some(2048));
        assert_eq!(advice(1, "work", Time(2) + WINDOW).reduced, Some(2048));
        assert_eq!(advice(1, "work", Time(30) + WINDOW).reduced, None);
        assert_eq!(advice(1, "other", Time(3)).reduced, None);
        assert!(advice(1, "work", Time(30)).note.contains("20 runs"));
    }

    #[test]
    fn rounding_veto_and_missing_measurements_never_cross_a_limit() {
        assert_eq!(reduction(1025, 1, 200, 5, false), Some(513));
        assert_eq!(reduction(1024, 900, 300, 20, false), Some(900));
        assert_eq!(reduction(1024, 1, 511, 5, false), Some(767));
        assert_eq!(reduction(2048, 1, 0, 5, false), None);
        assert_eq!(reduction(2048, 1, 1024, 5, false), None);
        assert_eq!(reduction(2048, 1, 512, 4, false), None);
        assert_eq!(reduction(2048, 1, 512, 5, true), None);
        assert_eq!(reduction(u64::MAX, 1, u64::MAX, 5, false), None);
    }
}
