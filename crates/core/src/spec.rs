//! What a user asked for.

use std::cell::Cell;
use std::fmt;

use serde::de::Error as _;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::ids::{BlobId, JobId};
use crate::time::{Span, Time};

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
    pub const fn is_interactive(self) -> bool {
        matches!(self, Self::Run | Self::Alloc)
    }
}

thread_local! {
    static BRIEF: Cell<bool> = const { Cell::new(false) };
}

/// Runs `encode` so that the parts of a job which no listing shows are written empty: resource
/// limits, supplementary groups and the submitted line, together about half of a job.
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
    /// Evaluates the expression against a node's features.
    pub fn matches(&self, features: &[String]) -> bool {
        match self {
            Self::Has(name) => features.iter().any(|f| f == name),
            Self::All(parts) => parts.iter().all(|p| p.matches(features)),
            Self::Any(parts) => parts.iter().any(|p| p.matches(features)),
            Self::Not(part) => !part.matches(features),
        }
    }
}

impl fmt::Display for Constraint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fn join(f: &mut fmt::Formatter<'_>, parts: &[Constraint], sep: char) -> fmt::Result {
            for (i, part) in parts.iter().enumerate() {
                if i > 0 {
                    write!(f, "{sep}")?;
                }
                if matches!(part, Constraint::All(_) | Constraint::Any(_)) {
                    write!(f, "({part})")?;
                } else {
                    write!(f, "{part}")?;
                }
            }
            Ok(())
        }
        match self {
            Self::Has(name) => f.write_str(name),
            Self::All(parts) => join(f, parts, '&'),
            Self::Any(parts) => join(f, parts, '|'),
            Self::Not(part) => write!(f, "!{part}"),
        }
    }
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
    pub constraint: Option<Constraint>,
    /// `--nodelist`: nodes that must be part of the allocation.
    pub nodelist: Vec<String>,
    /// `--exclude`: nodes that must not be.
    pub exclude: Vec<String>,
    /// `--reservation`: use the nodes of this reservation while it lasts, and no others.
    pub reservation: Option<String>,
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
}

/// A whole `--dependency` option.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Dependency {
    /// True for a comma list (all must hold), false for a `?` list (one is enough).
    pub all: bool,
    /// The conditions.
    pub terms: Vec<DepTerm>,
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
    pub fn tasks(&self, limit: usize) -> Option<Vec<u32>> {
        let mut out = Vec::new();
        for r in &self.ranges {
            let step = r.step.max(1);
            if r.last < r.first {
                continue;
            }
            if out.len() + ((r.last - r.first) / step) as usize >= limit {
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
        skip_serializing_if = "crate::format::omit_from_grant"
    )]
    pub qos: Option<String>,
    /// The association it is charged to, zero for none. Set by the controller.
    #[serde(
        deserialize_with = "crate::format::since_2",
        skip_serializing_if = "crate::format::omit_from_grant"
    )]
    pub assoc: u32,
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
