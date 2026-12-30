//! How the parts of purr talk to each other.
//!
//! Every connection carries frames: a little-endian `u32` length followed by one
//! `postcard`-encoded message. [`Conn`] is the blocking end used by commands; [`Endpoint`] is
//! the non-blocking end used in event loops, together with [`poll::Poller`]. Descriptors can
//! travel with a frame on a unix socket.
//!
//! The first frame on a connection to the controller is a [`Hello`].

pub mod bcast_tree;
pub mod bundle;
mod conn;
pub mod federation;
pub mod gate;
pub mod ha_rpc;
pub mod http;
pub mod json;
pub mod layer;
pub mod lz4;
pub mod paths;
pub mod poll;
pub mod relay;
pub mod retry;
pub mod seats;
pub mod sites;
pub mod sizing;
pub mod sparing;
pub mod tls13;
pub mod token;
pub mod tunnel;
mod wire;

pub use conn::{Conn, Endpoint, Listener};
pub use wire::{
    MAX_FRAME, WireError, encode, encode_raw, encode_raw_within, encode_within, to_vec,
    to_vec_within,
};

use purr_core::ids::JobId;
use purr_core::msg::{NodeHello, Reply, Request};
use purr_core::spec::JobSpec;
use purr_core::view::{Answer, Query};
use serde::{Deserialize, Serialize};

/// First frame of whoever connects to the controller.
///
/// A controller may support a subset of earlier local client requests.
/// Refusing an unsupported version must not end running jobs.
/// So a few things keep their encoding for ever: this frame, [`ServerMsg::WrongVersion`],
/// `CtlMsg::Refused`, the name at the beginning of [`NodeHello`], and everything about
/// [`Role::Holder`]. Enums get new variants at the end only.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hello {
    /// [`purr_core::msg::PROTOCOL`] of the sender.
    pub protocol: u32,
    /// What follows.
    pub role: Role,
}

/// What a connection to the controller is for.
/// Another version may know roles that this one does not.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Role {
    /// [`ClientMsg`] frames, answered by [`ServerMsg`] frames.
    Client,
    /// One [`NodeHello`], then [`purr_core::msg::NodeMsg`] frames, answered by
    /// [`purr_core::msg::CtlMsg`] frames.
    Node,
    /// One frame with the name of a node of the cluster. What follows is for the daemon of that
    /// node and begins with a [`purr_core::step::Knock`]. This is how a client reaches the
    /// nodes of another cluster.
    Step,
    /// The client of this interactive job is there, and will be as long as this connection. For
    /// clients that run another version than the controller. Answered at once by a frame with
    /// one `bool`, whether the job still exists, and by another `false` when it is over.
    Holder(JobId),
    /// Internal single-response exchange. Does not open a client session.
    SiteSummary(sites::Probe),
}

/// One component of a heterogeneous batch submission.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Component {
    /// Resource and policy requirements.
    pub spec: Box<JobSpec>,
    /// Batch script owned by this component.
    pub script: Vec<u8>,
    /// Its exported environment.
    pub env: Vec<u8>,
}

/// From a client to the controller.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum ClientMsg {
    /// Submit a job, or only check it.
    Submit {
        /// The job, without references to its script and environment.
        spec: Box<JobSpec>,
        /// The batch script.
        script: Option<Vec<u8>>,
        /// The environment, NUL-terminated `NAME=value` strings.
        env: Vec<u8>,
        /// Check only.
        test: bool,
        /// Refuse a job that could never start because it is over the limits of its partitions.
        strict: bool,
    },
    /// Anything else that changes something. `Submit` and `TestSubmit` are not accepted here.
    Request(Request),
    /// A question.
    Query(Query),
    /// Read the configuration files again.
    Reconfigure,
    /// End the controller. Jobs keep running.
    Shutdown,
    /// Go into a scope of the user. From now on the connection sees and touches only what is in
    /// there, and what it submits belongs there. It can go further in, but not out again.
    /// Answered by `Done`, or by a refusal, after which everything else is refused too. A
    /// connection that sends nothing more is closed when the scope is over.
    Enter {
        /// Path of the scope.
        scope: String,
        /// The job that the command runs in, if it does. For as long as the connection lasts,
        /// somebody is in the scope, but a job does not keep alive what it belongs to itself.
        job: Option<JobId>,
    },
    /// Count anew what `sdiag` shows. Answered by `Done`.
    ResetStats,
    /// Speak for the user that a token names, see `docs/design/access.md`. Only as the first
    /// message of a connection. Answered by `Done`, or by a refusal, after which everything
    /// else is refused too.
    Token {
        /// The token (`SLURM_JWT`).
        token: String,
        /// Whom an operator's token is to speak for instead of its own user.
        user: Option<String>,
    },
    /// Make a token. Answered by `ServerMsg::Token`, or by a refusal.
    MintToken {
        /// Whom it is to speak for, if not the caller.
        user: Option<String>,
        /// For how many seconds it is good; `None` for the usual half hour.
        lifespan: Option<u64>,
        /// The only scope that it is to reach.
        scope: Option<String>,
    },
    /// All components must be admitted and subsequently placed together.
    Group(Vec<Component>),
    /// Same authorization, submission and reply as `Submit`. Also search for
    /// feasible alternatives on an unscoped refusal. Appended for protocol 4.
    DetailedSubmit {
        /// Job without the script and environment references.
        spec: Box<JobSpec>,
        /// Batch script, if any.
        script: Option<Vec<u8>>,
        /// NUL-separated NAME=value pairs.
        env: Vec<u8>,
        /// Check only.
        test: bool,
        /// Reject a job that could never fit within partition limits.
        strict: bool,
    },
    /// Publish one immutable job output.
    Publish(purr_core::ids::Run, String, Vec<u8>),
    /// Fetch a retained successful job's result.
    Fetch(JobId, String),
    /// As for the original administrative commands, except that a refusal
    /// retains its ApiError. A failed authorized reload still returns Done.
    DetailedControl(ControlOperation),
    /// Federation identity, optionally including the current peer hints.
    SiteDirectory {
        /// Include the bounded summary cache, without authentication material.
        summaries: bool,
    },
}

/// Privileged operations with structured authorization failures (protocol 4).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ControlOperation {
    /// Re-read local controller settings.
    Reconfigure,
    /// Stop the controller after draining replies.
    Shutdown,
    /// Reset the counters shown by sdiag.
    ResetStats,
}

/// From the controller to a client.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum ServerMsg {
    /// The caller speaks another version.
    WrongVersion {
        /// The controller's protocol version.
        protocol: u32,
        /// The controller's version of purr.
        version: String,
    },
    /// Answer to a submission or request, and later events.
    Reply(Reply),
    /// Answer to a question.
    Answer(Answer),
    /// `Reconfigure` or `Shutdown` worked, or not and why.
    Done(Result<(), String>),
    /// What a plugin of the site has to say to the user. Comes before the answer to the request
    /// that it was said about.
    Note(String),
    /// Answer to `MintToken`.
    Token(String),
    /// Aggregate discovery information only.
    SiteDirectory(Box<sites::Directory>),
}

/// Keeps the type that nodes introduce themselves with next to the other first messages.
pub type FirstNodeMsg = NodeHello;
