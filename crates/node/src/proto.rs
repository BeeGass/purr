//! What the daemon and its shepherds say to each other and leave for each other in the spool.
//!
//! A new daemon must work with shepherds that an older binary started, and read what they
//! wrote. Therefore:
//!
//! - enums only gain variants at the end;
//! - messages to a shepherd travel as opaque bytes in an [`Envelope`] that never changes, so
//!   one that cannot be decoded is skipped, together with the descriptors that came with it;
//! - a report starts with a header that never changes, so how a run ended is never lost;
//! - what a daemon needs to take over a run is in plain text;
//! - and whatever the two understand of each other, the daemon can end a run through its
//!   cgroup and by sending its shepherd SIGTERM.

use std::path::{Path, PathBuf};

use purr_core::cluster::NodeParams;
use purr_core::ids::{JobId, Run};
use purr_core::job::{Energy, Exit, NodeEnd, StepId};
use purr_core::msg::{CtlMsg, GpuUse, Launch, Report};
use purr_core::spec::Cred;
use purr_core::step::Knock;
use serde::{Deserialize, Serialize};

use crate::cgroup::Tree;
use crate::gpu::Slice;
use crate::hardware::Topology;

/// Everything a shepherd is told when it starts, stored as `launch` in its run directory.
/// Only the binary that wrote it reads it.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct Order {
    pub(crate) launch: Launch,
    /// The daemon's run directory, where commands inside the job find it.
    pub(crate) run_dir: PathBuf,
    pub(crate) params: NodeParams,
    /// Where job cgroups go, if anywhere.
    pub(crate) cgroups: Option<Tree>,
    pub(crate) topology: Topology,
    /// The GPU device files of the machine, those of slices where it has divided cards.
    pub(crate) gpus: Vec<PathBuf>,
    /// The slices among them.
    pub(crate) slices: Vec<Slice>,
}

/// From the daemon to a shepherd. Its layout never changes.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct Envelope {
    /// Descriptors that came with it.
    pub(crate) fds: u8,
    /// A [`ToShepherd`].
    pub(crate) body: Vec<u8>,
}

/// What a run uses on one of its GPUs, as the meter saw it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct CardUse {
    /// Position of the GPU in the node's configuration.
    pub(crate) device: u16,
    /// Memory of the GPU in MB; zero if nothing was measured.
    pub(crate) mem_mb: u64,
    /// Memory in MB that processes of the run hold on it.
    pub(crate) used_mb: u64,
    /// Percentage of the time in which their kernels ran; none if nobody can tell.
    pub(crate) busy: Option<u8>,
    /// Heat or a power limit slows the GPU down.
    pub(crate) slowed: bool,
    /// Core clock of the GPU in MHz; zero if unknown.
    pub(crate) clock: u32,
}

/// What an [`Envelope`] carries. Variants are only added at the end.
#[derive(Debug, PartialEq, Serialize, Deserialize)]
pub(crate) enum ToShepherd {
    /// An order of the controller about this run.
    Control(CtlMsg),
    /// A client's connection, sent as a descriptor, followed by the descriptors the client
    /// passed.
    Client {
        knock: Box<Knock>,
        /// Who the client is. The connection's own peer may be a tunnel.
        cred: Cred,
        /// The client is on another host.
        vouched: bool,
        /// Bytes already read after the knock.
        received: Vec<u8>,
    },
    /// One measurement of the run's GPUs. Answered with [`FromShepherd::Gpus`].
    GpuUse(Vec<CardUse>),
    /// Stop while the owners of a GPU compute, or go on. Separate from `Freeze`, which an
    /// administrator asks for.
    Pause(bool),
    /// The node needs back what the job borrowed: it has to leave.
    Leave,
    /// Extra counters for a shepherd which advertised support. The original
    /// GpuUse bytes and the guest-enforcement path remain unchanged.
    Measurements {
        steps: Vec<(StepId, Vec<CardUse>)>,
        energy: Vec<(Option<StepId>, Energy)>,
    },
    /// Conservation-bounded proportional energy for shared/shard GPU intervals.
    SharedEnergy(Vec<(Option<StepId>, Energy)>),
}

impl ToShepherd {
    /// Adoption and a readiness probe can be answered during the prolog.
    pub(crate) fn before_start(&self) -> bool {
        matches!(self, Self::Client { knock, .. } if matches!(**knock, Knock::Adopt { .. } | Knock::Ready(_)))
    }

    pub(crate) fn envelope(&self, fds: usize) -> Envelope {
        Envelope {
            fds: fds as u8,
            // Nothing in these types refuses to be encoded.
            body: purr_net::to_vec(self).unwrap_or_default(),
        }
    }
}

impl Envelope {
    /// What is inside, unless it is from a version that knows more.
    pub(crate) fn open(&self) -> Option<ToShepherd> {
        postcard::from_bytes(&self.body).ok()
    }
}

/// From a shepherd to the daemon. That its run is over is said by closing the connection,
/// with the report in the run directory. Variants are only added at the end.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum FromShepherd {
    /// Processes of the run survive SIGKILL.
    Unkillable,
    /// The totals of the run's GPUs.
    Gpus(GpuUse),
    /// A task exited unsuccessfully, possibly inside a still-running batch.
    TaskFailed,
    /// A measured slow operation while the job is still active.
    Delayed(purr_core::work::Symptom),
}

// --- the report -------------------------------------------------------------------------
//
// magic "purr" | format | job u32 | attempt u32 | end u8 | code u8 | signal u8 | Report
// Format 1 comes from shepherds through protocol 3. Format 2 carries protocol 4
// reports, including their extended accounting. The header never changes.

const MAGIC: [u8; 4] = *b"purr";
const FORMAT: u8 = 2;

fn end_code(end: NodeEnd) -> u8 {
    match end {
        NodeEnd::Ended => 0,
        NodeEnd::TimeLimit => 1,
        NodeEnd::OutOfMemory => 2,
        NodeEnd::BadJob => 3,
        NodeEnd::BadNode => 4,
        NodeEnd::Lost => 5,
        NodeEnd::ClientGone => 6,
        NodeEnd::ShardLimit => 7,
        NodeEnd::Yielded => 8,
        NodeEnd::CleanupFailed => 9,
    }
}

fn end_of(code: u8) -> NodeEnd {
    [
        NodeEnd::Ended,
        NodeEnd::TimeLimit,
        NodeEnd::OutOfMemory,
        NodeEnd::BadJob,
        NodeEnd::BadNode,
        NodeEnd::Lost,
        NodeEnd::ClientGone,
        NodeEnd::ShardLimit,
        NodeEnd::Yielded,
        NodeEnd::CleanupFailed,
    ]
    .into_iter()
    .find(|&e| end_code(e) == code)
    .unwrap_or_default()
}

/// The contents of a `report` file.
pub(crate) fn encode_report(report: &Report) -> Vec<u8> {
    let mut out = MAGIC.to_vec();
    out.push(FORMAT);
    out.extend_from_slice(&report.run.job.0.to_le_bytes());
    out.extend_from_slice(&report.run.attempt.to_le_bytes());
    out.extend([end_code(report.end), report.exit.code, report.exit.signal]);
    let encoded = purr_net::encode_raw(report, &mut out).is_ok();
    debug_assert!(encoded, "Report serialization is infallible");
    out
}

/// Reads a `report` file, at least as far as how the run ended. `None` if it is no report.
pub(crate) fn decode_report(bytes: &[u8]) -> Option<Report> {
    let rest = bytes.strip_prefix(&MAGIC)?;
    let (&format, rest) = rest.split_first()?;
    let (job, rest) = rest.split_first_chunk::<4>()?;
    let (attempt, rest) = rest.split_first_chunk::<4>()?;
    let ([end, code, signal], body) = rest.split_first_chunk::<3>().map(|(h, b)| (*h, b))?;
    let run = Run {
        job: JobId(u32::from_le_bytes(*job)),
        attempt: u32::from_le_bytes(*attempt),
    };
    let version = match format {
        1 => Some(3),
        FORMAT => Some(4),
        _ => None,
    };
    let decoded = version.and_then(|v| {
        purr_core::format::read_as(v, || postcard::take_from_bytes::<Report>(body).ok())
    });
    match decoded {
        Some((report, []))
            if report.run == run
                && end_code(report.end) == end
                && report.exit == (Exit { code, signal }) =>
        {
            Some(report)
        }
        _ => Some(Report {
            run,
            end: end_of(end),
            exit: Exit { code, signal },
            note: Some(
                "the report is from another version of purr; only how the run ended is known"
                    .to_owned(),
            ),
            ..Report::default()
        }),
    }
}

// --- the text files ---------------------------------------------------------------------

/// What a run holds of one GPU.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct HeldCard {
    /// Position of the GPU in the node's configuration.
    pub(crate) device: u16,
    /// Shares it holds, out of those the GPU is divided into.
    pub(crate) units: u32,
    pub(crate) of: u32,
    pub(crate) file: PathBuf,
}

/// What a daemon needs to know about a run it did not start: who may talk to it, and how its
/// GPUs are to be watched.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Facts {
    pub(crate) owner: u32,
    /// The managed device policy in force at launch. Old records have none.
    pub(crate) gpu_policy: Option<String>,
    /// The job uses what nobody else does, and leaves when it is needed.
    pub(crate) guest: bool,
    /// The controller should open a checkpoint window on local eviction.
    pub(crate) cooperative: bool,
    /// When it started, in milliseconds since 1970.
    pub(crate) came: i64,
    pub(crate) cards: Vec<HeldCard>,
    /// The names and addresses of its nodes, for who logs in to one of them.
    pub(crate) nodes: Vec<(String, String)>,
}

impl Facts {
    pub(crate) fn write(&self) -> String {
        let mut text = format!("owner {}\ncame {}\n", self.owner, self.came);
        if self.guest {
            text.push_str("guest\n");
        }
        if self.cooperative {
            text.push_str("cooperative\n");
        }
        if let Some(stamp) = &self.gpu_policy {
            text.push_str("gpu-policy ");
            text.push_str(stamp);
            text.push('\n');
        }
        for (name, address) in &self.nodes {
            let line = format!("peer {name} {address}\n");
            text.push_str(&line);
        }
        for card in &self.cards {
            let file = card.file.display();
            let line = format!("gpu {} {} {} {file}\n", card.device, card.units, card.of);
            text.push_str(&line);
        }
        text
    }

    /// Lines this version does not know are passed over.
    pub(crate) fn read(text: &str) -> Option<Self> {
        let mut facts = Self::default();
        let mut owner = None;
        for line in text.lines() {
            let (key, value) = line.split_once(' ').unwrap_or((line, ""));
            match key {
                "owner" => owner = value.parse().ok(),
                "gpu-policy" => facts.gpu_policy = Some(value.into()),
                "came" => facts.came = value.parse().unwrap_or(0),
                "guest" => facts.guest = true,
                "cooperative" => facts.cooperative = true,
                "peer" => {
                    if let Some((name, address)) = value.split_once(' ') {
                        facts.nodes.push((name.to_owned(), address.to_owned()));
                    }
                }
                "gpu" => {
                    let mut words = value.splitn(4, ' ');
                    let mut number = || words.next()?.parse::<u32>().ok();
                    let (device, units, of) = (number(), number(), number());
                    if let (Some(device), Some(units), Some(of), Some(file)) =
                        (device, units, of, words.next())
                    {
                        facts.cards.push(HeldCard {
                            device: device as u16,
                            units,
                            of,
                            file: file.into(),
                        });
                    }
                }
                _ => {}
            }
        }
        facts.owner = owner?;
        Some(facts)
    }
}

/// The process watching a run, as the `shepherd` file says.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Watching {
    pub(crate) pid: u32,
    /// The job's cgroup.
    pub(crate) group: Option<PathBuf>,
    /// It is ending the run, so no one else needs to.
    pub(crate) ending: bool,
    /// Understands the extended step query and GPU measurements.
    pub(crate) measured: bool,
}

impl Watching {
    pub(crate) fn write(&self) -> String {
        let group = self.group.as_deref().map(Path::display);
        format!(
            "pid {}\ngroup {}\n{}{}",
            self.pid,
            group.map(|g| g.to_string()).unwrap_or_default(),
            if self.ending { "ending\n" } else { "" },
            if self.measured {
                "measurements 1\n"
            } else {
                ""
            }
        )
    }

    pub(crate) fn read(text: &str) -> Self {
        let value = |key: &str| {
            text.lines()
                .find_map(|l| l.strip_prefix(key)?.strip_prefix(' '))
                .unwrap_or_default()
        };
        let group = value("group");
        Self {
            pid: value("pid").parse().unwrap_or(0),
            group: (!group.is_empty()).then(|| PathBuf::from(group)),
            ending: text.lines().any(|l| l == "ending"),
            measured: value("measurements") == "1",
        }
    }
}

#[cfg(test)]
mod tests;
