//! What connects the ranks of an MPI program across the nodes of a step.
//!
//! On every node of a step that offers PMI, a helper process serves the tasks of that node.
//! What the helpers have to tell each other goes through the client that runs the step, which
//! has a connection to every node anyway: a helper says [`Up`], the client answers with
//! [`Down`], and [`Hub`] is all that the client keeps for it. Nodes are numbered as in the
//! step's layout.

use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;

use serde::{Deserialize, Serialize};

/// The most one [`Down::Fence`] carries, well within what a node takes in one message.
pub const PIECE: usize = 1 << 20;

/// Which PMI the tasks of a step are offered.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Mpi {
    /// None.
    #[default]
    None,
    /// PMI-1 and PMI-2 on the descriptor in `PMI_FD`.
    Pmi2,
    /// PMIx, served by the node's `libpmix`; a major version if one was asked for.
    Pmix(Option<u32>),
}

impl Mpi {
    /// The names `--mpi`, `SLURM_MPI_TYPE` and `MpiDefault` use, in small letters.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        Some(match name {
            "none" => Self::None,
            "pmi2" => Self::Pmi2,
            "pmix" => Self::Pmix(None),
            "pmix_v3" => Self::Pmix(Some(3)),
            "pmix_v4" => Self::Pmix(Some(4)),
            "pmix_v5" => Self::Pmix(Some(5)),
            _ => return None, // exhaustive-ok: matching &str MPI type names
        })
    }

    /// The name that `--mpi` takes for it.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Pmi2 => "pmi2",
            Self::Pmix(Some(3)) => "pmix_v3",
            Self::Pmix(Some(4)) => "pmix_v4",
            Self::Pmix(Some(5)) => "pmix_v5",
            Self::Pmix(_) => "pmix",
        }
    }
}

/// What to do with a name that a rank publishes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum NameOp {
    /// Make it known with this port.
    Publish(String),
    /// Ask for its port.
    Lookup,
    /// Forget it.
    Unpublish,
}

/// From the helper of a node to the client of the step.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Up {
    /// All ranks of this node in a fence have reached it.
    Fence {
        /// The ranks that take part; empty for all of the step.
        group: Vec<u32>,
        /// The nodes they are on.
        among: Vec<u32>,
        /// What this node has for the others.
        data: Vec<u8>,
    },
    /// For the helper of another node.
    To {
        /// The node.
        node: u32,
        /// What only the helpers understand.
        data: Vec<u8>,
    },
    /// A name of the step is published, looked up or withdrawn.
    Name {
        /// Comes back with the answer.
        tag: u32,
        /// The name.
        name: String,
        /// What to do with it.
        op: NameOp,
    },
    /// A rank asked for the whole step to end.
    Abort {
        /// Which rank.
        rank: u32,
        /// With PMIx the status that `srun` then leaves with; none with PMI-1 and PMI-2.
        code: Option<i32>,
        /// Its words, or those of the helper about why it had to end the step.
        why: String,
    },
}

/// From the client to the helper of a node.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Down {
    /// A fence is over: what every node had for it, in the order of the nodes.
    Fence {
        /// As in [`Up::Fence`].
        group: Vec<u32>,
        /// A piece of it.
        data: Arc<Vec<u8>>,
        /// Other pieces follow.
        more: bool,
    },
    /// What the helper of `node` sent.
    From {
        /// The node it came from.
        node: u32,
        /// As it was sent.
        data: Vec<u8>,
    },
    /// The answer to a [`Up::Name`]: the port of the name, or nothing if it could not be done.
    Name {
        /// The one of the question.
        tag: u32,
        /// The port.
        port: Option<String>,
    },
    /// The helper of `node` cannot be reached any more.
    Gone {
        /// The node.
        node: u32,
    },
}

/// What the client of a step keeps: the fences that not every node has reached, and the names
/// that are published.
#[derive(Debug, Default)]
pub struct Hub {
    /// For each group of ranks and each node, what it brought to the fences it is at.
    fences: BTreeMap<Vec<u32>, BTreeMap<u32, VecDeque<Vec<u8>>>>,
    names: BTreeMap<String, String>,
}

impl Hub {
    /// Takes what node `from` said and returns what to tell which node. Aborting is up to the
    /// client itself.
    pub fn hear(&mut self, from: u32, said: Up) -> Vec<(u32, Down)> {
        match said {
            Up::Fence { group, among, data } => self.fence(from, group, among, data),
            Up::To { node, data } => vec![(node, Down::From { node: from, data })],
            Up::Name { tag, name, op } => {
                let port = match op {
                    NameOp::Publish(port) if !self.names.contains_key(&name) => {
                        self.names.insert(name, port.clone());
                        Some(port)
                    }
                    NameOp::Publish(_) => None,
                    NameOp::Lookup => self.names.get(&name).cloned(),
                    NameOp::Unpublish => self.names.remove(&name),
                };
                vec![(from, Down::Name { tag, port })]
            }
            Up::Abort { .. } => Vec::new(),
        }
    }

    fn fence(
        &mut self,
        from: u32,
        group: Vec<u32>,
        mut among: Vec<u32>,
        data: Vec<u8>,
    ) -> Vec<(u32, Down)> {
        among.sort_unstable();
        among.dedup();
        let at = self.fences.entry(group.clone()).or_default();
        at.entry(from).or_default().push_back(data);
        if !among
            .iter()
            .all(|n| at.get(n).is_some_and(|q| !q.is_empty()))
        {
            return Vec::new();
        }
        let mut all = Vec::new();
        for node in &among {
            all.extend(
                at.get_mut(node)
                    .and_then(VecDeque::pop_front)
                    .unwrap_or_default(),
            );
        }
        at.retain(|_, queue| !queue.is_empty());
        if at.is_empty() {
            self.fences.remove(&group);
        }
        let mut pieces: Vec<Arc<Vec<u8>>> =
            all.chunks(PIECE).map(|p| Arc::new(p.to_vec())).collect();
        if pieces.is_empty() {
            pieces.push(Arc::default());
        }
        let last = pieces.len() - 1;
        let mut out = Vec::new();
        for (i, data) in pieces.into_iter().enumerate() {
            for &node in &among {
                let message = Down::Fence {
                    group: group.clone(),
                    data: Arc::clone(&data),
                    more: i < last,
                };
                out.push((node, message));
            }
        }
        out
    }
}

#[cfg(test)]
mod tests;
