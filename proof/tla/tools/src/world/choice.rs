//! What can happen next, and the play of one history: each step takes one of the actions that
//! are possible, by weight.

use purr_core::cluster::NodeAdmin;
use purr_core::job::JobState;

use super::parts::Client;
use super::{World, node_conn};
use crate::tla::R;
use crate::{GUESTS, JOBS, MAX_PENDING, NODES, Res, SALLOC, interactive, is_srun, watched};

#[derive(Clone, Copy)]
pub(super) enum Act {
    Release,
    Read(usize),
    Lost(usize),
    Tick,
    Recv(usize),
    Start(usize, R),
    LaunchFail(usize, R),
    Exit(usize, R),
    /// A shepherd gives up on its `srun`.
    ClientLost(usize, R),
    /// A node sends a guest away by itself.
    SendAway(usize, R),
    Send(usize),
    Connect(usize),
    Notice(usize),
    DaemonStart(usize),
    Submit(u32),
    Cancel(u32),
    Requeue(u32),
    Suspend(u32, bool),
    Down(usize),
    Drain(usize),
    Resume(usize),
    Die(u32),
    Closed(u32),
    Reattach(u32),
    Relinquish(u32),
    Break(usize),
    DaemonCrash(usize),
    Reboot(usize),
    Spool(usize),
    Crash,
}

impl World {
    /// Timers that may fire, soonest first: their time, whether it is a silent timer, and
    /// the node or job.
    pub(super) fn timers(&self) -> Vec<(i64, u8, u32)> {
        let mut due: Vec<(i64, u8, u32)> = (0..NODES)
            .filter_map(|n| self.silent_due[n].map(|t| (t, 0, n as u32)))
            .chain(self.orphan_due.iter().map(|(&j, &t)| (t, 1, j)))
            .collect();
        due.sort_unstable();
        if self.strict {
            let alive = (0..NODES)
                .filter(|&n| !self.dead(n))
                .filter_map(|n| self.silent_due[n])
                .min();
            due.retain(|d| alive.is_none_or(|t| d.0 < t));
        }
        due
    }

    fn enabled(&self) -> Vec<(Act, usize)> {
        let mut acts = Vec::new();
        let mut add = |act, weight| acts.push((act, weight));
        let room = self.pending.len() < MAX_PENDING;
        if !self.pending.is_empty() {
            add(Act::Release, 60);
        }
        for n in 0..NODES {
            let (net, node) = (&self.net[n], &self.node[n]);
            if room {
                if !net.up.is_empty() {
                    add(Act::Read(n), 40);
                }
                if let Some(conn) = self.link(n)
                    && self.broken(n, conn)
                    && !net.up.iter().any(|(c, _)| node_conn(n, *c) == conn)
                {
                    add(Act::Lost(n), 20);
                }
                if self.admin(n) != NodeAdmin::Down
                    && self.left.admin > 0
                    && (!self.strict
                        || self.dead(n)
                        || self.link(n).is_some_and(|c| !self.broken(n, c)))
                {
                    add(Act::Down(n), 2);
                }
                if self.admin(n) == NodeAdmin::Up && self.left.admin > 0 {
                    add(Act::Drain(n), 2);
                }
                if self.admin(n) != NodeAdmin::Up {
                    add(Act::Resume(n), 6);
                }
            }
            if node.up {
                if net.conn != 0 && !net.down.is_empty() {
                    add(Act::Recv(n), 40);
                }
                for &r in &node.todo {
                    add(Act::Start(n, r), 25);
                    if self.left.badlaunch > 0 {
                        add(Act::LaunchFail(n, r), 2);
                    }
                }
                let unsent = node.done.keys().any(|r| !node.sent.contains(r));
                if net.conn != 0 && unsent {
                    add(Act::Send(n), 25);
                }
                if net.conn == 0 {
                    add(Act::Connect(n), 20);
                }
                if net.conn != 0 && net.cut {
                    add(Act::Notice(n), 20);
                }
                if self.left.dcrash > 0 {
                    add(Act::DaemonCrash(n), 2);
                }
            } else {
                add(Act::DaemonStart(n), 10);
                if self.left.spool > 0 {
                    add(Act::Spool(n), 4);
                }
            }
            for &r in &node.shep {
                if node.killed.contains(&r) || !node.frozen.contains(&r) {
                    add(Act::Exit(n, r), 7);
                }
                if is_srun(r.j) {
                    // It went, or it never came.
                    let gone = self.client[r.j as usize - 1] == Client::Gone;
                    add(Act::ClientLost(n, r), if gone { 10 } else { 1 });
                }
                if GUESTS.contains(&r.j) && !node.killed.contains(&r) {
                    add(Act::SendAway(n, r), 1);
                }
            }
            if net.conn != 0 && !net.cut && self.left.cut > 0 {
                add(Act::Break(n), 4);
            }
            if self.left.reboot > 0 {
                add(Act::Reboot(n), 1);
            }
        }
        if room {
            self.enabled_requests(&mut add);
            if !self.timers().is_empty() {
                add(Act::Tick, 6);
            }
        }
        if self.left.crash > 0 {
            add(Act::Crash, 2);
        }
        acts
    }

    fn enabled_requests(&self, add: &mut impl FnMut(Act, usize)) {
        // Ids are handed out in order, so only the first missing job can be submitted.
        if let Some(j) = (1..=JOBS).find(|&j| self.job(j).is_none())
            && self.client[j as usize - 1] == Client::None
        {
            add(Act::Submit(j), 25);
        }
        for j in 1..=JOBS {
            let Some(job) = self.job(j) else {
                continue;
            };
            let known = self.acked.contains(&j);
            if known && job.end.is_none() && self.left.cancel > 0 {
                add(Act::Cancel(j), 4);
            }
            if known && !interactive(j) && self.left.requeue > 0 {
                add(Act::Requeue(j), 4);
            }
            if known && self.left.suspend > 0 {
                match job.state {
                    JobState::Running => add(Act::Suspend(j, true), 4),
                    JobState::Suspended => add(Act::Suspend(j, false), 8),
                    JobState::Pending
                    | JobState::Completed
                    | JobState::Cancelled
                    | JobState::Failed
                    | JobState::Timeout
                    | JobState::NodeFail
                    | JobState::Preempted
                    | JobState::BootFail
                    | JobState::Deadline
                    | JobState::OutOfMemory => {}
                }
            }
            if watched(j) {
                let client = self.client[j as usize - 1];
                if client == Client::Here && self.left.die > 0 {
                    // Most interesting while the news that its processes are over is
                    // still on the way.
                    let over = self.node.iter().any(|n| n.done.keys().any(|r| r.j == j));
                    add(Act::Die(j), if over { 15 } else { 2 });
                }
                if client == Client::Gone && self.owner.contains_key(&j) {
                    add(Act::Closed(j), 15);
                }
                if j == SALLOC && client == Client::Here && known && job.end.is_none() {
                    add(Act::Relinquish(j), 2);
                }
                if client == Client::Here
                    && known
                    && !self.owner.contains_key(&j)
                    && !self.told_end.contains(&j)
                {
                    add(Act::Reattach(j), 8);
                }
            }
        }
    }

    pub(crate) fn play(&mut self, steps: usize) -> Res<()> {
        while self.steps.len() < steps {
            let acts = self.enabled();
            let total: usize = acts.iter().map(|a| a.1).sum();
            if total == 0 {
                break;
            }
            let mut pick = self.rng.below(total);
            let Some(&(act, _)) = acts.iter().find(|a| {
                let here = pick < a.1;
                pick = pick.saturating_sub(a.1);
                here
            }) else {
                break;
            };
            self.step(act)?;
        }
        Ok(())
    }
}
