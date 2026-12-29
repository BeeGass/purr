//! Advisory ranking, followed by strict read-only placement probes. Only
//! the submitter's existing home pin can select a persistent destination.

use std::net::Shutdown;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use purr_core::federation::Route;
use purr_core::msg::Reply;
use purr_core::spec::{JobSpec, MemReq, Per, Resources};
use purr_core::time::Time;
use purr_net::sites::{Shape, Site, Summary, TTL_MS};

use super::{Json, Queue, open};

#[cfg(test)]
mod tests;

// One worker per member (at most 16). A slow member cannot make discovery
// serial. Once there is a strict offer, briefly collect competing estimates.
const ROUND: Duration = Duration::from_millis(1500);
const GRACE: Duration = Duration::from_millis(200);

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Hint {
    Fit(u64),
    Unknown,
    Unlikely,
}

fn matches(shape: &Shape, res: &Resources, route: &Route) -> bool {
    let cpus = res.cpus_per_task.unwrap_or(1);
    let gpus = res
        .gres
        .iter()
        .filter(|g| g.kind == "gpu")
        .map(|g| {
            if g.per == Per::Job {
                g.count.min(1)
            } else {
                g.count
            }
        })
        .max()
        .unwrap_or(0);
    let mem = match res.mem {
        Some(MemReq::PerNode(n)) => n,
        Some(MemReq::PerCpu(n)) => n.saturating_mul(u64::from(cpus)),
        Some(MemReq::PerGpu(n)) => n.saturating_mul(u64::from(gpus)),
        _ => 0,
    };
    shape.cpus >= cpus
        && shape.memory_mib >= mem
        && shape.gpus >= gpus
        && route
            .fabric
            .as_ref()
            .is_none_or(|tag| shape.fabrics.contains(tag))
        && (route.staged
            || route
                .dataset
                .as_ref()
                .is_none_or(|tag| shape.datasets.contains(tag)))
}

fn hint(sample: &Summary, res: &Resources, route: &Route) -> Hint {
    let (mut online, mut idle) = (0_u64, 0_u64);
    for row in &sample.capacity {
        if matches(&row.shape, res, route) {
            online += u64::from(row.online);
            idle += u64::from(row.idle);
        }
    }
    if online < u64::from(res.min_nodes.max(1)) {
        return if sample.partial {
            Hint::Unknown
        } else {
            Hint::Unlikely
        };
    }
    // Queue entries plus non-idle matching nodes, in thousandths per node.
    let load = sample.queued.saturating_add(online.saturating_sub(idle));
    Hint::Fit(load.saturating_mul(1000) / online)
}

impl Queue {
    fn current<'a>(&self, site: &'a Site) -> Option<(&'a Summary, u64)> {
        let (sample, initial_age) = site.sample.as_ref()?;
        let floor = initial_age.saturating_add(self.received.elapsed().as_millis() as u64);
        let age = sample.age(crate::text::now(), floor)?;
        Some((sample, age))
    }

    fn score(&self, name: &str, spec: &JobSpec, route: &Route) -> Hint {
        self.hints
            .iter()
            .find(|site| site.name == name && site.reachable == Some(true))
            .and_then(|site| self.current(site))
            .map_or(Hint::Unknown, |(s, _)| hint(s, &spec.res, route))
    }

    pub(super) fn discover(&self, spec: &JobSpec, route: &Route) -> Option<String> {
        let mut targets: Vec<_> = self.sites.values().collect();
        // Cache each comparison key once so an expiry cannot change the
        // ordering midway through sorting. Recheck freshness at selection.
        targets.sort_by_cached_key(|site| self.score(&site.name, spec, route));
        std::thread::scope(|scope| {
            let (send, replies) = mpsc::channel();
            let mut streams = Vec::new();
            let mut deadline = Instant::now() + ROUND;
            for site in targets {
                let Ok(mut peer) = open(site) else { continue };
                let Ok(stream) = peer.conn().stream().try_clone() else {
                    continue;
                };
                let tx = send.clone();
                let run = move || {
                    if self.identify(&mut peer, &site.name).is_ok()
                        && let Ok(Reply::Estimate { start, .. }) = peer.submit(
                            spec.clone(),
                            Some(b"#!/bin/sh\nexit 0\n".to_vec()),
                            Vec::new(),
                            (true, true),
                        )
                    {
                        let _ = tx.send((start, &site.name));
                    }
                };
                if std::thread::Builder::new().spawn_scoped(scope, run).is_ok() {
                    streams.push(stream);
                }
            }
            drop(send);
            let mut estimates: Vec<(Time, &String)> = Vec::new();
            while let Some(wait) = deadline.checked_duration_since(Instant::now()) {
                let Ok(offer) = replies.recv_timeout(wait) else {
                    break;
                };
                if estimates.is_empty() {
                    deadline = deadline.min(Instant::now() + GRACE);
                }
                estimates.push(offer);
            }
            // Wake even a worker receiving a slow stream of partial messages.
            // All workers finish before leaving this scope or asking for a pin.
            for stream in streams {
                let _ = stream.shutdown(Shutdown::Both);
            }
            estimates
                .into_iter()
                .min_by_key(|(start, name)| {
                    (start.secs(), self.score(name, spec, route), *start, *name)
                })
                .map(|(_, name)| name.clone())
        })
    }

    pub(super) fn show_sites(&self) {
        for site in &self.hints {
            let view = self.current(site);
            crate::emit(&Json::compact(|j| {
                j.str("site", &site.name);
                j.raw("home", site.name == self.policy.home);
                match site.reachable {
                    Some(ok) => j.raw("reachable", ok),
                    None => j.raw("reachable", "null"),
                }
                j.raw("fresh", view.is_some());
                if let Some((summary, age)) = view {
                    j.raw("observed_ms", summary.observed.0);
                    j.raw("age_ms", age);
                    j.raw("remaining_ms", TTL_MS - age);
                    j.raw("partial", summary.partial);
                    j.raw("queued", summary.queued);
                    j.arr("capacity", |j| {
                        for c in &summary.capacity {
                            j.obj("", |j| {
                                j.raw("cpus", c.shape.cpus);
                                j.raw("memory_mib", c.shape.memory_mib);
                                j.raw("gpus", c.shape.gpus);
                                j.strs("datasets", &c.shape.datasets);
                                j.strs("fabrics", &c.shape.fabrics);
                                j.raw("nodes", c.nodes);
                                j.raw("online", c.online);
                                j.raw("idle", c.idle);
                            });
                        }
                    });
                }
            }));
        }
    }
}
