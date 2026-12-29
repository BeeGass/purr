//! Peer deliveries never contain an identity, destination list or signal.
//! The controller authorized one particular run on the current connection.
//! The only action is the same owner cancellation as on its control socket.

use purr_core::fanout;
use purr_core::ids::Run;
use purr_core::job::EndCause;
use purr_core::msg::{CancelOpening, CtlMsg, NodeMsg};
use purr_core::step::Knock;
use purr_net::{Endpoint, paths, relay};

use super::{Daemon, Relays, log};
use crate::daemon::controller::connect_now;

const MAX_ARMS: usize = 1024;

pub(super) struct Arm {
    rank: usize,
    width: usize,
    digest: [u8; 32],
}

impl Relays {
    /// A hostile or late packet cannot consume the intended recipient's slot.
    fn consume(
        &mut self,
        run: Run,
        from_controller: bool,
        opening: &CancelOpening,
        live: bool,
    ) -> Option<Arm> {
        let (&bound, arm) = self.cancel.get_key_value(&run)?;
        let opened = relay::digest(&opening.0) == arm.digest;
        if !fanout::admit_cancel(Some((bound, arm.rank)), run, from_controller, opened, live) {
            return None;
        }
        self.cancel.remove(&run)
    }
}

impl Daemon {
    pub(in crate::daemon) fn arm_cancel(
        &mut self,
        run: Run,
        rank: u32,
        width: u8,
        digest: [u8; 32],
    ) {
        let live = self
            .runs
            .get(&run)
            .is_some_and(|r| r.report.is_none() && r.enforce.is_none());
        let invited = self
            .relays
            .pending
            .get(&run)
            .is_some_and(|p| p.rank == rank && p.width == width);
        if !self.welcomed
            || self.link.is_none()
            || !(live || invited)
            || self.relays.cancel.len() >= MAX_ARMS
            || !(1..=fanout::MAX).contains(&usize::from(width))
        {
            return;
        }
        self.relays.cancel.entry(run).or_insert(Arm {
            rank: rank as usize,
            width: usize::from(width),
            digest,
        });
    }

    pub(in crate::daemon) fn cancel_relay(
        &mut self,
        run: Run,
        opening: CancelOpening,
        from_controller: bool,
    ) {
        // A pending invitation might already have asked for a direct launch.
        // Only the ordered control channel can withdraw that invitation.
        let Some(record) = self
            .runs
            .get(&run)
            .filter(|r| r.report.is_none() && r.shepherd.is_some() && r.enforce.is_none())
        else {
            return;
        };
        let live = self.welcomed && self.link.is_some();
        let Some(arm) = self.relays.consume(run, from_controller, &opening, live) else {
            return;
        };
        let nodes = &record.facts.nodes;
        if nodes
            .get(arm.rank)
            .is_none_or(|(name, _)| name != &self.options.name)
        {
            return;
        }
        let cause = EndCause::Cancelled(record.facts.owner);
        let first = arm.rank.saturating_mul(arm.width).saturating_add(1);
        let end = first.saturating_add(arm.width).min(nodes.len());
        let gate = paths::gate(&self.options.run_dir);
        let packet = Knock::CancelRelay(run, opening);
        // Each child gets one nonblocking attempt at the local authenticated
        // tunnel. A full socket loses this copy only. The controller retries.
        for (child, _) in nodes.get(first..end).unwrap_or_default() {
            let Ok(mut peer) = connect_now(&gate).and_then(Endpoint::new) else {
                continue;
            };
            if peer.cred().uid != self.uid && peer.cred().uid != 0 {
                continue;
            }
            peer.queue(child);
            peer.queue(&packet);
            // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort nonblocking cancel relay send; controller retries
            let _ = peer.flush();
        }
        if !from_controller {
            log(format!(
                "received owner cancellation {run} from a relay for rank {}",
                arm.rank
            ));
            self.obey(CtlMsg::End { run, cause });
            if self
                .runs
                .get(&run)
                .is_some_and(|r| r.shepherd.is_some() && r.enforce.is_some())
            {
                self.send(&NodeMsg::CancelSeen(run));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use purr_core::ids::JobId;

    #[test]
    fn proof_is_exact_one_use_and_cleared_with_the_link() {
        let run = Run {
            job: JobId(7),
            attempt: 2,
        };
        let mut relays = Relays::default();
        let secret = CancelOpening([91; 32]);
        let arm = || Arm {
            rank: 1,
            width: 2,
            digest: relay::digest(&secret.0),
        };
        relays.cancel.insert(run, arm());
        assert!(relays.consume(run, false, &secret, false).is_none());
        assert!(
            relays
                .consume(Run { attempt: 1, ..run }, false, &secret, true)
                .is_none()
        );
        assert!(
            relays
                .consume(
                    Run {
                        job: JobId(8),
                        ..run
                    },
                    false,
                    &secret,
                    true
                )
                .is_none()
        );
        assert!(
            relays
                .consume(run, false, &CancelOpening([90; 32]), true)
                .is_none()
        );
        assert!(relays.consume(run, true, &secret, true).is_none());
        assert!(relays.consume(run, false, &secret, true).is_some());
        assert!(relays.consume(run, false, &secret, true).is_none());
        relays.cancel.insert(run, arm());
        relays.clear();
        assert!(relays.consume(run, false, &secret, true).is_none());
        relays.cancel.insert(run, Arm { rank: 0, ..arm() });
        assert!(relays.consume(run, false, &secret, true).is_none());
        assert!(relays.consume(run, true, &secret, true).is_some());
        assert_eq!(format!("{secret:?}"), "CancelOpening(redacted)");
    }
}
