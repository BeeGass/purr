//! Bounded forwarding of common launch material. Every activation still
//! needs a live per-rank instruction from the controller, including after
//! reconnect. There are no forwarding waits in the node event loop.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::{Daemon, log};
use purr_core::fanout;
use purr_core::ids::Run;
use purr_core::msg::{CtlMsg, Launch, NodeMsg};
use purr_core::step::Knock;
use purr_net::{Conn, paths, relay};
mod cancellation;

const TIMEOUT: Duration = Duration::from_secs(2);
const MAX_PENDING: usize = 128;
const MAX_FORWARDERS: usize = 4;

pub(super) struct Pending {
    deadline: Option<Instant>,
    rank: u32,
    width: u8,
    digest: [u8; 32],
    pub(super) later: Vec<CtlMsg>,
}

#[derive(Default)]
pub(super) struct Relays {
    pub(super) pending: BTreeMap<Run, Pending>,
    cancel: BTreeMap<Run, cancellation::Arm>,
    forwarders: Arc<()>,
}

impl Relays {
    pub(super) fn clear(&mut self) {
        self.pending.clear();
        self.cancel.clear();
    }
    pub(super) fn disarm(&mut self, run: Run) {
        self.cancel.remove(&run);
    }
    pub(super) fn withdraw(&mut self, run: Run) -> bool {
        self.pending.remove(&run).is_some()
    }
    pub(super) fn deadline(&self) -> Option<Instant> {
        self.pending.values().filter_map(|p| p.deadline).min()
    }
}

impl Daemon {
    pub(super) fn invite(&mut self, run: Run, rank: u32, width: u8, digest: [u8; 32]) {
        if self.runs.contains_key(&run) || self.relays.pending.contains_key(&run) {
            return;
        }
        if self.relays.pending.len() >= MAX_PENDING
            || rank == 0
            || !(1..=fanout::MAX).contains(&usize::from(width))
        {
            self.send(&NodeMsg::Direct(run));
            return;
        }
        self.relays.pending.insert(
            run,
            Pending {
                rank,
                width,
                digest,
                deadline: Some(Instant::now() + TIMEOUT),
                later: Vec::new(),
            },
        );
    }

    pub(super) fn poll_relays(&mut self, now: Instant) {
        let mut expired = Vec::new();
        for (run, pending) in &mut self.relays.pending {
            if pending.deadline.is_some_and(|t| t <= now) {
                pending.deadline = None;
                expired.push(*run);
            }
        }
        for run in expired {
            log(format!(
                "relay timed out for {run}, requesting a direct launch"
            ));
            self.send(&NodeMsg::Direct(run));
        }
    }

    pub(super) fn direct_launch(&mut self, launch: Launch) {
        let waiting = self.relays.pending.remove(&launch.info.run);
        self.launch(launch);
        for msg in waiting.into_iter().flat_map(|p| p.later) {
            self.obey(msg);
        }
    }

    pub(super) fn accept_material(&mut self, run: Run, bytes: &[u8]) {
        let Some(ticket) = self.relays.pending.get(&run) else {
            return;
        };
        if !self.welcomed || ticket.deadline.is_none_or(|t| Instant::now() >= t) {
            return;
        }
        let Some(launch) =
            relay::receive(bytes, &ticket.digest, run, ticket.rank, &self.options.name)
        else {
            return;
        };
        log(format!(
            "received launch {run} from a relay for rank {}",
            ticket.rank
        ));
        let width = ticket.width;
        self.forward_material(&launch, width);
        self.direct_launch(launch);
    }

    /// A saturated or absent relay is harmless. Recipients ask the controller
    /// for their full launch once the local deadline elapses.
    pub(super) fn forward_material(&self, launch: &Launch, width: u8) {
        let peers = &launch.info.peers;
        let width = usize::from(width);
        let rank = launch.rank as usize;
        let first = rank.saturating_mul(width).saturating_add(1);
        if !(1..=fanout::MAX).contains(&width)
            || first >= peers.len()
            || Arc::strong_count(&self.relays.forwarders) > MAX_FORWARDERS
        {
            return;
        }
        let children: Vec<_> = peers[first..(first + width).min(peers.len())]
            .iter()
            .map(|p| p.name.clone())
            .collect();
        let Some(bytes) = relay::material(launch) else {
            return;
        };
        let gate = paths::gate(&self.options.run_dir);
        let ticket = Arc::clone(&self.relays.forwarders);
        let run = launch.info.run;
        // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort relay thread spawn; recipients fall back to controller
        let _ = std::thread::Builder::new()
            .name("launch-relay".into())
            .spawn(move || {
                let packet = Knock::Material(run, bytes);
                let end = Instant::now() + TIMEOUT;
                for child in children {
                    let Some(left) = end.checked_duration_since(Instant::now()) else {
                        break;
                    };
                    if left.is_zero() {
                        break;
                    }
                    let Ok(mut conn) = Conn::connect(&gate) else {
                        break;
                    };
                    if conn.stream().set_write_timeout(Some(left)).is_err() {
                        continue;
                    }
                    if conn.send(&child).is_ok() {
                        // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort relay send; recipients fall back to controller
                        let _ = conn.send(&packet);
                    }
                }
                drop(ticket);
            });
    }
}
