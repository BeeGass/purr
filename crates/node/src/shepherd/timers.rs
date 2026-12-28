//! What is due and when: the time limit and its warning, samples of what the job uses, and the
//! next time the shepherd has to wake up.

use std::time::{Duration, Instant};

use purr_core::job::NodeEnd;

use super::{AGAIN, Kill, Shepherd, span, transfer};
use crate::procfs;

fn effective_over_time(
    params: &purr_core::cluster::NodeParams,
    partition: &str,
) -> purr_core::time::Span {
    params
        .part_over_time
        .get(partition)
        .copied()
        .unwrap_or(params.over_time)
}

impl Shepherd {
    fn deadline(&self) -> Option<Instant> {
        if self.limit.is_unlimited() || self.ending.is_some() || self.frozen.is_some() {
            return None;
        }
        let over = effective_over_time(&self.order.params, &self.order.launch.info.partition);
        if over.is_unlimited() {
            return None;
        }
        self.started.checked_add(span(self.limit + over))
    }

    fn warning(&self) -> Option<Instant> {
        let warn = self.info.spec.warn?;
        if self.warned || self.limit.is_unlimited() || self.frozen.is_some() {
            return None;
        }
        let until = span(self.limit).saturating_sub(span(warn.before));
        self.started.checked_add(until)
    }

    pub(super) fn next_sample(&self) -> Option<Instant> {
        let every = span(self.order.params.sample_every);
        (!every.is_zero()).then(|| Instant::now() + every)
    }

    fn sample(&mut self) {
        let serials: Vec<u32> = self.running_steps().map(|(s, _)| *s).collect();
        for serial in serials {
            self.sample_step(serial);
        }
        let resident = match &self.group {
            Some(group) => group.sample_memory(&mut self.used),
            None => procfs::descendants(std::process::id())
                .into_iter()
                .map(procfs::resident_kb)
                .sum(),
        };
        self.used.max_rss_kb = self.used.max_rss_kb.max(resident);
    }

    pub(super) fn timeout(&self) -> Option<Duration> {
        let now = Instant::now();
        let running = self.steps.values().filter(|s| !s.recorded && !s.holder);
        let steps = running.flat_map(|s| {
            let deadline = s
                .deadline
                .filter(|_| s.kill.is_none() && self.frozen.is_none());
            let kill = s.kill.map(|k| k.again);
            // Nothing announces that the last leftover process of a step has gone.
            let leaving = s.drain_until.map(|_| now + Duration::from_millis(5));
            [deadline, kill, leaving, s.epilog_until, s.debug_check]
                .into_iter()
                .flatten()
        });
        let ending = self.ending.map(|k| k.again);
        let clients = self.steps.values().filter_map(|s| s.client.as_ref());
        let tapped = self.steps.values().any(|s| s.audience.held_back())
            || self.transfers.iter().any(transfer::Transfer::held_back);
        let unread =
            ({ clients }.any(|c| c.input_full) || tapped).then(|| now + Duration::from_millis(500));
        let leaving = self.leaving.iter().map(|l| l.2).min();
        [
            self.deadline(),
            self.warning(),
            self.attach_by,
            self.sample_at,
            self.phases
                .fence_deadline(self.order.params.slow.fence_ms)
                .filter(|_| self.frozen.is_none() && self.ending.is_none()),
            self.equipment.as_ref().and_then(|claim| claim.next),
            self.tenant
                .as_ref()
                .filter(|_| self.ending.is_none())
                .map(|lease| lease.next),
            self.gpu_lease.as_ref().map(crate::gpu_mode::Lease::due),
            ending,
            unread,
            leaving,
        ]
        .into_iter()
        .flatten()
        .chain(steps)
        .min()
        .map(|t| t.saturating_duration_since(now))
    }

    /// Acts on whatever is due.
    pub(super) fn check(&mut self) {
        let now = Instant::now();
        if self.frozen.is_none() && self.ending.is_none() && self.order.params.slow.fence_ms > 0 {
            for lag in self
                .phases
                .slow_fences(now, self.order.params.slow.fence_ms)
            {
                self.tell_daemon(crate::proto::FromShepherd::Delayed(lag));
            }
        }
        if let Some(claim) = &mut self.equipment
            && claim.next.is_some_and(|at| now >= at)
            && let Err(e) = claim.retune(super::now())
        {
            self.fail(NodeEnd::BadNode, format!("hardware cap change failed: {e}"));
        }
        if self.ending.is_none()
            && let Some(lease) = &mut self.tenant
            && now >= lease.next
            && let Err(e) = lease.check(super::now())
        {
            self.fail(NodeEnd::TimeLimit, e.to_string());
        }
        if let Some(lease) = self.gpu_lease.as_mut()
            && let Err(why) = lease.check(false)
        {
            self.fail(NodeEnd::BadNode, format!("lost managed MPS lease: {why}"));
            self.kill_job();
            self.gpu_lease = None;
        }
        if self.deadline().is_some_and(|at| at <= now) {
            self.time_limit();
        }
        if self.warning().is_some_and(|at| at <= now) && self.ending.is_none() {
            self.warn();
        }
        if self.attach_by.is_some_and(|at| at <= now) {
            self.end = NodeEnd::ClientGone;
            self.note = Some("srun did not come for the job".to_owned());
            self.end_job(None);
        }
        if self.sample_at.is_some_and(|at| at <= now) {
            self.sample();
            self.sample_at = self.next_sample();
        }
        self.check_silent_clients();
        self.expire_leaving(now);
        self.check_steps(now);
        if let Some(kill) = self.ending {
            if now >= kill.again {
                self.kill_job();
                self.ending = Some(Kill {
                    again: now + AGAIN,
                    ..kill
                });
            }
            if now >= kill.give_up {
                self.give_up();
            }
            let busy = self
                .steps
                .values()
                .any(|s| !s.recorded && !s.waiting && !s.holder);
            if !busy && self.prolog.is_none() {
                self.done = true;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use purr_core::cluster::NodeParams;
    use purr_core::time::Span;

    use super::effective_over_time;

    #[test]
    fn effective_over_time_prefers_partition_override_then_global() {
        let mut params = NodeParams {
            over_time: Span::from_secs(120),
            ..NodeParams::default()
        };
        params
            .part_over_time
            .insert("short".to_owned(), Span::from_secs(30));
        params
            .part_over_time
            .insert("open".to_owned(), Span::UNLIMITED);
        assert_eq!(effective_over_time(&params, "short"), Span::from_secs(30));
        assert!(effective_over_time(&params, "open").is_unlimited());
        assert_eq!(effective_over_time(&params, "other"), Span::from_secs(120));
    }
}
