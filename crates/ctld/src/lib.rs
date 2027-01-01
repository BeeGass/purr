//! The controller process: one thread that owns the state machine and feeds it from sockets,
//! the store that makes its decisions durable, threads that answer large questions from
//! snapshots, and the controller's hooks.
//!
//! In the default disk mode the controller waits for durability before carrying out effects.
//! A standalone controller can opt into earlier replies or first launches after a recoverable
//! runtime write. Effects stay ordered and confirmation of node reports still waits for disk.

use std::io;
use std::net::TcpListener;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use purr_core::cluster::ClusterConfig;
use purr_net::poll::Waker;
use purr_net::tunnel::Tunnel;

mod absent;
mod admit;
mod ecosystem_live;
mod feed;
pub mod ha;
pub use ha::runtime as ha_runtime;
mod hooks;
pub mod import_slurm;
#[cfg(test)]
#[path = "../../../proof/accounting_cases.rs"]
mod lean;
mod log;
mod periods;
mod plugins;
mod previous;
mod query;
mod queue_query;
mod quota;
mod reader;
pub mod replica;
mod report;
mod requests;
mod server;
mod shares;
mod sight;
mod sites;
mod tokens;

pub use tokens::TokenSettings;

/// What the controller takes from the configuration files.
#[derive(Clone, Default)]
pub struct Settings {
    /// The cluster.
    pub cluster: ClusterConfig,
    /// `SlurmctldLogFile`; standard error if absent.
    pub log_file: Option<PathBuf>,
    /// Ids of `SlurmUser`, who has an operator's rights and runs the hooks of a root
    /// controller.
    pub slurm_user: Option<(u32, u32)>,
    /// Things the administrator should be told about.
    pub notices: Vec<String>,
    /// `KeepHistory`: for how long the records of finished jobs are kept, for ever if absent.
    pub keep_history: Option<Duration>,
    /// `CommitMode`: what is waited for before an answer. It takes a restart to change it.
    pub commit_mode: purr_core::cluster::CommitMode,
    /// `AuthAltTypes=auth/jwt`: tokens are accepted and made. Without it they are not.
    pub tokens: Option<TokenSettings>,
    /// Read by the controller, never included in the public cluster configuration.
    pub federation_key: Option<PathBuf>,
    /// Never included in public configuration queries.
    pub source: Option<std::sync::Arc<purr_conf::ConfigSource>>,
}

impl std::fmt::Debug for Settings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Settings")
            .field("cluster", &self.cluster)
            .field("log_file", &self.log_file)
            .field("slurm_user", &self.slurm_user)
            .field("notices", &self.notices)
            .field("keep_history", &self.keep_history)
            .field("commit_mode", &self.commit_mode)
            .field("tokens", &self.tokens)
            .field(
                "federation_key",
                &self.federation_key.as_ref().map(|_| "[REDACTED]"),
            )
            .field("source", &self.source.as_ref().map(|_| "[REDACTED]"))
            .finish()
    }
}

/// Where the controller lives and what it reaches other hosts with.
// EXHAUSTIVE-CLOSED-DOMAIN: workspace-internal config struct constructed via struct literals
#[derive(Debug)]
pub struct Options {
    /// Directory of the controller's socket.
    pub run_dir: PathBuf,
    /// Directory of the store.
    pub state_dir: PathBuf,
    /// Directory with links to the commands, put first in the `PATH` of hooks.
    pub commands: PathBuf,
    /// Carries clients on to the daemons of other hosts; without it that is refused. The
    /// controller's doors must have been opened on it; it is told where the nodes are.
    pub tunnel: Option<Arc<Tunnel>>,
    /// Where other hosts connect. The tunnel carries them to the controller's socket from the
    /// moment that socket is there.
    pub port: Option<TcpListener>,
    /// The connection of a node daemon in the same process, which is heard before anybody else.
    pub node: Option<UnixStream>,
}

/// Runs the controller until `stop` is woken, or a client with the right asks it to stop.
///
/// `load` reads the configuration, at the start and again for every reconfiguration. A
/// process that wants `SIGHUP`, `SIGUSR2`, `SIGTERM` and `SIGINT` handled here watches them
/// with [`purr_sys::signal::watch`] and passes the waker it gave that as `signals`.
///
/// # Errors
/// If the controller cannot start: the configuration cannot be read, the store cannot be
/// opened, or the socket cannot be created.
// GUARDRAIL-ALLOW(DESIGN-STRINGLY-ERR): owner=API-DESIGN reason=preserves daemon entrypoint Result<_, String> contract
pub fn run(
    load: impl FnMut() -> Result<Settings, String> + 'static,
    options: Options,
    stop: Waker,
    signals: Option<Waker>,
) -> io::Result<()> {
    server::Server::new(Box::new(load), options, stop, signals)?.run()
}
