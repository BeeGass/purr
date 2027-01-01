//! Messages between a client that runs tasks and the nodes that run them.
//!
//! The first message of a client is a [`Knock`], over a unix socket to the node daemon if that
//! is on its own host, and otherwise through the tunnel between hosts. The daemon passes the
//! whole connection on to the shepherd of the job and is then out of the way.
//!
//! With a knock on its own host a client passes its standard input, output and error as
//! descriptors, in that order. A step with a single task is given them directly. Otherwise,
//! and always across hosts, output comes back as [`FromStep::Output`].

mod extras;
mod file;
mod usage;

use std::net::SocketAddr;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::ids::{JobId, Run};
use crate::job::{Exit, NodeEnd, StepId};
use crate::mpi;
use crate::msg::RunInfo;
use crate::spec::{GresReq, MemReq, Stdio, TaskOptions};
use crate::time::Span;

pub use extras::{Extras, NodeChoice, Program, X11StepSpec, X11Target};
pub use file::FileSpec;
pub use usage::{NodeUsage, StepUsage, TaskUsage};

#[cfg(test)]
mod tests;

/// The first message of a client on the node daemon's socket.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Knock {
    /// The client of an interactive job is ready: start its tasks on this node. The daemon
    /// waits for the launch order if the client is faster.
    Attach(Run),
    /// Run a step in an existing allocation. Answered with `Granted`, possibly after
    /// `Waiting`; the tasks of the first node are started at once.
    Step(Box<StepRequest>),
    /// Start the part of a granted step that belongs to this node.
    Join(Box<StepPart>),
    /// What the runs of this node use now. The daemon itself answers, with
    /// [`FromStep::Usage`], and only when somebody asks, so that nobody else pays for it.
    Usage,
    /// What the steps of a job use on this node, as measured now. Answered with
    /// [`FromStep::StepUsage`], and nothing follows.
    StepUsage {
        /// The job.
        job: JobId,
        /// Also the records of the steps that are over here, which the controller only hears
        /// of when the job ends.
        over: bool,
    },
    /// Read along with a running step and type into it. Answered with [`FromStep::Watching`],
    /// then with what the tasks of this node write and how they end.
    Watch {
        /// The job.
        job: JobId,
        /// The number of the step.
        step: u32,
    },
    /// [`Knock::Attach`] with what else was asked for.
    AttachWith(Run, Box<Extras>),
    /// [`Knock::Step`] with what else was asked for.
    StepWith(Box<StepRequest>, Box<Extras>),
    /// [`Knock::Join`] with what else was asked for.
    JoinWith(Box<StepPart>, Box<Extras>),
    /// A file for a node of a job.
    File(Box<FileSpec>),
    /// Which jobs of this user run on this node. Only root may ask, for somebody who logs in
    /// here. Answered with [`FromStep::Residents`].
    Residents(u32),
    /// Which job the process is in that holds the TCP connection from `from` to `to`, if it
    /// is one of a job here. Only root may ask. Answered with [`FromStep::Holder`].
    Holder {
        /// The end of the connection that the process holds.
        from: SocketAddr,
        /// The other end.
        to: SocketAddr,
    },
    /// Take a process into a job, as `pam_slurm_adopt` does a login. Only root on this node
    /// may. Answered with [`FromStep::Adopted`].
    Adopt {
        /// The job to take it into.
        job: JobId,
        /// The process.
        pid: u32,
    },
    /// Verified content addressed to an exact allocation attempt.
    Layer {
        /// Stale relays cannot write to a new attempt.
        run: Run,
        /// A private cache entry.
        file: Box<FileSpec>,
        /// SHA-256 of the exact transmitted bytes.
        digest: [u8; 32],
    },
    /// Common, script-free bytes of an allocation. Never a launch authorization.
    Material(Run, Vec<u8>),
    /// Like `StepUsage` with completed records, including protocol-4 counters.
    /// Clients can retry the read-only legacy query if an old shepherd hangs up.
    MeasuredSteps(JobId),
    /// The directly supervised tasks at a particular rank in this attempt.
    /// Only the owner may ask or start a shell at one of the returned slots.
    RankSlots(Run, u32),
    /// A single overlapping step fenced to a live task. Distinct variants
    /// ensure older shepherds cannot start this as an ordinary step.
    RankShell(Box<StepRequest>, Box<Extras>, RankSlot),
    /// Starts a rank shell on a node other than the job's first.
    JoinRankShell(Box<StepPart>, Box<Extras>, RankSlot),
    /// Ask if the named attempt has completed this node's start hooks.
    Ready(Run),
    /// An explicit HCA binding cannot silently run without it on an
    /// older shepherd. The rank policy is in the environment of the step.
    HcaStep(Box<StepRequest>, Box<Extras>),
    /// Joins the node to an HCA-bound step.
    HcaJoin(Box<StepPart>, Box<Extras>),
    /// Process listing for an exact attempt, answered by StepUsage.
    Processes(Run),
    /// Send a bounded line to the running job's diagnostic stream.
    Notify(Run, String),
    /// Peer data only. The receiving daemon supplies all authority and routing.
    CancelRelay(Run, crate::msg::CancelOpening),
    /// Inspect the runtime of an exact live slot as its owner (host tasks or
    /// rootless OCI container init payloads).
    DebugPin(RankSlot),
    /// Exact debugging is a different request. An old supervisor cannot
    /// silently replace it with an ordinary shell in a different runtime, and
    /// older shepherds fail closed on OCI targets.
    DebugRank(Box<StepRequest>, Box<Extras>, RankSlot, [u8; 32]),
    /// Start an exact debugger on the selected allocation node.
    JoinDebugRank(Box<StepPart>, Box<Extras>, RankSlot, [u8; 32]),
    /// An explicit OCI step must fail on an older node, never run on the host.
    OciStep(Box<StepRequest>, Box<Extras>, crate::oci::Bundle),
    /// Every joining node checks the same bundle independently.
    OciJoin(Box<StepPart>, Box<Extras>, crate::oci::Bundle),
    /// Interactive allocation attachment with multiplexed step-protocol X11 forwarding.
    X11Attach(Run, Box<Extras>, X11StepSpec),
    /// Step launch inside an allocation with multiplexed step-protocol X11 forwarding.
    X11Step(Box<StepRequest>, Box<Extras>, X11StepSpec),
    /// Multi-node step join with multiplexed step-protocol X11 forwarding.
    X11Join(Box<StepPart>, Box<Extras>, X11StepSpec),
    /// A file broadcast written on this node and relayed across a K-ary subtree.
    FileRelay(Box<FileRelaySpec>),
}

/// A file broadcast delivered to this node and relayed onward to a K-ary subtree.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileRelaySpec {
    /// File metadata and destination path on every target node.
    pub spec: FileSpec,
    /// Maximum concurrent child relays fanned out by each node (clamped to `>= 1`).
    pub treewidth: u16,
    /// Remaining downstream target nodes in this node's subtree, excluding this node.
    pub targets: Vec<String>,
}

/// Partitions `targets` into up to `treewidth.max(1)` disjoint `(child, subtree)` pairs.
///
/// The first `m = min(treewidth.max(1), targets.len())` entries become immediate children;
/// remaining entries are distributed round-robin across those `m` subtrees so subtree
/// sizes differ by at most one and hop depth stays bounded by `ceil(log_K(N))`.
#[must_use]
pub fn partition_relay_targets(targets: &[String], treewidth: u16) -> Vec<(String, Vec<String>)> {
    if targets.is_empty() {
        return Vec::new();
    }
    let width = usize::from(treewidth.max(1));
    let roots = width.min(targets.len());
    let mut groups: Vec<(String, Vec<String>)> = targets[..roots]
        .iter()
        .map(|name| (name.clone(), Vec::new()))
        .collect();
    for (idx, name) in targets[roots..].iter().enumerate() {
        groups[idx % roots].1.push(name.clone());
    }
    groups
}

/// Accept a nonempty message on one line, without terminal controls.
pub fn valid_notice(text: &str) -> bool {
    text.len() <= 4096 && !text.trim().is_empty() && !text.chars().any(char::is_control)
}

/// Admission shared by the initial observation, the allocating node and
/// the execution node. Neither the request nor its digest confers rights.
pub fn debug_policy(
    owner_uid: Option<u32>,
    system: bool,
    isolated: bool,
    hooks: bool,
) -> Result<(), &'static str> {
    if !system || matches!(owner_uid, None | Some(0 | u32::MAX)) {
        return Err("exact debugging requires a non-root owner and a system node daemon");
    }
    if isolated {
        return Err("scoped and tenant jobs do not accept exact debugging");
    }
    if hooks {
        return Err("exact debugging cannot reproduce separately configured task hooks");
    }
    Ok(())
}

/// A supervisor's description of a live task. The client echoes it unchanged
/// when starting an overlapping shell. This identifies the target, conveys
/// no authority and never supplies CPU, GPU or namespace configuration.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RankSlot {
    /// Job and attempt.
    pub run: Run,
    /// Index within this job's allocation.
    pub node: u32,
    /// Target step and its local supervisor serial.
    pub step: StepId,
    /// Serial of the step on the serving shepherd.
    pub serial: u32,
    /// Start of the target step on this node.
    pub started: crate::time::Time,
    /// Rank within the target step.
    pub rank: u32,
    /// The original task leader. Its pidfd stays on the node.
    pub pid: u32,
}

impl RankSlot {
    /// Fence at launch. Authorization and liveness are checked again on the
    /// owning node, independently of the lookup at the client.
    pub fn accepts(self, current: Self, owner: bool, live: bool) -> bool {
        owner && live && self == current
    }
}

/// A job that runs on a node, as [`FromStep::Residents`] tells it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Resident {
    /// The job.
    pub job: JobId,
    /// When it came to this node, in milliseconds since 1970.
    pub came: i64,
    /// The names and addresses of its nodes, this one among them.
    pub nodes: Vec<(String, String)>,
}

/// A request to run a step.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StepRequest {
    /// The job to run it in.
    pub job: JobId,
    /// The step.
    pub spec: StepSpec,
    /// Fail at once instead of waiting for resources of the job to become free.
    pub immediate: bool,
}

/// What a step runs and what it needs from its job.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepSpec {
    /// Name for accounting.
    pub name: String,
    /// Command and arguments.
    pub argv: Vec<String>,
    /// Working directory.
    pub cwd: String,
    /// Environment, NUL-terminated `NAME=value` strings.
    pub env: Vec<u8>,
    /// File mode creation mask.
    pub umask: u32,
    /// `--ntasks`.
    pub ntasks: Option<u32>,
    /// `--nodes`.
    pub nodes: Option<u32>,
    /// `--ntasks-per-node`.
    pub ntasks_per_node: Option<u32>,
    /// `--cpus-per-task`.
    pub cpus_per_task: Option<u32>,
    /// Memory; the step may use all of the job's if absent.
    pub mem: Option<MemReq>,
    /// Generic resources; the step sees all of the job's if absent.
    pub gres: Option<Vec<GresReq>>,
    /// `--overlap`: share resources with other steps instead of waiting for them.
    pub overlap: bool,
    /// Files for the standard streams. A stream without a file belongs to the client.
    pub stdio: Stdio,
    /// Labels, buffering, terminal.
    pub tasks: TaskOptions,
    /// `--time` of the step.
    pub limit: Option<Span>,
}

/// The tasks of a step on one node.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepNode {
    /// Position of the node in the job.
    pub rank: u32,
    /// Number of its first task. Tasks are numbered consecutively across nodes.
    pub first_task: u32,
    /// Number of tasks.
    pub tasks: u32,
    /// Hardware threads for them.
    pub cpus: u32,
}

/// A granted step, as told to the other nodes.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StepPart {
    /// The run it belongs to.
    pub run: Run,
    /// Its number.
    pub step: u32,
    /// What to run.
    pub spec: StepSpec,
    /// Where all of its tasks are.
    pub layout: Vec<StepNode>,
}

/// Serializes and deserializes `Vec<u8>` via `serialize_bytes` / `deserialize_byte_buf`
/// so postcard copies whole slices instead of visiting one byte at a time.
/// Wire bytes are bit-identical to default `Vec<u8>` (`varint(len) || raw bytes`).
mod byte_vec {
    use std::fmt;

    use serde::de::{SeqAccess, Visitor};
    use serde::{Deserializer, Serializer};

    pub(super) fn serialize<S: Serializer>(bytes: &[u8], s: S) -> Result<S::Ok, S::Error> {
        s.serialize_bytes(bytes)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<u8>, D::Error> {
        struct BytesVisitor;

        impl<'de> Visitor<'de> for BytesVisitor {
            type Value = Vec<u8>;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a byte buffer")
            }

            fn visit_bytes<E: serde::de::Error>(self, v: &[u8]) -> Result<Self::Value, E> {
                Ok(v.to_vec())
            }

            fn visit_byte_buf<E: serde::de::Error>(self, v: Vec<u8>) -> Result<Self::Value, E> {
                Ok(v)
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let mut out = Vec::with_capacity(seq.size_hint().unwrap_or(0).min(1 << 20));
                while let Some(byte) = seq.next_element()? {
                    out.push(byte);
                }
                Ok(out)
            }
        }

        d.deserialize_byte_buf(BytesVisitor)
    }
}

/// From a client to the shepherd, after the knock.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ToStep {
    /// Data for the tasks' standard input. Not used if the descriptor was passed directly.
    Stdin(#[serde(with = "byte_vec")] Vec<u8>),
    /// End of standard input.
    StdinEnd,
    /// Send a signal to every task.
    Signal(i32),
    /// The client's terminal has a new size (rows, columns).
    Resize(u16, u16),
    /// For the node's PMI server, see [`crate::mpi`].
    Mpi(mpi::Down),
    /// Data for the standard input of one task.
    StdinFor(u32, #[serde(with = "byte_vec")] Vec<u8>),
    /// End of the standard input of one task.
    StdinEndFor(u32),
    /// Start the tasks of a step that waits with them, see [`Extras::held`].
    Start,
    /// Upstream X11 server reply bytes routed back to `channel` on the shepherd.
    X11Data {
        /// Multiplexed X11 connection identifier allocated by the shepherd.
        channel: u32,
        /// Raw X11 reply/event stream bytes.
        #[serde(with = "byte_vec")]
        data: Vec<u8>,
    },
    /// Upstream X11 server closed or rejected `channel`.
    X11Close {
        /// Multiplexed X11 connection identifier.
        channel: u32,
    },
    /// LZ4-compressed file broadcast block for `sbcast --compress` / `srun --bcast --compress`.
    StdinLz4 {
        /// Exact uncompressed byte length expected after LZ4 block decompression.
        raw_len: u32,
        /// LZ4-compressed payload bytes.
        #[serde(with = "byte_vec")]
        data: Vec<u8>,
    },
}

/// From the shepherd to a client.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum FromStep {
    /// The job's resources are in use by other steps; the request is queued.
    Waiting,
    /// The step may run.
    Granted {
        /// The job.
        #[serde(with = "crate::format::grant")]
        info: Arc<RunInfo>,
        /// The step's number.
        step: u32,
        /// Where its tasks go. The client joins every node but the first.
        layout: Vec<StepNode>,
    },
    /// The tasks of this node are running.
    Started,
    /// Output of a task.
    Output {
        /// Standard error rather than output.
        err: bool,
        /// Which task.
        task: u32,
        /// The bytes. Whole lines unless `--unbuffered` was given.
        data: Vec<u8>,
    },
    /// A task ended.
    TaskExit {
        /// Which task.
        task: u32,
        /// How.
        exit: Exit,
    },
    /// All tasks of this node ended. Nothing follows.
    Ended {
        /// The worst exit status.
        exit: Exit,
        /// What ended them.
        end: NodeEnd,
        /// Explanation.
        note: Option<String>,
    },
    /// The step cannot run, and why. Nothing follows.
    Refused(String),
    /// To [`Knock::Usage`]. Nothing follows.
    Usage(Vec<RunUsage>),
    /// From the node's PMI server, see [`crate::mpi`].
    Mpi(mpi::Up),
    /// How many bytes of the input that came in messages the tasks of this node have taken,
    /// told for steps with PMI: what the client says about a fence must not wait behind input
    /// that nobody takes.
    Took(u64),
    /// To [`Knock::StepUsage`]. Nothing follows.
    StepUsage(#[serde(with = "crate::format::grant")] Box<NodeUsage>),
    /// To [`Knock::Watch`].
    Watching(Box<Watched>),
    /// So many bytes of output were left out: they were not taken in time.
    Skipped(u64),
    /// The answer to [`Knock::Residents`].
    Residents(Vec<Resident>),
    /// The answer to [`Knock::Holder`].
    Holder(Option<JobId>),
    /// The process of [`Knock::Adopt`] is in the job now.
    Adopted,
    /// To [`Knock::MeasuredSteps`], with completed step measurements.
    MeasuredSteps(Box<NodeUsage>),
    /// Owner-only response to [`Knock::RankSlots`].
    RankSlots(Vec<RankSlot>),
    /// To [`Knock::Ready`]. Includes the attempt to exclude stale answers.
    Ready(Run, bool),
    /// The supervisor accepted a notice for this live attempt.
    Notified(Run),
    /// Identity of the observed runtime. This is a freshness check only.
    DebugPin(RankSlot, [u8; 32]),
    /// A task opened a new authenticated X11 stream `channel` on the shepherd's proxy socket.
    X11Open {
        /// Multiplexed X11 connection identifier allocated by the shepherd.
        channel: u32,
    },
    /// Client-to-X-server bytes received on `channel` after proxy-cookie verification.
    X11Data {
        /// Multiplexed X11 connection identifier.
        channel: u32,
        /// Raw X11 stream bytes (first packet carries the verified proxy cookie).
        data: Vec<u8>,
    },
    /// Task closed its local X11 socket for `channel`.
    X11Close {
        /// Multiplexed X11 connection identifier.
        channel: u32,
    },
}

/// A step as whoever reads along finds it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Watched {
    /// Where its tasks are.
    pub layout: Vec<StepNode>,
    /// What is typed reaches the tasks.
    pub input: bool,
    /// For tasks that have the streams of their `srun` themselves: what they write to, with
    /// standard error marked, to be read by whoever can. `None` for all other steps.
    pub files: Option<Vec<(bool, String)>>,
}

/// What a run uses on one node, as its control group says it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunUsage {
    /// Which.
    pub run: Run,
    /// CPU time it has used so far, in microseconds. Two answers give how busy it is.
    pub cpu_us: u64,
    /// Anonymous and shared memory it holds now, in KB.
    pub mem_kb: u64,
}

#[cfg(test)]
mod file_relay_tests {
    use super::*;

    #[test]
    fn file_relay_round_trips_and_partitions_balanced_subtrees() {
        #[derive(Serialize)]
        struct Legacy<'a>(&'a [u8]);

        let names: Vec<String> = (0..64).map(|i| format!("n{i}")).collect();
        let groups = partition_relay_targets(&names, 8);
        assert_eq!(groups.len(), 8);
        for (idx, (root, children)) in groups.iter().enumerate() {
            assert_eq!(root, &format!("n{idx}"));
            assert_eq!(children.len(), 7);
            let nested = partition_relay_targets(children, 8);
            assert_eq!(nested.len(), 7);
            assert!(nested.iter().all(|(_, grand)| grand.is_empty()));
        }

        let wide = partition_relay_targets(&names, 16);
        assert_eq!(wide.len(), 16);
        assert!(wide.iter().all(|(_, children)| children.len() == 3));

        assert_eq!(partition_relay_targets(&[], 8), []);
        let clamped = partition_relay_targets(&names[..3], 0);
        assert_eq!(clamped.len(), 1);
        assert_eq!(clamped[0].1, vec!["n1".to_owned(), "n2".to_owned()]);

        let relay = Knock::FileRelay(Box::new(FileRelaySpec {
            spec: FileSpec {
                job: JobId(42),
                path: "/tmp/out".into(),
                mode: 0o644,
                size: 1024,
                times: None,
                force: true,
                make_dir: false,
                remove: false,
            },
            treewidth: 8,
            targets: vec!["n1".into(), "n2".into()],
        }));
        let bytes = postcard::to_stdvec(&relay).unwrap();
        assert_eq!(postcard::from_bytes::<Knock>(&bytes).unwrap(), relay);

        // Verify byte_vec wire format stays bit-identical to default Vec<u8>.
        let payload = vec![0x11_u8, 0x22, 0x33, 0x44, 0x55];
        let mut expected = vec![0_u8]; // ToStep::Stdin variant index
        expected.extend(postcard::to_stdvec(&Legacy(&payload)).unwrap());
        let encoded = postcard::to_stdvec(&ToStep::Stdin(payload.clone())).unwrap();
        assert_eq!(encoded, expected);
        assert_eq!(
            postcard::from_bytes::<ToStep>(&encoded).unwrap(),
            ToStep::Stdin(payload)
        );
    }
}
