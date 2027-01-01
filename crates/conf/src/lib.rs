//! Reading Slurm's configuration files, and the small grammars of its options.
//!
//! [`load`] reads `slurm.conf` and, from the same directory, `gres.conf`, `cgroup.conf` and
//! purr's own `purr.conf`. A file that cannot be understood is an error. A setting
//! that is understood but not honoured is never dropped in silence: it becomes a [`Notice`],
//! marked severe if jobs may do something, or the machine is exposed to something, that the
//! setting was there to prevent. A host that belongs to no cluster has only a `purr.conf`,
//! which [`load_peers`] reads.

pub mod grammar;

mod accounting;
mod budgets;
mod credits;
mod describe;
mod equipment;
mod export;
mod federation;
mod gpu_mode;
mod gpu_scrub;
mod gres;
mod load;
mod mpi;
mod nodes;
mod plugins;
mod settings;
mod soak;
mod syntax;
mod tenant;
#[cfg(test)]
mod tests;
mod topology;
mod unified;

use std::ffi::OsString;
use std::fmt;
use std::path::{Path, PathBuf};

use purr_core::cluster::{ClusterConfig, DeviceConfig, NodeConfig, PartitionConfig};
use purr_core::spec::MemReq;

pub use accounting::ecosystem::{
    EcosystemConfigError, parse_ecosystem_config, validate_ecosystem_config,
};
pub use describe::{accounting_settings, describe, exit_codes, or_never, scheduler_parameters};
pub use export::ConfigSource;
pub use load::{load, load_peers};
pub use mpi::{StepSettings, mpi_settings, step_settings};
pub use settings::ha::{
    ControllerEndpoint, DEFAULT_CONTROLLER_PORT, DEFAULT_HA_HEARTBEAT_MS, DEFAULT_HA_LEASE_MS,
    HaConfigError, HaSettings, MAX_ENDPOINT_LEN, MAX_HA_CONTROLLERS, MAX_HA_READ_REPLICAS,
    parse_controller_endpoint, parse_ha_directives, parse_ha_settings_from_config,
    parse_slurm_conf_ha_settings,
};
pub use soak::describe as soak_settings;
pub use unified::parse_toml_ha_settings;

/// What the configuration files say.
#[derive(Clone, Debug)]
pub struct Loaded {
    /// The cluster.
    pub cluster: ClusterConfig,
    /// Settings of the daemons.
    pub daemon: DaemonConfig,
    /// Settings that were not used.
    pub notices: Vec<Notice>,
    /// Every file that was read.
    pub files: Vec<PathBuf>,
    /// Accepted primary declarations, for local administrative export.
    pub source: Option<std::sync::Arc<ConfigSource>>,
}

/// Where the daemons live and keep their files.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DaemonConfig {
    /// Name in `SlurmctldHost`.
    pub controller_host: String,
    /// Address in `SlurmctldHost=name(address)`.
    pub controller_addr: Option<String>,
    /// `SlurmctldPort`.
    pub controller_port: u16,
    /// `StateSaveLocation`, without the `purr` subdirectory.
    pub state_dir: PathBuf,
    /// `SlurmdSpoolDir`; the caller expands `%n` and `%h`.
    pub spool_dir: PathBuf,
    /// `SlurmctldLogFile`.
    pub ctld_log: Option<PathBuf>,
    /// `SlurmdLogFile`.
    pub node_log: Option<PathBuf>,
    /// `SlurmUser`.
    pub slurm_user: Option<String>,
    /// `KeyFile` in `purr.conf`: the cluster key.
    pub key_file: Option<PathBuf>,
    /// `CommitMode` in `purr.conf`: what the controller waits for before it answers.
    pub commit_mode: purr_core::cluster::CommitMode,
    /// `PeerCluster` lines in `purr.conf`: the other clusters of this installation.
    pub peers: Vec<PeerCluster>,
    /// `AuthAltTypes=auth/jwt` with its `AuthAltParameters`; tokens are not used without it.
    pub jwt: Option<Jwt>,
    /// Dedicated controller-only secret for federation approvals.
    pub federation_key: Option<PathBuf>,
}

/// Where a controller listens unless told otherwise.
const CONTROLLER_PORT: u16 = 6817;

impl Default for DaemonConfig {
    fn default() -> Self {
        Self {
            controller_host: "localhost".into(),
            controller_addr: None,
            controller_port: CONTROLLER_PORT,
            state_dir: "/var/spool/slurmctld".into(),
            spool_dir: "/var/spool/slurmd".into(),
            ctld_log: None,
            node_log: None,
            slurm_user: None,
            key_file: None,
            commit_mode: purr_core::cluster::CommitMode::Disk,
            peers: Vec::new(),
            jwt: None,
            federation_key: None,
        }
    }
}

/// What `AuthAltParameters` says about tokens.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Jwt {
    /// `jwt_key`; without one, `jwt_hs256.key` in `StateSaveLocation`.
    pub key_file: Option<PathBuf>,
    /// `disable_token_creation`.
    pub only_operators_mint: bool,
    /// `max_token_lifespan`, in seconds.
    pub max_lifespan: Option<u64>,
}

/// Another cluster that works with this one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PeerCluster {
    /// Its `ClusterName`.
    pub name: String,
    /// `host:port` of its controller; without one the cluster is only let in.
    pub controller: Option<String>,
    /// The key shared with it.
    pub key_file: PathBuf,
}

/// A setting that was not used, and why it matters or does not.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Notice {
    /// File and line.
    pub place: String,
    /// The setting.
    pub key: String,
    /// What it means that the setting was not used.
    pub text: String,
    /// What jobs may do, or how safe the machine is, differs from what the file asks.
    pub severe: bool,
}

impl fmt::Display for Notice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}: {}", self.place, self.key, self.text)
    }
}

/// A configuration that cannot be used.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConfError {
    /// The file.
    pub file: PathBuf,
    /// The line, or zero if the file as a whole is at fault.
    pub line: usize,
    /// What is wrong.
    pub text: String,
}

impl fmt::Display for ConfError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.file.display())?;
        if self.line > 0 {
            write!(f, ":{}", self.line)?;
        }
        write!(f, ": {}", self.text)
    }
}

impl std::error::Error for ConfError {}

/// The configuration file of this machine: `$SLURM_CONF`, or else `/etc/slurm/slurm.conf`.
pub fn find() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("SLURM_CONF").filter(|p| !p.is_empty()) {
        return Some(path.into());
    }
    let standard = PathBuf::from("/etc/slurm/slurm.conf");
    standard.exists().then_some(standard)
}

/// The configuration file of a host that only submits jobs: that of [`find`], or where there
/// is none, a `purr.conf` of the machine or else of the user.
pub fn find_for_login() -> Option<PathBuf> {
    find().or_else(|| {
        let machine = PathBuf::from("/etc/purr/purr.conf");
        let config = std::env::var_os("XDG_CONFIG_HOME");
        let user = user_file(config, std::env::var_os("HOME"));
        [Some(machine), user]
            .into_iter()
            .flatten()
            .find(|path| path.exists())
    })
}

/// The `purr.conf` among the configuration files of a user.
fn user_file(config: Option<OsString>, home: Option<OsString>) -> Option<PathBuf> {
    let absolute = |dir: OsString| Some(PathBuf::from(dir)).filter(|d| d.is_absolute());
    let config = config.and_then(absolute);
    let config = config.or_else(|| Some(home.and_then(absolute)?.join(".config")));
    Some(config?.join("purr/purr.conf"))
}

/// True if `path` is a `purr.conf` with no `slurm.conf` beside it. Such a file describes no
/// cluster, only others that this host may use, and is read by [`load_peers`].
pub fn stands_alone(path: &Path) -> bool {
    path.file_name().is_some_and(|name| name == "purr.conf")
        && !path.with_file_name("slurm.conf").exists()
}

/// A one-node cluster for a machine without any configuration file: one partition, memory
/// shared out by CPU, and jobs held to what they ask for. It works on after a restart of the
/// machine without anybody seeing to it.
pub fn single_node(
    hostname: &str,
    cores: u16,
    threads_per_core: u16,
    mem_mb: u64,
    gpus: u32,
) -> Loaded {
    let mut node = NodeConfig::simple(hostname, cores.max(1), threads_per_core.max(1), mem_mb);
    node.addr = "127.0.0.1".into();
    node.devices = (0..gpus)
        .map(|i| DeviceConfig {
            kind: "gpu".into(),
            model: None,
            file: Some(format!("/dev/nvidia{i}")),
            units: 1,
            shared_as: None,
        })
        .collect();
    let mut partition = PartitionConfig::simple("main", vec![hostname.to_owned()]);
    partition.def_mem = Some(MemReq::PerCpu((mem_mb / u64::from(node.cpus())).max(1)));
    let mut cluster = ClusterConfig {
        name: "cluster".into(),
        nodes: vec![node],
        partitions: vec![partition],
        gres_types: if gpus > 0 {
            vec!["gpu".into()]
        } else {
            Vec::new()
        },
        ..ClusterConfig::default()
    };
    cluster.params.return_to_service = 2;
    let limits = &mut cluster.params.node;
    limits.constrain_cores = true;
    limits.constrain_ram = true;
    limits.constrain_swap = true;
    limits.constrain_devices = true;
    Loaded {
        cluster,
        daemon: DaemonConfig {
            controller_host: hostname.to_owned(),
            controller_addr: Some("127.0.0.1".into()),
            ..DaemonConfig::default()
        },
        notices: Vec::new(),
        files: Vec::new(),
        source: None,
    }
}
