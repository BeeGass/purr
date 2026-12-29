//! How the parts of purr talk to each other.
//!
//! Every connection carries frames: a little-endian `u32` length followed by one
//! `postcard`-encoded message. [`Conn`] is the blocking end used by commands; [`Endpoint`] is
//! the non-blocking end used in event loops, together with [`poll::Poller`]. Descriptors can
//! travel with a frame on a unix socket.
//!
//! The first frame on a connection to the controller is a [`Hello`].

mod conn;
pub mod gate;
pub mod paths;
pub mod poll;
pub mod seats;
pub mod sparing;
pub mod tunnel;
mod wire;

pub use conn::{Conn, Endpoint, Listener};
pub use wire::{MAX_FRAME, WireError, encode, encode_within};

use purr_core::ids::JobId;
use purr_core::msg::{NodeHello, Reply, Request};
use purr_core::spec::JobSpec;
use purr_core::view::{Answer, Query};
use serde::{Deserialize, Serialize};

/// First frame of whoever connects to the controller.
///
/// Daemon versions refuse each other's messages unless an existing job is being kept alive.
/// Local client messages whose encoding did not change may still be accepted. A few things
/// keep their encoding for ever: this frame, [`ServerMsg::WrongVersion`], `CtlMsg::Refused`,
/// the name at the beginning of [`NodeHello`], and everything about [`Role::Holder`]. Enums
/// get new variants at the end only.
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
}

/// Keeps the type that nodes introduce themselves with next to the other first messages.
pub type FirstNodeMsg = NodeHello;
