//! What a user asked for.

use std::cell::Cell;
use std::fmt;

use serde::de::Error as _;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::ids::{BlobId, JobId};
use crate::outcome::Condition;
use crate::time::{Span, Time};

/// Heterogeneous submissions take consecutive job IDs. Only the controller
/// creates these identities, after authenticating all component requests.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Group {
    /// First component's job ID.
    pub first: JobId,
    /// Number of components, including the first.
    pub count: u32,
}

impl Group {
    /// Limit the number of components sharing a submission transaction.
    pub const MAX: usize = 32;

    /// Job identifiers, in the order of the submission.
    pub fn jobs(self) -> impl Iterator<Item = JobId> {
        (0..self.count.min(Self::MAX as u32))
            .filter_map(move |n| self.first.0.checked_add(n).map(JobId))
    }

    /// The commit must contain every requested ID exactly once. A representable
    /// successor is required so admission cannot wrap the job counter.
    #[must_use]
    pub fn complete(self, chosen: impl IntoIterator<Item = JobId>) -> bool {
        if !(2..=Self::MAX as u32).contains(&self.count)
            || self.first.0.checked_add(self.count).is_none()
        {
            return false;
        }
        let mut missing = u32::MAX >> (32 - self.count);
        for JobId(id) in chosen {
            let Some(bit) = id
                .checked_sub(self.first.0)
                .and_then(|n| 1u32.checked_shl(n))
            else {
                return false;
            };
            if missing & bit == 0 {
                return false;
            }
            missing &= !bit;
        }
        missing == 0
    }
}

/// How a job came to be, which decides what runs where.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum JobKind {
    /// `sbatch`: a script on the first node.
    #[default]
    Batch,
    /// `srun` outside an allocation: one parallel command tied to a client.
    Run,
    /// `salloc`: resources tied to a client that starts its own steps.
    Alloc,
}

impl JobKind {
    /// True if the job must not outlive the client that submitted it.
    #[must_use]
    pub const fn is_interactive(self) -> bool {
        matches!(self, Self::Run | Self::Alloc)
    }
}

thread_local! {
    static BRIEF: Cell<bool> = const { Cell::new(false) };
}

/// Runs `encode` so that the parts of a job which no listing shows are written empty: resource
/// limits, supplementary groups and the submitted line, together about half of a job.
#[must_use]
pub fn brief<T>(encode: impl FnOnce() -> T) -> T {
    let before = BRIEF.replace(true);
    let out = encode();
    BRIEF.set(before);
    out
}

/// `serialize_with` for a part that [`brief`] leaves out.
fn unless_brief<T: Serialize + Default, S: Serializer>(part: &T, s: S) -> Result<S::Ok, S::Error> {
    if BRIEF.get() {
        T::default().serialize(s)
    } else {
        part.serialize(s)
    }
}

/// The label of a job whose script and environment are kept with its record, so that
/// `purr rerun` can submit it again: `sbatch --bundle` sets it.
pub const BUNDLE_LABEL: &str = "purr.bundle";

/// Identifies opt-in, immutable inputs to an agent command. The key index is derived
/// from retained jobs, so the stored job and event formats need no new fields.
pub const CONTENT_LABEL: &str = "purr.cache.v1";

/// Requested execution identity for a local administrator's batch job.
/// The controller resolves both selectors and removes this request before
/// admission. It never accepts a supplied credential as proof of authority.
#[derive(Clone, Debug, Default, Hash, PartialEq, Eq, Serialize, Deserialize)]
pub struct BatchIdentity {
    /// Numeric UID or a login name.
    pub user: Option<String>,
    /// Numeric primary GID or a group name.
    pub group: Option<String>,
}

/// Identity of a user as reported by the kernel for a local socket.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cred {
    /// User id.
    pub uid: u32,
    /// Primary group id.
    pub gid: u32,
    /// Supplementary groups.
    #[serde(serialize_with = "unless_brief")]
    pub groups: Vec<u32>,
}

/// A memory request or limit, in MB.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum MemReq {
    /// `--mem`.
    PerNode(u64),
    /// `--mem-per-cpu`; applies to every allocated CPU.
    PerCpu(u64),
    /// `--mem-per-gpu`.
    PerGpu(u64),
    /// `--mem=0`: everything the node has.
    WholeNode,
}

/// What a generic resource count applies to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Per {
    /// `--gres`, `--gpus-per-node`.
    Node,
    /// `--gpus-per-task`.
    Task,
    /// `--gpus`.
    Job,
}

/// A request for a generic resource.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct GresReq {
    /// Resource name, for example "gpu" or "shard".
    pub kind: String,
    /// Model, for example "a100".
    pub model: Option<String>,
    /// How many.
    pub count: u32,
    /// Of what.
    pub per: Per,
}

/// A `--constraint` expression over node features.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Constraint {
    /// The node has this feature.
    Has(String),
    /// Every part holds.
    All(#[serde(deserialize_with = "nested")] Vec<Constraint>),
    /// At least one part holds.
    Any(#[serde(deserialize_with = "nested")] Vec<Constraint>),
    /// The part does not hold.
    Not(#[serde(deserialize_with = "nested")] Box<Constraint>),
    /// `feature*count`: at least so many of the nodes match.
    Count(#[serde(deserialize_with = "nested")] Box<Constraint>, u32),
    /// `[a|b]`: all nodes match the same one of these.
    OneOf(#[serde(deserialize_with = "nested")] Vec<Constraint>),
}

/// How deep a `--constraint` may nest. Decoding recurses, so without a limit one request
/// could overflow the stack of whoever reads it.
const MAX_NESTING: u32 = 64;

/// Decodes the inside of a [`Constraint`], one level further down.
fn nested<'de, D: Deserializer<'de>, T: Deserialize<'de>>(d: D) -> Result<T, D::Error> {
    thread_local! {
        static DEPTH: Cell<u32> = const { Cell::new(0) };
    }
    let depth = DEPTH.get();
    if depth >= MAX_NESTING {
        return Err(D::Error::custom("constraint is nested too deeply"));
    }
    DEPTH.set(depth + 1);
    let inner = T::deserialize(d);
    DEPTH.set(depth);
    inner
}

impl Constraint {
    /// The original step protocol only has the four boolean forms.
    /// Whether this constraint uses only protocol 1 and 2 variants.
    #[must_use]
    pub fn known_to_first_client(&self) -> bool {
        match self {
            Self::Has(_) => true,
            Self::All(parts) | Self::Any(parts) => parts.iter().all(Self::known_to_first_client),
            Self::Not(inner) => inner.known_to_first_client(),
            Self::Count(..) | Self::OneOf(_) => false,
        }
    }

    /// True if a node with these features may be part of an allocation that satisfies the
    /// expression. Counts and matching ORs say more about the nodes together: see
    /// [`Self::parts`].
    #[must_use]
    pub fn matches(&self, features: &[String]) -> bool {
        match self {
            Self::Has(name) => features.iter().any(|f| f == name),
            Self::Any(parts) => parts.iter().any(|p| p.matches(features)),
            Self::Not(part) => !part.matches(features),
            Self::All(_) | Self::Count(..) | Self::OneOf(_) => {
                let parts = self.parts();
                let one_of = parts.one_of;
                parts.each.iter().all(|p| p.matches(features))
                    && (one_of.is_empty() || one_of.iter().any(|p| p.matches(features)))
                    // With several counts every node has to have one of what is counted.
                    && (parts.counts.len() < 2
                        || parts.counts.iter().any(|(p, _)| p.matches(features)))
            }
        }
    }

    /// What the expression says about each node, and about the nodes together.
    #[must_use]
    pub fn parts(&self) -> Parts<'_> {
        let mut parts = Parts::default();
        self.sort_into(&mut parts);
        parts
    }

    fn sort_into<'a>(&'a self, parts: &mut Parts<'a>) {
        match self {
            Self::All(all) => all.iter().for_each(|p| p.sort_into(parts)),
            Self::Count(of, n) => parts.counts.push((of, *n)),
            Self::OneOf(any) => parts.one_of = any,
            Self::Has(_) | Self::Any(_) | Self::Not(_) => parts.each.push(self),
        }
    }

    /// `[a*2&b*4]`: counts that stand together.
    fn is_counted_list(&self) -> bool {
        let count = |p: &Self| matches!(p, Self::Count(..));
        matches!(self, Self::All(parts) if parts.len() > 1 && parts.iter().all(count))
    }
}

/// The parts of a [`Constraint`].
#[derive(Clone, Debug, Default)]
pub struct Parts<'a> {
    /// What every node has to match.
    pub each: Vec<&'a Constraint>,
    /// `[a|b]`: all nodes match the same one of these.
    pub one_of: &'a [Constraint],
    /// `[a*2&b*4]` or `a*2`: at least so many nodes, each counted once, match these.
    pub counts: Vec<(&'a Constraint, u32)>,
}

impl fmt::Display for Constraint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // A count as it stands within brackets.
        fn count(f: &mut fmt::Formatter<'_>, of: &Constraint, n: u32) -> fmt::Result {
            match of {
                Constraint::All(_) | Constraint::Any(_) => write!(f, "({of})*{n}"),
                Constraint::Has(_)
                | Constraint::Not(_)
                | Constraint::Count(..)
                | Constraint::OneOf(_) => write!(f, "{of}*{n}"),
            }
        }
        fn join(f: &mut fmt::Formatter<'_>, parts: &[Constraint], sep: char) -> fmt::Result {
            for (i, part) in parts.iter().enumerate() {
                if i > 0 {
                    write!(f, "{sep}")?;
                }
                match part {
                    part if part.is_counted_list() => write!(f, "{part}")?,
                    Constraint::All(_) | Constraint::Any(_) => write!(f, "({part})")?,
                    // Joined with others, a count is written in brackets.
                    Constraint::Count(of, n) => {
                        f.write_str("[")?;
                        count(f, of, *n)?;
                        f.write_str("]")?;
                    }
                    part => write!(f, "{part}")?,
                }
            }
            Ok(())
        }
        match self {
            Self::Has(name) => f.write_str(name),
            list if list.is_counted_list() => {
                let Self::All(parts) = list else {
                    return Ok(());
                };
                f.write_str("[")?;
                for (i, part) in parts.iter().enumerate() {
                    if i > 0 {
                        f.write_str("&")?;
                    }
                    if let Self::Count(of, n) = part {
                        count(f, of, *n)?;
                    }
                }
                f.write_str("]")
            }
            Self::All(parts) => join(f, parts, '&'),
            Self::Any(parts) => join(f, parts, '|'),
            Self::Not(part) => write!(f, "!{part}"),
            // Without brackets only one feature may be counted.
            Self::Count(of, n) => {
                if let Self::Has(_) = **of {
                    return count(f, of, *n);
                }
                f.write_str("[")?;
                count(f, of, *n)?;
                f.write_str("]")
            }
            Self::OneOf(parts) => {
                f.write_str("[")?;
                join(f, parts, '|')?;
                f.write_str("]")
            }
        }
    }
}

/// Selection has already happened by the time the step client hears about it. An older
/// client must still be able to read the peers and layout after a new kind of constraint.
fn constraint_for_peer<'a, S: Serializer>(
    value: impl Into<Option<&'a Constraint>>,
    s: S,
) -> Result<S::Ok, S::Error> {
    value
        .into()
        .filter(|c| !crate::format::omit_from_grant(c) || c.known_to_first_client())
        .serialize(s)
}

/// The resources a job needs.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Resources {
    /// Smallest acceptable number of nodes; zero if not given.
    pub min_nodes: u32,
    /// Largest acceptable number of nodes.
    pub max_nodes: Option<u32>,
    /// `--ntasks`.
    pub ntasks: Option<u32>,
    /// `--ntasks-per-node`.
    pub ntasks_per_node: Option<u32>,
    /// `--cpus-per-task`.
    pub cpus_per_task: Option<u32>,
    /// `--threads-per-core=1` or `--hint=nomultithread`: use one thread per core.
    pub one_thread_per_core: bool,
    /// Memory; the partition default applies when absent.
    pub mem: Option<MemReq>,
    /// Generic resources.
    pub gres: Vec<GresReq>,
    /// `--exclusive`: whole nodes.
    pub exclusive: bool,
    /// `--constraint`.
    #[serde(serialize_with = "constraint_for_peer")]
    pub constraint: Option<Constraint>,
    /// `--nodelist`: nodes that must be part of the allocation.
    pub nodelist: Vec<String>,
    /// `--exclude`: nodes that must not be.
    pub exclude: Vec<String>,
    /// `--reservation`: use the nodes of this reservation while it lasts, and no others.
    pub reservation: Option<String>,
    /// What was asked for besides.
    #[serde(
        deserialize_with = "crate::format::since_3",
        skip_serializing_if = "crate::format::before_3"
    )]
    pub extras: Option<Box<Extras>>,
}

/// Configured minima applied separately to every node of an allocation.
/// A dimension of zero does not filter the eligible nodes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct NodeMinimum {
    /// Physical sockets per node.
    pub sockets: u16,
    /// Physical cores on each socket.
    pub cores: u16,
    /// Hardware threads per core.
    pub threads: u16,
    /// Configured temporary disk space in MiB.
    pub tmp_mb: u64,
}

impl NodeMinimum {
    /// A node must meet every requested dimension at the same time.
    #[must_use]
    pub fn fits(self, capacity: Self) -> bool {
        self.sockets <= capacity.sockets
            && self.cores <= capacity.cores
            && self.threads <= capacity.threads
            && self.tmp_mb <= capacity.tmp_mb
    }
}

/// Hard constraints on each physical CPU package of a selected node.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SocketPlacement {
    /// Maximum local ranks per package. Zero leaves the count unrestricted.
    pub tasks: u32,
    /// Exactly this many packages provide the normalized per-node GPU
    /// requests in equal groups. Zero keeps ordinary device placement.
    pub gpu_sockets: u16,
    /// Each rank asks for distinct physical cores when core binding is explicit.
    pub bind_cores: bool,
}

/// What a job asked for besides, which most jobs do not. Kept apart so that those pay nothing
/// for it, and absent altogether if nothing of it is asked for.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Extras {
    /// `--licenses`, as written.
    pub licenses: Option<String>,
    /// `--prefer`: features that are tried first, in place of the constraint.
    pub prefer: Option<Constraint>,
    /// `--contiguous`.
    pub contiguous: bool,
    /// `--spread-job`.
    pub spread: bool,
    /// `--segment`: so many nodes together in one block.
    pub segment: Option<u32>,
    /// `--switches`: the most leaf switches, and the longest wait for that.
    pub switches: Option<(u32, Option<Span>)>,
    /// Minimum CPUs for each whole GPU on the node, independent of task count.
    pub cpus_per_gpu: Option<u32>,
    /// `--time-min`: lower bound for a shorter backfill grant.
    pub time_min: Option<Span>,
    /// Total power and bandwidth claims for this allocation.
    pub budget: crate::budget::Demand,
    /// Optional name within the site's hardware profiles.
    #[serde(
        deserialize_with = "crate::format::since_4",
        skip_serializing_if = "crate::format::before_4"
    )]
    pub hardware_profile: Option<String>,
    /// Prefer nodes with a verified copy of a named dataset.
    #[serde(
        deserialize_with = "crate::format::since_4",
        skip_serializing_if = "crate::format::before_4"
    )]
    pub dataset: Option<String>,
    /// Controller-assigned historical draw. It cannot lower an explicit charge.
    #[serde(
        deserialize_with = "crate::format::since_4",
        skip_serializing_if = "crate::format::before_4"
    )]
    pub learned_watts: u32,
    /// Independent bounds on fabric, power and other site-defined layers.
    #[serde(
        deserialize_with = "crate::format::since_4",
        skip_serializing_if = "crate::format::before_4"
    )]
    pub domains: Vec<crate::domains::Bound>,
    /// The immutable placement subset approved before submission.
    #[serde(
        deserialize_with = "crate::format::since_4",
        skip_serializing_if = "crate::format::before_4"
    )]
    pub policy_nodes: Option<Vec<crate::plugin::Permit>>,
    /// Per-node minima, independent of how many tasks the job will run.
    #[serde(
        deserialize_with = "crate::format::since_4",
        skip_serializing_if = "crate::format::before_4"
    )]
    pub node_minimum: NodeMinimum,
    /// Minimum logical CPUs to allocate on each selected node.
    #[serde(
        deserialize_with = "crate::format::since_4",
        skip_serializing_if = "crate::format::before_4"
    )]
    pub min_cpus: u32,
    /// Explicit opt-in to a managed GPU pool.
    #[serde(
        deserialize_with = "crate::format::since_4",
        skip_serializing_if = "crate::format::before_4"
    )]
    pub gpu_sharing: Option<crate::gpu_mode::Consent>,
    /// Optional physical-package constraints on CPU and device selection.
    #[serde(
        deserialize_with = "crate::format::since_4",
        skip_serializing_if = "crate::format::before_4"
    )]
    pub socket: Option<SocketPlacement>,
    /// Caller requirement, independent of the controller's assigned tenant.
    #[serde(
        deserialize_with = "crate::format::since_5",
        skip_serializing_if = "crate::format::before_5"
    )]
    pub require_tenant: Option<String>,
    /// Transient request for sbatch --uid and --gid. Removed at the RPC boundary.
    #[serde(
        deserialize_with = "crate::format::since_5",
        skip_serializing_if = "crate::format::before_5"
    )]
    pub run_as: Option<Box<BatchIdentity>>,
    /// Explicit allocation-wide operating system CPU reservation per node.
    #[serde(
        deserialize_with = "crate::format::since_5",
        skip_serializing_if = "crate::format::before_5"
    )]
    pub specialization: Option<crate::specialization::Request>,
}

impl Resources {
    /// A job-specific reservation, including an explicit override of zero.
    #[must_use]
    pub fn specialization(&self) -> Option<crate::specialization::Request> {
        self.extras.as_deref()?.specialization
    }

    /// Task or GPU placement local to a physical package.
    #[must_use]
    pub fn socket_placement(&self) -> Option<SocketPlacement> {
        self.extras.as_deref()?.socket
    }

    /// GPU counts per requested package, in option syntax.
    pub fn socket_gpus(&self) -> impl Iterator<Item = String> + '_ {
        let count = self
            .socket_placement()
            .map_or(0, |s| u32::from(s.gpu_sockets));
        self.gres
            .iter()
            .filter(move |g| count != 0 && g.kind == "gpu")
            .map(move |g| {
                let model = g
                    .model
                    .as_deref()
                    .map(|m| format!("{m}:"))
                    .unwrap_or_default();
                format!("{model}{}", g.count / count)
            })
    }

    /// Per-node processor floor, independent of the task count.
    #[must_use]
    pub fn min_cpus(&self) -> u32 {
        self.extras.as_ref().map_or(0, |e| e.min_cpus)
    }

    /// Hard placement bounds specified by the submitter.
    #[must_use]
    pub fn domains(&self) -> &[crate::domains::Bound] {
        self.extras.as_ref().map_or(&[], |e| e.domains.as_slice())
    }

    /// A cache preference, independent of hardware constraints.
    #[must_use]
    pub fn dataset(&self) -> Option<&str> {
        self.extras.as_ref()?.dataset.as_deref()
    }

    /// The hardware profile selected for an exclusive partition.
    #[must_use]
    pub fn hardware_profile(&self) -> Option<&str> {
        self.extras.as_ref()?.hardware_profile.as_deref()
    }

    /// Fail the job if the partition cannot supply exactly this tenant policy.
    #[must_use]
    pub fn required_tenant(&self) -> Option<&str> {
        self.extras.as_ref()?.require_tenant.as_deref()
    }

    /// No consent is inferred from a partition, account, name or GPU request.
    #[must_use]
    pub fn gpu_consent(&self) -> Option<crate::gpu_mode::Consent> {
        self.extras.as_deref()?.gpu_sharing
    }

    /// Stamp the authenticated identity before comparing or scheduling a request.
    pub fn bind_gpu_owner(&mut self, uid: u32, guarded: bool) {
        if guarded
            && self.gpu_consent().is_none()
            && self.gres.iter().any(|g| g.kind == "gpu" && g.count > 0)
            && (self.min_nodes > 1
                || self.nodelist.len() > 1
                || self.max_nodes != Some(1) && self.ntasks.unwrap_or(1) > 1)
        {
            self.exclusive = true;
        }
        if let Some(c) = self.extras.as_mut().and_then(|e| e.gpu_sharing.as_mut()) {
            c.uid = uid;
        }
    }

    /// A filter result remains mandatory for every scheduling pass.
    #[must_use]
    pub fn policy_nodes(&self) -> Option<&[crate::plugin::Permit]> {
        self.extras.as_deref()?.policy_nodes.as_deref()
    }

    /// Per-node requirements, with zeroes for unrestricted dimensions.
    #[must_use]
    pub fn node_minimum(&self) -> NodeMinimum {
        self.extras
            .as_deref()
            .map_or_else(NodeMinimum::default, |e| e.node_minimum)
    }

    /// Requested capacity before site floors.
    #[must_use]
    pub fn budget(&self) -> crate::budget::Demand {
        self.extras.as_ref().map_or_else(Default::default, |e| {
            let mut demand = e.budget;
            demand.watts = demand.watts.max(e.learned_watts);
            demand
        })
    }

    /// The shortest duration acceptable to the submitter, if the time is flexible.
    #[must_use]
    pub fn time_min(&self) -> Option<Span> {
        self.extras.as_ref().and_then(|e| e.time_min)
    }

    /// `--cpus-per-gpu`, or zero if the task count alone decides.
    #[must_use]
    pub fn cpus_per_gpu(&self) -> u32 {
        self.extras
            .as_ref()
            .and_then(|e| e.cpus_per_gpu)
            .unwrap_or(0)
    }

    /// Total CPUs the GPUs of this request require at least.
    #[must_use]
    pub fn gpu_cpus(&self, nodes: u64, tasks: u64) -> u64 {
        let per = u64::from(self.cpus_per_gpu());
        if per == 0 {
            return 0;
        }
        self.gres
            .iter()
            .filter(|g| g.kind == "gpu")
            .map(|g| {
                let times = match g.per {
                    Per::Job => 1,
                    Per::Node => nodes,
                    Per::Task => tasks,
                };
                times.saturating_mul(u64::from(g.count)).saturating_mul(per)
            })
            .fold(0, u64::saturating_add)
    }

    /// `--licenses`.
    #[must_use]
    pub fn licenses(&self) -> Option<&str> {
        self.extras.as_ref()?.licenses.as_deref()
    }

    /// `--prefer`.
    #[must_use]
    pub fn prefer(&self) -> Option<&Constraint> {
        self.extras.as_ref()?.prefer.as_ref()
    }

    /// `--contiguous`.
    #[must_use]
    pub fn contiguous(&self) -> bool {
        self.extras.as_ref().is_some_and(|e| e.contiguous)
    }

    /// `--spread-job`.
    #[must_use]
    pub fn spread(&self) -> bool {
        self.extras.as_ref().is_some_and(|e| e.spread)
    }

    /// `--segment`.
    #[must_use]
    pub fn segment(&self) -> Option<u32> {
        self.extras.as_ref()?.segment
    }

    /// `--switches`.
    #[must_use]
    pub fn switches(&self) -> Option<(u32, Option<Span>)> {
        self.extras.as_ref()?.switches
    }

    /// Changes what is asked for besides.
    pub fn set_extras(&mut self, change: impl FnOnce(&mut Extras)) {
        let mut extras = self.extras.take().unwrap_or_default();
        change(&mut extras);
        self.extras = (*extras != Extras::default()).then_some(extras);
    }
}

/// What a dependency refers to: a job, all tasks of an array, or one of them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DepJob {
    /// Id of the job or array.
    pub job: JobId,
    /// Index of the task, if only one is meant.
    pub task: Option<u32>,
}

impl From<JobId> for DepJob {
    fn from(job: JobId) -> Self {
        Self { job, task: None }
    }
}

impl fmt::Display for DepJob {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.task {
            Some(task) => write!(f, "{}_{task}", self.job),
            None => self.job.fmt(f),
        }
    }
}

/// One condition of a `--dependency`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum DepTerm {
    /// `after:job[+minutes]`: the job started, at least this long ago.
    After(DepJob, Span),
    /// `afterany:job`: the job ended.
    AfterAny(DepJob),
    /// `afterok:job`: the job succeeded.
    AfterOk(DepJob),
    /// `afternotok:job`: the job ended without succeeding.
    AfterNotOk(DepJob),
    /// `aftercorr:job`: the task with the same index in that array succeeded.
    AfterCorr(DepJob),
    /// `singleton`: no older job of this user with this name is active.
    Singleton,
    /// `afterif:job:name.lt.value`: the job succeeded, and its outcome meets all of these.
    AfterIf(DepJob, Vec<Condition>),
}

/// A whole `--dependency` option.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Dependency {
    /// True for a comma list (all must hold), false for a `?` list (one is enough).
    pub all: bool,
    /// The conditions.
    pub terms: Vec<DepTerm>,
}

impl Dependency {
    /// Counted after expanding array selectors, before the controller removes duplicates.
    pub const MAX_TERMS: usize = 10_000;
}

/// `--signal`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WarnSignal {
    /// Signal number.
    pub signal: i32,
    /// How long before the time limit it is sent.
    pub before: Span,
    /// `B:`: only the batch shell gets it.
    pub batch_only: bool,
}

/// An inclusive range of array task indices with a step.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskRange {
    /// First index.
    pub first: u32,
    /// Last index, inclusive.
    pub last: u32,
    /// Distance between indices, at least one.
    pub step: u32,
}

/// `--array`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArraySpec {
    /// The index ranges.
    pub ranges: Vec<TaskRange>,
    /// `%N`: at most this many tasks at a time.
    pub max_running: Option<u32>,
}

impl ArraySpec {
    /// Every task index once, in increasing order. `None` if there are more than `limit`.
    #[must_use]
    pub fn tasks(&self, limit: usize) -> Option<Vec<u32>> {
        let mut out = Vec::new();
        for r in &self.ranges {
            let step = r.step.max(1);
            if r.last < r.first {
                continue;
            }
            if ((r.last - r.first) / step) as usize >= limit - out.len() {
                return None;
            }
            out.extend((r.first..=r.last).step_by(step as usize));
        }
        out.sort_unstable();
        out.dedup();
        Some(out)
    }
}

/// Where the standard streams go. Patterns such as `%j` are expanded on the node.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stdio {
    /// `--input`.
    pub stdin: Option<String>,
    /// `--output`.
    pub stdout: Option<String>,
    /// `--error`; the same file as stdout when absent.
    pub stderr: Option<String>,
    /// `--open-mode`: append (true), truncate (false) or the default.
    pub append: Option<bool>,
}

/// Options that shape how tasks run rather than what they are given.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
// EXHAUSTIVE-CLOSED-DOMAIN: workspace-internal config struct constructed via struct literals
// GUARDRAIL-ALLOW(DESIGN-BOOL-STATE-MATRIX): owner=API-DESIGN reason=orthogonal flags (label, unbuffered, kill_on_bad_exit, overcommit)
pub struct TaskOptions {
    /// `--label`: prefix output lines with the task number.
    pub label: bool,
    /// `--unbuffered`: forward output as it comes instead of by lines.
    pub unbuffered: bool,
    /// `--pty`: run the first task in a pseudo terminal of this size (rows, columns).
    pub pty: Option<(u16, u16)>,
    /// `--kill-on-bad-exit`: end the step when a task fails.
    pub kill_on_bad_exit: bool,
    /// `--overcommit`: allow more tasks than CPUs.
    pub overcommit: bool,
}

/// Everything a user submitted, plus where it came from. Shared by all tasks of an array.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
// GUARDRAIL-ALLOW(DESIGN-BOOL-STATE-MATRIX): owner=API-DESIGN reason=orthogonal flags (hold, tied, throwaway, save_and_yield, movable)
pub struct JobSpec {
    /// Batch, run or allocation.
    pub kind: JobKind,
    /// `--job-name`.
    pub name: String,
    /// Who submitted it, as reported by the kernel. Set by the controller.
    pub cred: Cred,
    /// `--partition`, in order of preference. Empty means the default partition.
    pub partitions: Vec<String>,
    /// Resources.
    pub res: Resources,
    /// `--time`.
    pub limit: Option<Span>,
    /// The batch script, once stored.
    pub script: Option<BlobId>,
    /// The environment, once stored: NUL-terminated `NAME=value` strings.
    pub env: BlobId,
    /// Script arguments, or the command of an `srun`.
    pub argv: Vec<String>,
    /// The batch script file that was submitted, as an absolute path, for display. Empty for
    /// `--wrap` and for a script read from standard input.
    pub script_path: String,
    /// Working directory.
    pub cwd: String,
    /// Standard streams.
    pub stdio: Stdio,
    /// Task behaviour, for `srun`.
    pub tasks: TaskOptions,
    /// File mode creation mask of the submitting process.
    pub umask: u32,
    /// Soft limits to apply, as (resource number, value) pairs. `u64::MAX` is unlimited.
    #[serde(serialize_with = "unless_brief")]
    pub rlimits: Vec<(u32, u64)>,
    /// `--begin`.
    pub begin: Option<Time>,
    /// `--dependency`.
    pub dependency: Option<Dependency>,
    /// `--kill-on-invalid-dep`.
    pub kill_on_invalid_dep: Option<bool>,
    /// `--requeue` or `--no-requeue`.
    pub requeue: Option<bool>,
    /// `--hold`.
    pub hold: bool,
    /// `--nice`.
    pub nice: i32,
    /// `--signal`.
    pub warn: Option<WarnSignal>,
    /// `--array`.
    pub array: Option<ArraySpec>,
    /// `--comment`.
    pub comment: Option<String>,
    /// `--account`, recorded but not enforced.
    pub account: Option<String>,
    /// The command line as typed.
    #[serde(serialize_with = "unless_brief")]
    pub submit_line: String,
    /// Host the job was submitted from.
    pub submit_host: String,
    /// `--scope`: the full path of the scope it belongs to, see [`crate::scope`].
    pub scope: Option<String>,
    /// `--key`: the same key of the same user always names the same job.
    pub key: Option<String>,
    /// `--label`: names with values, for whoever compares jobs later.
    pub labels: Vec<(String, String)>,
    /// Keep this many bytes of the end of the output with the record.
    pub tail: u32,
    /// The job ends when no connection watches it any more. For batch jobs; others end with
    /// their client anyway.
    pub tied: bool,
    /// `--throwaway`: what it writes to its working directory is gone when it ends.
    pub throwaway: bool,
    /// `--qos`; once the job is queued, the one it has.
    #[serde(
        deserialize_with = "crate::format::since_2",
        skip_serializing_if = "crate::format::before_2"
    )]
    pub qos: Option<String>,
    /// The association it is charged to, zero for none. Set by the controller.
    #[serde(
        deserialize_with = "crate::format::since_2",
        skip_serializing_if = "crate::format::before_2"
    )]
    pub assoc: u32,
    /// Hold a yielded batch job until its current attempt has confirmed a checkpoint.
    #[serde(
        deserialize_with = "crate::format::since_3",
        skip_serializing_if = "crate::format::before_3"
    )]
    pub save_and_yield: bool,
    /// Ask for a checkpoint when the job stops advancing for this much active time.
    #[serde(
        deserialize_with = "crate::format::since_3",
        skip_serializing_if = "crate::format::before_3"
    )]
    pub stall_after: Option<Span>,
    /// `--deadline`: the latest end allowed when deciding whether to start.
    #[serde(
        deserialize_with = "crate::format::since_3",
        skip_serializing_if = "crate::format::before_3"
    )]
    pub deadline: Option<Time>,
    /// Membership of a heterogeneous allocation at its initial admission.
    #[serde(
        deserialize_with = "crate::format::since_4",
        skip_serializing_if = "crate::format::before_4"
    )]
    pub group: Option<Group>,
    /// Slot reservations for a supervised service or elastic computation.
    #[serde(
        deserialize_with = "crate::format::since_4",
        skip_serializing_if = "crate::format::before_4"
    )]
    pub service: Option<crate::service::Plan>,
    /// Credit ceiling and spot choice, with terms assigned only by the controller.
    #[serde(
        deserialize_with = "crate::format::since_4",
        skip_serializing_if = "crate::format::before_4"
    )]
    pub pricing: Option<Box<crate::credits::Order>>,
    /// The job can checkpoint to storage visible on another node.
    #[serde(
        deserialize_with = "crate::format::since_4",
        skip_serializing_if = "crate::format::before_4"
    )]
    pub movable: bool,
    /// A single-site dispatch. Authenticator removed before entering durable state.
    #[serde(
        deserialize_with = "crate::format::since_4",
        skip_serializing_if = "crate::format::before_4"
    )]
    pub dispatch: Option<Box<crate::federation::Dispatch>>,
    /// Controller-assigned tenant policy name, never a credential.
    #[serde(
        deserialize_with = "crate::format::since_4",
        skip_serializing_if = "crate::format::before_4"
    )]
    pub tenant: Option<String>,
    /// Requested notifications. The controller resolves local recipients before admission.
    #[serde(
        deserialize_with = "crate::format::since_5",
        skip_serializing_if = "crate::format::before_5"
    )]
    pub mail: Option<crate::mail::Plan>,
    /// Unprivileged OCI bundle, never opened by the scheduler.
    #[serde(
        deserialize_with = "crate::format::since_5",
        skip_serializing_if = "crate::format::before_5"
    )]
    pub oci: Option<crate::oci::Bundle>,
    /// Submission-only race assertion. Consumed before recording the job.
    #[serde(
        deserialize_with = "crate::format::since_5",
        skip_serializing_if = "crate::format::before_5"
    )]
    pub race_join: Option<Box<crate::scope::Join>>,
    /// `--wckey`: workload characterization key (added in Format 7).
    #[serde(
        default,
        deserialize_with = "crate::format::since_7",
        skip_serializing_if = "crate::format::before_7"
    )]
    pub wckey: Option<String>,
    /// `--bb` / `--bbf`: burst-buffer directive specification (added in Format 7).
    #[serde(
        default,
        deserialize_with = "crate::format::since_7",
        skip_serializing_if = "crate::format::before_7"
    )]
    pub burst_buffer: Option<String>,
}

impl JobSpec {
    /// Preserve input and hardware evidence for a branch even when
    /// interval collection is disabled for the rest of the cluster.
    #[must_use]
    pub fn audit_inputs(&self) -> bool {
        self.scope.is_some() || self.tied || self.labels.iter().any(|(k, _)| k == BUNDLE_LABEL)
    }

    /// Content sharing is a separate namespace from explicit idempotency keys.
    #[must_use]
    pub fn content_key(&self) -> Option<&str> {
        if self.key.is_some() || !self.tied {
            return None;
        }
        self.labels
            .iter()
            .find(|(k, _)| k == CONTENT_LABEL)
            .map(|(_, v)| v.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn array_tasks_are_unique_sorted_and_bounded() {
        let range = |first, last, step| TaskRange { first, last, step };
        let spec = ArraySpec {
            ranges: vec![range(4, 8, 2), range(1, 5, 1)],
            max_running: None,
        };
        assert_eq!(spec.tasks(100), Some(vec![1, 2, 3, 4, 5, 6, 8]));
        assert_eq!(spec.tasks(4), None);
        let huge = ArraySpec {
            ranges: vec![range(0, u32::MAX, 1)],
            max_running: None,
        };
        assert_eq!(huge.tasks(1000), None);
    }

    #[test]
    fn constraints_decode_up_to_a_limit() {
        let nest = |levels: u32| {
            let mut c = Constraint::Has("a".into());
            for i in 0..levels {
                c = match i % 3 {
                    0 => Constraint::Not(Box::new(c)),
                    1 => Constraint::All(vec![c]),
                    _ => Constraint::Any(vec![c]),
                };
            }
            c
        };
        let round = |c: &Constraint| {
            let bytes = postcard::to_stdvec(c).unwrap();
            postcard::from_bytes::<Constraint>(&bytes).ok()
        };
        let deepest = nest(MAX_NESTING);
        assert_eq!(round(&deepest), Some(deepest.clone()));
        assert_eq!(round(&nest(MAX_NESTING + 1)), None);
        // A failure leaves nothing behind that would count against the next one.
        assert_eq!(round(&deepest), Some(deepest));
    }

    #[test]
    fn constraints_evaluate_and_print() {
        let has = |s: &str| Constraint::Has(s.into());
        let c = Constraint::All(vec![
            has("ssd"),
            Constraint::Any(vec![has("a100"), has("h100")]),
        ]);
        assert_eq!(c.to_string(), "ssd&(a100|h100)");
        assert!(c.matches(&["h100".into(), "ssd".into()]));
        assert!(!c.matches(&["h100".into()]));
        assert!(!Constraint::Not(Box::new(has("ssd"))).matches(&["ssd".into()]));
    }

    #[test]
    fn a_brief_job_loses_only_what_no_listing_shows() {
        let spec = JobSpec {
            name: "train".into(),
            cred: Cred {
                uid: 1000,
                gid: 100,
                groups: vec![10, 20],
            },
            rlimits: vec![(7, u64::MAX)],
            submit_line: "sbatch train.sh".into(),
            submit_host: "n1".into(),
            ..JobSpec::default()
        };
        let round = |bytes: Vec<u8>| postcard::from_bytes::<JobSpec>(&bytes).unwrap();
        assert_eq!(round(brief(|| postcard::to_stdvec(&spec).unwrap())), {
            let mut left = spec.clone();
            (left.cred.groups, left.rlimits, left.submit_line) = Default::default();
            left
        });
        // Outside, nothing is left out.
        assert_eq!(round(postcard::to_stdvec(&spec).unwrap()), spec);
    }
}
