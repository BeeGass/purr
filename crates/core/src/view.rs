//! Questions about the cluster and their answers. Answering them changes nothing, so the
//! controller does it from a snapshot.

use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::cluster::{ClusterConfig, NodeConfig, PartitionConfig};
use crate::ids::{JobId, NodeIdx};
use crate::job::{Job, JobState};
pub use crate::machine::ecosystem::EcosystemView;
use crate::msg::{GpuReport, Hardware, JobSel, NodeStatus};
use crate::news::{NewsFilter, NewsView};
use crate::reserve::Reservation;
use crate::sched::{Explanation, Stats};
use crate::scope::ScopeView;
use crate::time::Time;

pub mod accounting;

/// A read-only question.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Query {
    /// Jobs in memory: pending, running and recently finished.
    Jobs(JobFilter),
    /// Nodes and partitions.
    Cluster,
    /// The configuration in use.
    Config,
    /// Counters.
    Stats,
    /// Records of finished jobs, plus the jobs in memory that match.
    History(HistoryFilter),
    /// The batch script of a job.
    Script(JobId),
    /// Whether the controller is there.
    Ping,
    /// Why a waiting job waits, and when it can expect to start.
    Explain(JobId),
    /// What happens, for as long as the connection lasts.
    News(NewsFilter),
    /// Scopes.
    Scopes(ScopeFilter),
    /// The accounts and what they have used.
    Accounts,
    /// The factors of the priority of every waiting job.
    Priorities,
    /// What `sreport` adds up.
    Report(accounting::ReportFilter),
    /// Whether accounting makes a difference here.
    Accounting,
    /// The script and environment of a batch job, which `purr rerun` submits again. Only its
    /// owner and root may ask: an environment holds secrets.
    Bundle(JobId),
    /// Snapshot of the active site configuration for the local daemon owner.
    ExportConfig,
    /// Raw crontab text for a user (`None` means the caller).
    Crontab(Option<u32>),
    /// List registered event triggers matching the filter.
    Triggers(crate::trigger::TriggerFilter),
    /// Compact columnar queue listing for `squeue`.
    Queue(crate::queue_view::QueueFilter),
    /// Live durable ecosystem state (WCKeys, burst buffers, power save, remote licenses).
    Ecosystem,
}

/// In a question: whoever asks, who may have another number where they are than in the cluster
/// that is asked. No user has this one.
pub const ME: u32 = u32::MAX;

/// Which jobs to return. Empty lists do not restrict anything.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobFilter {
    /// These jobs or arrays.
    pub jobs: Vec<JobSel>,
    /// Jobs of these users.
    pub uids: Vec<u32>,
    /// Jobs in these states.
    pub states: Vec<JobState>,
    /// Jobs in these partitions.
    pub partitions: Vec<String>,
    /// Jobs with these names.
    pub names: Vec<String>,
    /// Only what a listing of the queue shows: see [`crate::spec::brief`].
    pub brief: bool,
    /// Jobs in this scope or below it.
    pub scope: Option<String>,
}

/// Which scopes to return. What is absent does not restrict anything.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScopeFilter {
    /// Scopes of this user.
    pub uid: Option<u32>,
    /// This scope and those below it.
    pub within: Option<String>,
}

/// Which records to return.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryFilter {
    /// These jobs or arrays. Time limits do not apply to them unless given.
    pub jobs: Vec<JobSel>,
    /// Jobs of these users.
    pub uids: Vec<u32>,
    /// Jobs with these names.
    pub names: Vec<String>,
    /// Jobs in these partitions.
    pub partitions: Vec<String>,
    /// Jobs that ended after this time, or have not ended.
    pub since: Option<Time>,
    /// Jobs that were submitted before this time.
    pub until: Option<Time>,
    /// Include attempts that were followed by another one.
    pub duplicates: bool,
    /// Jobs in this scope or below it.
    pub scope: Option<String>,
}

/// An answer to a [`Query`].
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Answer {
    /// To `Jobs`.
    Jobs(JobsView),
    /// To `Cluster`.
    Cluster(ClusterView),
    /// To `Config`.
    Config(Box<ClusterConfig>),
    /// To `Stats`.
    Stats(Box<StatsView>),
    /// To `History`, ordered by job id and attempt.
    History(JobsView),
    /// To `Script`; `None` if there is no such job or it has no script.
    Script(Option<Vec<u8>>),
    /// To `Ping`.
    Pong {
        /// `ClusterName`.
        cluster: String,
        /// Version of purr.
        version: String,
        /// Host the controller runs on.
        host: String,
        /// When it started.
        started: Time,
    },
    /// To `Explain`, one entry for each partition the job is queued in; empty if it is not
    /// waiting for resources.
    Explained(Vec<Explanation>),
    /// To `News`: one at once, then one whenever there is something new.
    News(NewsView),
    /// To `Scopes`, by user and path: the controller's clock, and the scopes.
    Scopes(Time, Vec<ScopeView>),
    /// To `Accounts`.
    Accounts(Box<accounting::AccountsView>),
    /// To `Priorities`.
    Priorities(Box<accounting::PrioritiesView>),
    /// To `Report`.
    Report(Box<accounting::ReportView>),
    /// To `Accounting`.
    Accounting(bool),
    /// To `Bundle`.
    Bundle(Box<Bundle>),
    /// Source path, whether the file is unified TOML, and the serialized settings.
    ConfigFile(String, bool, String),
    /// Raw crontab text for the queried user, if installed.
    Crontab(Option<Vec<u8>>),
    /// Matching registered event triggers.
    Triggers(Vec<crate::trigger::TriggerView>),
    /// To `Queue`.
    Queue(Box<crate::queue_view::QueueView>),
    /// To `Ecosystem`.
    Ecosystem(Box<EcosystemView>),
}

/// What a batch job was made of besides what its record holds.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Bundle {
    /// The batch script.
    pub script: Option<Vec<u8>>,
    /// The environment: NUL-terminated `NAME=value` strings.
    pub env: Vec<u8>,
}

/// Names behind the indices in job records.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Names {
    /// `ClusterName`.
    pub cluster: String,
    /// Node names.
    pub nodes: Arc<Vec<String>>,
    /// Partition names.
    pub partitions: Arc<Vec<String>>,
    /// Generic resource names.
    pub gres: Arc<Vec<String>>,
}

/// A set of jobs.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct JobsView {
    /// The controller's clock.
    pub now: Time,
    /// Names behind the indices.
    pub names: Names,
    /// Hardware threads that come with each core, by node.
    pub threads: Arc<Vec<u16>>,
    /// The jobs by increasing id.
    pub jobs: Vec<Arc<Job>>,
    /// Planned starts of some waiting jobs, by increasing id.
    pub planned: Vec<(JobId, Time)>,
    /// How many tasks of an array may run at once, by array.
    pub throttles: Vec<(JobId, u32)>,
    /// Ids that were asked for and do not exist.
    pub missing: Vec<JobSel>,
    /// Whoever asked, as this cluster knows them.
    pub me: u32,
    /// Login names of the users of these jobs, for one who asks from another cluster, where
    /// their numbers may mean others.
    pub users: Vec<(u32, String)>,
}

impl JobsView {
    /// True if this user is among those that were asked for, of whom one may be [`ME`].
    #[must_use]
    pub fn asked_for(&self, uids: &[u32], uid: u32) -> bool {
        uids.contains(&uid) || uid == self.me && uids.contains(&ME)
    }
}

/// One node.
#[derive(Clone, Debug, Serialize, Deserialize)]
// GUARDRAIL-ALLOW(DESIGN-BOOL-STATE-MATRIX): owner=API-DESIGN reason=orthogonal flags (responding, completing, planned)
pub struct NodeView {
    /// Its index.
    pub node: NodeIdx,
    /// Its configuration.
    pub config: Arc<NodeConfig>,
    /// Its administrative state.
    pub status: NodeStatus,
    /// Its hardware, once it has registered.
    pub hardware: Option<Arc<Hardware>>,
    /// It is connected.
    pub responding: bool,
    /// Time of the last registration.
    pub seen: Option<Time>,
    /// Hardware threads held by jobs.
    pub alloc_cpus: u32,
    /// Memory held by jobs in MB.
    pub alloc_mem_mb: u64,
    /// Units held on each device.
    pub alloc_devices: Vec<u32>,
    /// Counted resources held, by position in the configuration.
    pub alloc_counts: Vec<u32>,
    /// Jobs that hold resources here.
    pub jobs: u32,
    /// Some of them are being cleaned up.
    pub completing: bool,
    /// A waiting job is planned to use it.
    pub planned: bool,
    /// Free memory in MB, as last reported.
    pub free_mem_mb: u64,
    /// Load average times 100, as last reported.
    pub load: u32,
    /// What its GPUs were last measured to do. `None` while the node is away or has never
    /// measured.
    pub gpus: Option<Box<GpuReport>>,
    /// Latest health sample from this connection, without job details.
    #[serde(deserialize_with = "crate::format::since_4")]
    #[serde(skip_serializing_if = "crate::format::before_4")]
    pub health: Option<crate::soak::Health>,
    /// Administrative reboot status without the site's executable path.
    #[serde(
        deserialize_with = "crate::format::since_5",
        skip_serializing_if = "crate::format::before_5"
    )]
    pub reboot: Option<(crate::reboot::After, bool)>,
}

/// Nodes and partitions.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ClusterView {
    /// The controller's clock.
    pub now: Time,
    /// `ClusterName`.
    pub name: String,
    /// Configured nodes.
    pub nodes: Vec<NodeView>,
    /// Configured partitions with their current states.
    pub partitions: Vec<PartitionConfig>,
    /// Reservations by name.
    pub reservations: Vec<Reservation>,
    /// Licences, in the order of the configuration.
    #[serde(skip_serializing_if = "crate::format::before_3")]
    pub licenses: Vec<LicenseView>,
}

/// How many of a licence there are and who has them.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LicenseView {
    /// Its name.
    pub name: String,
    /// How many the cluster has.
    pub total: u32,
    /// How many jobs hold.
    pub used: u32,
    /// How many reservations that are on keep for their jobs.
    pub reserved: u32,
}

/// Counters for `sdiag`.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct StatsView {
    /// The controller's clock.
    pub now: Time,
    /// When the controller started.
    pub started: Time,
    /// Scheduler counters.
    pub sched: Stats,
    /// Time spent in the scheduler, in microseconds: last, longest, total.
    pub sched_us: [u64; 3],
    /// Jobs waiting for resources.
    pub queued: u64,
    /// Jobs submitted, started, finished, cancelled since the start.
    pub submitted: u64,
    /// Jobs started.
    pub started_jobs: u64,
    /// Jobs finished.
    pub finished: u64,
    /// Pending jobs.
    pub pending: u64,
    /// Running jobs.
    pub running: u64,
    /// Requests by kind: name, count, total microseconds.
    pub requests: Vec<(String, u64, u64)>,
    /// Batches written to the log, bytes written, total microseconds spent syncing.
    pub log: [u64; 3],
    /// Resident memory of the controller in KB.
    pub rss_kb: u64,
    /// Durable job mail totals and the outstanding count, without recipient data.
    #[serde(
        deserialize_with = "crate::format::since_5",
        skip_serializing_if = "crate::format::before_5"
    )]
    pub mail: crate::mail::Summary,
}
