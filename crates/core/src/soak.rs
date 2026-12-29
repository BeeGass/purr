//! Node qualification, independent of I/O. A cohort tests memory, reduces
//! two local ranks per node, verifies the broadcast, then heats each CPU.
//! Every participant must complete every stage of every configured round.

use serde::{Deserialize, Serialize};

use crate::ids::Run;
use crate::time::Span;

/// Opt-in site policy, passed to the daemon at registration.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Policy {
    /// An absolute path to a temperature reading in millidegrees Celsius.
    pub sensor: String,
    /// The interface whose carrier must be present.
    pub fabric: String,
    /// Number of nodes in a collective.
    pub peers: u16,
    /// Required consecutive full rounds.
    pub rounds: u16,
    /// MiB written and checked with alternating patterns on each node.
    pub memory_mib: u32,
    /// Minimum available RAM for a passing health check.
    pub free_mib: u64,
    /// A temperature at or above this value is a failure.
    pub max_celsius: u16,
    /// Minimum duration of each thermal load.
    pub heat: Span,
    /// Hard deadline for a single stage of a round.
    pub timeout: Span,
    /// Interval between the daemon's lightweight checks.
    pub interval: Span,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            sensor: String::new(),
            fabric: String::new(),
            peers: 1,
            rounds: 1,
            memory_mib: 16,
            free_mib: 1,
            max_celsius: 85,
            heat: Span::from_secs(5),
            timeout: Span::from_secs(30),
            interval: Span::from_secs(30),
        }
    }
}

impl Policy {
    /// Configuration and daemon both check bounds before starting any work.
    #[must_use]
    pub fn valid(&self) -> bool {
        self.sensor.starts_with('/')
            && !self.sensor.split('/').any(|part| part == "..")
            && (1..=15).contains(&self.fabric.len())
            && !matches!(self.fabric.as_str(), "." | "..")
            && self
                .fabric
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
            && (1..=64).contains(&self.peers)
            && (1..=64).contains(&self.rounds)
            && (1..=256).contains(&self.memory_mib)
            && self.free_mib > 0
            && (1..=125).contains(&self.max_celsius)
            && (1_000..=300_000).contains(&self.heat.0)
            && self.heat < self.timeout
            && self.timeout <= Span::from_secs(3600)
            && (1_000..=3_600_000).contains(&self.interval.0)
    }

    /// Checked independently by the controller and daemon.
    ///
    /// # Errors
    /// Returns a [`Fault`] if the policy is invalid, fabric carrier is absent, available memory is below the minimum, or the temperature reading is out of range or over limit.
    pub fn assess(&self, sample: Sample) -> Result<(), Fault> {
        if !self.valid() {
            return Err(Fault::Policy);
        }
        if !sample.carrier {
            return Err(Fault::Fabric);
        }
        if sample.free_mib < self.free_mib {
            return Err(Fault::MemoryLow(sample.free_mib));
        }
        self.temperature(sample.milli_c)
    }

    /// Reject missing, implausible and over-limit readings.
    ///
    /// # Errors
    /// Returns `Fault::Sensor` if `milli_c` is outside the plausible range or `Fault::Hot` if it meets or exceeds `max_celsius`.
    pub fn temperature(&self, milli_c: i32) -> Result<(), Fault> {
        if !(-40_000..=200_000).contains(&milli_c) {
            Err(Fault::Sensor)
        } else if milli_c >= i32::from(self.max_celsius) * 1000 {
            Err(Fault::Hot(milli_c))
        } else {
            Ok(())
        }
    }
}

/// The occasion for an ordinary, non-stress health check.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Trigger {
    /// On registration or reconfiguration.
    Registration,
    /// On the daemon's independent periodic timer.
    Periodic,
    /// Before creating the shepherd.
    Launch(Run),
    /// A failed task, script or attempt.
    Failure(Run),
}

/// The occasion exposed to viewers, without the job's identity.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Occasion {
    /// Node registration or changed settings.
    Registration,
    /// Periodic runtime check.
    Periodic,
    /// A launch request.
    Launch,
    /// A failed task or attempt.
    Failure,
}

impl Trigger {
    /// Strip job identifiers before publishing node-wide information.
    #[must_use]
    pub const fn occasion(self) -> Occasion {
        match self {
            Self::Registration => Occasion::Registration,
            Self::Periodic => Occasion::Periodic,
            Self::Launch(_) => Occasion::Launch,
            Self::Failure(_) => Occasion::Failure,
        }
    }
}

/// Latest lightweight observation on the current connection.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Health {
    /// Controller receipt time.
    pub at: crate::time::Time,
    /// What led to the check.
    pub occasion: Occasion,
    /// Measurement or classified failure.
    pub result: Result<Sample, Fault>,
}

/// Lightweight health readings.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sample {
    /// Current temperature in millidegrees Celsius.
    pub milli_c: i32,
    /// Available system RAM in MiB.
    pub free_mib: u64,
    /// Link carrier is present.
    pub carrier: bool,
}

/// A structured failure. No arbitrary sensor contents cross the control link.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Fault {
    /// Missing or invalid policy.
    Policy,
    /// Invalid or unreadable sensor.
    Sensor,
    /// Missing carrier or unreadable link state.
    Fabric,
    /// The temperature limit was reached, in millidegrees Celsius.
    Hot(i32),
    /// Too little available RAM, in MiB.
    MemoryLow(u64),
    /// Could not allocate the test buffer or the pattern did not match.
    Memory,
    /// The reduction was wrong.
    Collective,
    /// Unexpected or incomplete results.
    Evidence,
    /// The node was occupied, or its probe worker was unavailable.
    Busy,
    /// The probe exceeded its time allowance.
    Timeout,
}

/// Integer lanes of the synthetic all-reduce.
pub type Lanes = [u32; 16];

/// Every rank must have contributed checked evidence. See PurrProofs.Soak.
#[must_use]
pub fn unanimous(peers: u16, passed: &std::collections::BTreeSet<u16>) -> bool {
    peers > 0 && (0..peers).all(|rank| passed.contains(&rank))
}

/// A node reduces its two local ranks before sending a partial sum.
#[must_use]
pub fn contribution(node: u16) -> Lanes {
    let first = u32::from(node) * 2 + 1;
    std::array::from_fn(|i| first * (i as u32 + 1) + (first + 1) * (i as u32 + 1))
}

/// The independent closed form of the sum over ranks 1 through 2N.
#[must_use]
pub fn expected(peers: u16) -> Lanes {
    let n = u32::from(peers.min(64)) * 2;
    std::array::from_fn(|i| n * (n + 1) / 2 * (i as u32 + 1))
}

/// A stage of one qualification round.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Stage {
    /// Write and verify RAM.
    Memory,
    /// Contribute the partial vector for this node's rank.
    Reduce,
    /// Verify that every rank received the correct sum.
    Broadcast(Lanes),
    /// Apply bounded CPU load with repeated temperature checks.
    Thermal,
}

impl Stage {
    /// The part of the stage visible in the operator's progress display.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Memory => "memory",
            Self::Reduce => "all-reduce",
            Self::Broadcast(_) => "broadcast",
            Self::Thermal => "thermal",
        }
    }
}

/// A single command for one member of a cohort.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Probe {
    /// Durable event number uniquely identifying this dispatch.
    pub ticket: u64,
    /// This node's index in the cohort.
    pub rank: u16,
    /// Required test.
    pub stage: Stage,
}

/// Completion of one test. Both ends check its type and measured values.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Evidence {
    /// Verified MiB.
    Memory(u32),
    /// Partial sum from this node.
    Reduced(Lanes),
    /// This member has checked the broadcast.
    Verified,
    /// Peak temperature and elapsed load time.
    Thermal(i32, Span),
}

/// A probe always includes a fresh sample as well as the stage-specific result.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reply {
    /// Ticket from the order.
    pub ticket: u64,
    /// Measurements or a failure.
    pub result: Result<(Sample, Evidence), Fault>,
}
