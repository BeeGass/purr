//! What a shepherd and the PMI server that it starts say to each other, over the socket that
//! is the server's standard input. Both are the same binary, so this may change freely.

use purr_core::mpi::{Down, Up};
use serde::{Deserialize, Serialize};

/// The step that a server serves.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Setup {
    pub(crate) job: u32,
    pub(crate) step: u32,
    /// The nodes of the step in its order: name, number of the first task and how many.
    pub(crate) nodes: Vec<(String, u32, u32)>,
    /// Which of them this one is.
    pub(crate) node: u32,
    pub(crate) serve: Serve,
}

impl Setup {
    /// The name of the step, as PMI calls it: job and step.
    pub(crate) fn id(&self) -> String {
        format!("{}.{}", self.job, self.step)
    }

    /// The tasks of the whole step.
    pub(crate) fn size(&self) -> u32 {
        self.nodes.iter().map(|n| n.2).sum()
    }

    /// The first task number of this node and how many it has.
    pub(crate) fn here(&self) -> (u32, u32) {
        let here = self.nodes.get(self.node as usize);
        here.map_or((0, 0), |n| (n.1, n.2))
    }

    /// The nodes that have tasks.
    pub(crate) fn busy(&self) -> Vec<u32> {
        let with = self.nodes.iter().zip(0..).filter(|(n, _)| n.2 > 0);
        with.map(|(_, i)| i).collect()
    }

    /// The node that rank `rank` runs on.
    pub(crate) fn node_of(&self, rank: u32) -> Option<u32> {
        let at = self
            .nodes
            .iter()
            .position(|&(_, first, count)| rank >= first && rank - first < count);
        at.map(|i| i as u32)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum Serve {
    /// PMI-1 and PMI-2.
    Pmi,
    /// PMIx, of this major version if one was asked for, with its files in `dir`.
    Pmix { major: Option<u32>, dir: String },
}

/// From a shepherd to its server.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) enum ToServer {
    /// The first message.
    Setup(Setup),
    /// The server's ends of the sockets of these tasks, by their position on the node, come
    /// with this message.
    Tasks(Vec<u32>),
    /// What the client of the step said.
    Down(Down),
    /// The tasks are over: the server takes what they still said, passes on what it has to say
    /// and ends.
    Last,
}

/// The variables of each task of a node.
pub(crate) type Variables = Vec<Vec<(Vec<u8>, Vec<u8>)>>;

/// From a server to its shepherd.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) enum FromServer {
    /// PMIx serves, and each task of this node needs these variables.
    Ready(Variables),
    /// It cannot serve, and why.
    Failed(String),
    /// For the client of the step.
    Up(Up),
}
