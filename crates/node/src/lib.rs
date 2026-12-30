//! What happens on a node: the daemon that takes the controller's orders, the shepherd that
//! runs one job, and what both need to know about the machine.
//!
//! The daemon starts a shepherd for every run and a meter while runs hold GPUs, and a shepherd
//! a PMI server for each MPI step, by executing itself again. So the binary that calls [`run`]
//! must pass `shepherd` commands on to [`shepherd::main`], `meter` commands to [`meter::main`]
//! and `pmi` commands to [`mpi::main`].

pub mod adopt;
pub mod burst_buffer;
mod cards;
mod cgroup;
mod daemon;
pub use daemon::epoch::LeaderFence;
mod energy;
mod env;
mod equipment;
pub use equipment::{cxl, mig};
pub mod files;
mod gpu;
mod gpu_mode;
mod gpu_scrub;
pub mod hardware;
mod health;
pub mod meter;
pub mod mpi;
pub mod mps_broker;
pub mod oci;
mod pattern;
pub mod pmi_shim;
mod procfs;
mod proto;
pub mod shepherd;
mod spool;
mod tenant;
pub mod tenant_fabric;
mod tenants;
pub mod x11_relay;

use std::io;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;

use purr_net::poll::Waker;

// EXHAUSTIVE-CLOSED-DOMAIN: workspace-internal config struct constructed via struct literals
/// Where a node daemon finds things.
#[derive(Debug)]
pub struct NodeOptions {
    /// `NodeName`.
    pub name: String,
    /// The controller's socket, or the local end of a tunnel to it.
    pub controller: PathBuf,
    /// Where `node.sock` is made.
    pub run_dir: PathBuf,
    /// Where the runs of this node are recorded.
    pub spool_dir: PathBuf,
    /// A first connection to a controller that is about to start in the same process.
    pub link: Option<UnixStream>,
    /// Optional gate waited on after `node.sock` is bound and before connecting to the
    /// controller, so the caller can finish opening the tunnel exit port first.
    pub ready: Option<std::sync::mpsc::Receiver<()>>,
}

/// Runs the node daemon until `stop` is woken. Jobs keep running afterwards, and the next
/// daemon with the same spool directory takes them over.
///
/// # Errors
/// Returns an error if daemon setup (spool, sockets, or poller) fails or if the event loop
/// encounters an unrecoverable I/O error.
pub fn run(options: NodeOptions, stop: Waker) -> io::Result<()> {
    daemon::run(options, &stop)
}
