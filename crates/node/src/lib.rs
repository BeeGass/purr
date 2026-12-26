//! What happens on a node: the daemon that takes the controller's orders, the shepherd that
//! runs one job, and what both need to know about the machine.
//!
//! The daemon starts a shepherd for every run, and a meter while runs hold GPUs, by executing
//! itself again, so the binary that calls [`run`] must pass `shepherd` commands on to
//! [`shepherd::main`] and `meter` commands to [`meter::main`].

mod cards;
mod cgroup;
mod daemon;
mod env;
mod gpu;
pub mod hardware;
mod health;
pub mod meter;
mod pattern;
mod procfs;
mod proto;
pub mod shepherd;
mod spool;
mod tenants;

use std::io;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;

use purr_net::poll::Waker;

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
}

/// Runs the node daemon until `stop` is woken. Jobs keep running afterwards, and the next
/// daemon with the same spool directory takes them over.
pub fn run(options: NodeOptions, stop: Waker) -> io::Result<()> {
    daemon::run(options, &stop)
}
