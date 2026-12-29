//! PMIx for the tasks of one node: what the library asks of its host goes to the client of
//! the step and to the servers of other nodes, and the answers come back to it.

use std::collections::{BTreeMap, VecDeque};
use std::io;

use purr_core::mpi::{Down, Up};
use purr_net::poll::Waker;
use purr_sys::pmix::{Answer, Event, Server, Step, version};
use serde::{Deserialize, Serialize};

use super::proto::Setup;
use super::server::Act;

/// The variables of each task of the node.
pub(super) use super::proto::Variables;

/// What the PMIx servers of two nodes say to each other.
#[derive(Debug, Serialize, Deserialize)]
enum Peer {
    /// What rank `rank` of the other node has published, please.
    Want { tag: u64, rank: u32 },
    /// The answer.
    Have { tag: u64, data: Option<Vec<u8>> },
}

fn peer(node: u32, message: &Peer) -> Act {
    let data = postcard::to_stdvec(message).unwrap_or_default();
    Act::Up(Up::To { node, data })
}

/// The server of libpmix and what is under way with it.
#[derive(Debug)]
pub(super) struct Pmix {
    server: Server,
    setup: Setup,
    /// The answers that fences wait for, by their group of ranks.
    fences: BTreeMap<Vec<u32>, VecDeque<Answer>>,
    /// What came of a fence's data so far.
    pieces: BTreeMap<Vec<u32>, Vec<u8>>,
    /// What we have asked other nodes for.
    wanted: BTreeMap<u64, (u32, Answer)>,
    /// What other nodes have asked us for: node and their tag.
    asked: BTreeMap<u64, (u32, u64)>,
    tag: u64,
}

impl Pmix {
    /// Starts the library and tells it about the step; also returns the variables of each
    /// task of this node.
    pub(super) fn start(
        setup: &Setup,
        major: Option<u32>,
        dir: &str,
        wake: Waker,
    ) -> io::Result<(Self, Variables)> {
        let (found, text) = version()?;
        if let Some(wanted) = major.filter(|&m| m != found) {
            let why = format!("--mpi=pmix_v{wanted}: this node has {text}");
            return Err(io::Error::other(why));
        }
        let mut server = Server::start(dir, move || wake.wake())?;
        let nodes: Vec<(String, Vec<u32>)> = setup
            .nodes
            .iter()
            .map(|(name, first, count)| (name.clone(), (*first..first + count).collect()))
            .collect();
        let namespace = format!("slurm.pmix.{}", setup.id());
        server.register(&Step {
            namespace: &namespace,
            id: &setup.id(),
            dir,
            nodes: &nodes,
            node: setup.node as usize,
            uid: rustix::process::getuid().as_raw(),
            gid: rustix::process::getgid().as_raw(),
        })?;
        let (first, count) = setup.here();
        let variables = (first..first + count)
            .map(|rank| server.environment(rank))
            .collect::<io::Result<_>>()?;
        let pmix = Self {
            server,
            setup: setup.clone(),
            fences: BTreeMap::new(),
            pieces: BTreeMap::new(),
            wanted: BTreeMap::new(),
            asked: BTreeMap::new(),
            tag: 0,
        };
        Ok((pmix, variables))
    }

    /// Ends the server, which removes what the tasks asked it to.
    pub(super) fn finish(self) {
        self.server.finish();
    }

    /// Takes up what the library has asked since the last time.
    pub(super) fn events(&mut self, out: &mut Vec<Act>) {
        while let Some(event) = self.server.poll() {
            match event {
                Event::Fence { ranks, data, done } => self.fence(ranks, data, done, out),
                Event::Want { rank, done } => match self.setup.node_of(rank) {
                    Some(node) if node != self.setup.node => {
                        self.tag += 1;
                        self.wanted.insert(self.tag, (node, done));
                        let want = Peer::Want {
                            tag: self.tag,
                            rank,
                        };
                        out.push(peer(node, &want));
                    }
                    _ => done.answer(None), // exhaustive-ok: Option<u32> with node != self.setup.node guard
                },
                Event::Have { tag, data } => {
                    if let Some((node, theirs)) = self.asked.remove(&tag) {
                        out.push(peer(node, &Peer::Have { tag: theirs, data }));
                    }
                }
                Event::Abort {
                    rank,
                    status,
                    message,
                } => out.push(Act::Up(Up::Abort {
                    rank,
                    code: Some(status),
                    why: message,
                })),
            }
        }
    }

    fn fence(&mut self, ranks: Vec<u32>, data: Vec<u8>, done: Answer, out: &mut Vec<Act>) {
        let among = if ranks.is_empty() {
            self.setup.busy()
        } else {
            let mut nodes: Vec<u32> = ranks
                .iter()
                .filter_map(|&r| self.setup.node_of(r))
                .collect();
            nodes.sort_unstable();
            nodes.dedup();
            nodes
        };
        if among.iter().all(|&n| n == self.setup.node) {
            return done.answer(Some(data));
        }
        self.fences
            .entry(ranks.clone())
            .or_default()
            .push_back(done);
        out.push(Act::Up(Up::Fence {
            group: ranks,
            among,
            data,
        }));
    }

    /// What the client of the step says.
    pub(super) fn down(&mut self, down: Down, out: &mut Vec<Act>) {
        match down {
            Down::Fence { group, data, more } => {
                self.pieces
                    .entry(group.clone())
                    .or_default()
                    .extend_from_slice(&data);
                if more {
                    return;
                }
                let all = self.pieces.remove(&group).unwrap_or_default();
                if let Some(done) = self.fences.get_mut(&group).and_then(VecDeque::pop_front) {
                    done.answer(Some(all));
                }
            }
            Down::From { node, data } => self.peer_said(node, &data, out),
            Down::Gone { node } => {
                for (_, (_, done)) in self.wanted.extract_if(.., |_, w| w.0 == node) {
                    done.answer(None);
                }
            }
            Down::Name { .. } => {}
        }
    }

    fn peer_said(&mut self, node: u32, data: &[u8], out: &mut Vec<Act>) {
        match postcard::from_bytes(data) {
            Ok(Peer::Want { tag, rank }) => {
                self.tag += 1;
                self.asked.insert(self.tag, (node, tag));
                if !self.server.ask(rank, self.tag) {
                    self.asked.remove(&self.tag);
                    out.push(peer(node, &Peer::Have { tag, data: None }));
                }
            }
            Ok(Peer::Have { tag, data }) => {
                if let Some((_, done)) = self.wanted.remove(&tag) {
                    done.answer(data);
                }
            }
            // Only the helpers of the same step write these.
            Err(_) => {}
        }
    }
}
