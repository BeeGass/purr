//! What `purr adopt` asks about the jobs here, for somebody who logs in with ssh: which jobs
//! are theirs, which one a connection comes from, and to take the login into one. Only root
//! is told anything.

use std::net::SocketAddr;

use purr_core::ids::JobId;
use purr_core::msg::ErrorCode;
use purr_core::step::{FromStep, Knock, Resident};

use super::Daemon;
use super::runs::watching;
use crate::cgroup::Group;
use crate::procfs;

impl Daemon {
    /// Answers or refuses a knock about logins. False if the knock is one for a run, which an
    /// adoption that may go on is too.
    pub(super) fn login(&mut self, token: u64) -> bool {
        let Some(caller) = self.callers.get(&token) else {
            return true;
        };
        let root = caller.end.cred().uid == 0 && !caller.end.is_guest();
        // Not by way of the gate or a tunnel.
        let here = !caller.end.is_vouched();
        let answer = match &caller.knock {
            // Root of another node may ask where a connection from here comes from.
            Some(Knock::Holder { from, to }) if root => FromStep::Holder(self.holder(*from, *to)),
            Some(Knock::Residents(uid)) if root && here => {
                FromStep::Residents(self.residents(*uid))
            }
            Some(Knock::Adopt { job, .. }) if root && here => {
                if self.latest_run(*job).is_some() {
                    return false;
                }
                FromStep::Refused(ErrorCode::InvalidJobId.text().to_owned())
            }
            Some(Knock::Residents(_) | Knock::Holder { .. } | Knock::Adopt { .. }) => {
                FromStep::Refused(ErrorCode::AccessDenied.text().to_owned())
            }
            _ => return false,
        };
        self.answer(token, &answer);
        true
    }

    /// The jobs of a user that run here.
    fn residents(&self, uid: u32) -> Vec<Resident> {
        let theirs = self.runs.iter();
        theirs
            .filter(|(_, r)| r.facts.owner == uid && r.report.is_none())
            .map(|(run, r)| Resident {
                job: run.job,
                came: r.facts.came,
                nodes: r.facts.nodes.clone(),
            })
            .collect()
    }

    /// The job whose process holds the connection from `from` to `to`.
    fn holder(&self, from: SocketAddr, to: SocketAddr) -> Option<JobId> {
        let plain = |a: SocketAddr| SocketAddr::new(a.ip().to_canonical(), a.port());
        let (from, to) = (plain(from), plain(to));
        let connections = procfs::connections();
        let inode = connections
            .iter()
            .find(|c| c.local == from && c.remote == to)?
            .inode;
        let holds = |group: Group| {
            let pids = group.pids();
            pids.into_iter()
                .any(|pid| procfs::sockets(pid).contains(&inode))
        };
        let mut running = self.runs.iter().filter(|(_, r)| r.report.is_none());
        let found = running.find(|(_, r)| watching(&r.dir).group.map(Group).is_some_and(holds));
        found.map(|(run, _)| run.job)
    }
}
