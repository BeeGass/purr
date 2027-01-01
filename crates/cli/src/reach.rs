//! The daemons of the nodes of a job, for the commands that have something to ask them: the
//! one of this host directly, the others through the way to other hosts.

use std::io;
use std::time::Duration;

use purr_core::step::{FromStep, Knock};
use purr_net::{Conn, paths};

use crate::ctl::Target;

/// How long a node may take to answer a question.
const PATIENCE: Duration = Duration::from_secs(10);

/// A connection to the daemon of a node of the cluster.
pub(crate) fn connect(home: &Target, node: &str) -> io::Result<Conn> {
    let run_dir = paths::find_run_dir();
    if home.is_own() && paths::local_node(&run_dir).as_deref() == Some(node) {
        Conn::connect(&paths::node(&run_dir))
    } else {
        home.node(node)
    }
}

/// Connects to `node` while keeping any gate routing header queued for coalescing with the
/// caller's opening `Knock` frame.
pub(crate) fn connect_queued(home: &Target, node: &str) -> io::Result<Conn> {
    let run_dir = paths::find_run_dir();
    if home.is_own() && paths::local_node(&run_dir).as_deref() == Some(node) {
        Conn::connect(&paths::node(&run_dir))
    } else {
        home.node_queued(node)
    }
}

/// Knocks on a node and returns what it answers first.
pub(crate) fn ask(home: &Target, node: &str, knock: &Knock) -> io::Result<FromStep> {
    let mut conn = connect_queued(home, node)?;
    conn.stream().set_read_timeout(Some(PATIENCE))?;
    conn.send(knock)?;
    conn.recv()?
        .ok_or_else(|| io::ErrorKind::UnexpectedEof.into())
}
