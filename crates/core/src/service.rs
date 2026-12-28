//! A deployment consists of separately charged, single-node job attempts.
//! A warm worker joins the ordered membership after its startup checks. A
//! worker may serve only with a current (generation, job, attempt) grant.

use serde::{Deserialize, Serialize};

use crate::ids::{JobId, Run};
use crate::spec::{ArraySpec, JobKind, JobSpec, TaskRange};

pub mod balance;

/// Maximum simultaneous reservations, including warm and parked replicas.
pub const MAX: u32 = 256;

/// Parameters shared by the slots of one deployment.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Plan {
    /// How many workers should initially be active.
    pub replicas: u32,
    /// Extra running workers to keep ready.
    pub spares: u32,
    /// Total number of pre-admitted slots, including any parked ones.
    pub capacity: u32,
    /// Separate nodes and a restart barrier on every membership change.
    pub elastic: bool,
}

impl Plan {
    /// All slots are admitted at submission. Growth cannot evade the site's
    /// scope, credit, file quotas, accounting limits or submission plugin.
    #[must_use]
    pub fn slots(self) -> ArraySpec {
        ArraySpec {
            ranges: vec![TaskRange {
                first: 0,
                last: self.capacity.saturating_sub(1),
                step: 1,
            }],
            max_running: None,
        }
    }

    /// Require the canonical slot range even for native API clients.
    #[must_use]
    pub fn accepts(self, spec: &JobSpec) -> bool {
        self.replicas > 0
            && self.capacity <= MAX
            && self
                .replicas
                .checked_add(self.spares)
                .is_some_and(|n| n <= self.capacity)
            && spec.array.as_ref() == Some(&self.slots())
            && spec.kind == JobKind::Batch
            && spec.requeue == Some(true)
            && spec.group.is_none()
            && spec.dispatch.is_none()
            && spec.key.is_none()
            && !spec.tied
            && !spec.save_and_yield
            && spec.res.min_nodes <= 1
            && spec.res.max_nodes == Some(1)
            && (!self.elastic || spec.res.exclusive)
    }
}

/// Last state the leader reported as durable. Sequence numbers are deployment-wide.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Saved {
    /// Monotone application sequence.
    pub sequence: u64,
    /// Application-defined immutable location.
    pub id: String,
}

/// Authoritative state, persisted alongside the ordinary allocation log.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Membership {
    /// The first job ID is the stable deployment ID.
    pub base: JobId,
    /// Original slot and spare bounds.
    pub plan: Plan,
    /// Number of active workers requested now.
    pub desired: u32,
    /// Changes on every change of active attempts or size.
    pub generation: u64,
    /// Jobs eligible for placement. Other slots stay parked.
    pub enabled: Vec<JobId>,
    /// Warm attempts, active ranks first, then spares in readiness order.
    pub ready: Vec<Run>,
    /// Active workers that quiesced the previous generation.
    pub joined: Vec<Run>,
    /// Steps already reported when each elastic rank joined this generation.
    pub baselines: Vec<(Run, u64)>,
    /// Last confirmed checkpoint, preserved across promotions.
    pub saved: Option<Saved>,
    /// Last generation whose leader confirmed the saved checkpoint.
    pub confirmed: Option<u64>,
    /// Explicitly installed assignment for this generation.
    pub balance: Option<balance::Balance>,
}

impl Membership {
    pub(crate) fn new(base: JobId, plan: Plan) -> Self {
        let count = plan.replicas + plan.spares;
        Self {
            base,
            plan,
            desired: plan.replicas,
            generation: 1,
            enabled: (0..count).map(|n| JobId(base.0 + n)).collect(),
            ready: Vec::new(),
            joined: Vec::new(),
            baselines: Vec::new(),
            saved: None,
            confirmed: None,
            balance: None,
        }
    }

    /// Includes retired and parked slots.
    pub fn slots(&self) -> impl Iterator<Item = JobId> + use<> {
        let base = self.base.0;
        (0..self.plan.capacity).map(move |n| JobId(base + n))
    }

    /// Currently assigned ranks. An elastic set can be incomplete during repair.
    #[must_use]
    pub fn active(&self) -> &[Run] {
        &self.ready[..self.ready.len().min(self.desired as usize)]
    }

    /// Exact authorization at the controller's current log position.
    #[must_use]
    pub fn permits(&self, run: Run, generation: u64) -> bool {
        self.generation == generation
            && self.active().contains(&run)
            && self.joined.contains(&run)
            && (!self.plan.elastic || self.formed())
    }

    /// All active rank assignments have been acknowledged.
    #[must_use]
    pub fn formed(&self) -> bool {
        self.desired != 0
            && self.joined.len() == self.desired as usize
            && self.active().len() == self.desired as usize
            && self.active().iter().all(|run| self.joined.contains(run))
    }

    fn advance(&mut self) {
        self.baselines.clear();
        self.balance = None;
        let Some(generation) = self.generation.checked_add(1) else {
            // Never wrap an authorization token even with a damaged snapshot.
            self.desired = 0;
            self.enabled.clear();
            self.ready.clear();
            self.joined.clear();
            return;
        };
        self.generation = generation;
        if self.plan.elastic {
            self.joined.clear();
        } else {
            let active = self.active().len();
            self.joined.retain(|run| self.ready[..active].contains(run));
        }
    }

    pub(crate) fn warm(&mut self, run: Run) {
        if !self.ready.contains(&run) {
            self.ready.push(run);
            if self.ready.len() <= self.desired as usize {
                self.advance();
            }
        }
    }

    pub(crate) fn withdraw(&mut self, run: Run) {
        if let Some(rank) = self.ready.iter().position(|r| *r == run) {
            // Fill just the hole when a spare exists, preserving peer ranks.
            let n = self.desired as usize;
            if rank < n && self.ready.len() > n {
                self.ready.swap(rank, n);
                self.ready.remove(n);
            } else {
                self.ready.remove(rank);
            }
            if rank < n {
                self.advance();
            }
        }
    }

    pub(crate) fn resize(&mut self, size: u32, available: &[JobId]) -> bool {
        let Some(n) = size
            .checked_add(self.plan.spares)
            .filter(|n| *n <= available.len() as u32)
        else {
            return false;
        };
        if self.desired == 0 || size == 0 {
            return false;
        }
        let mut keep: Vec<_> = self.ready.iter().map(|run| run.job).collect();
        for &id in self.enabled.iter().chain(available) {
            if available.contains(&id) && !keep.contains(&id) {
                keep.push(id);
            }
        }
        keep.truncate(n as usize);
        self.ready.truncate(n as usize);
        self.enabled = keep;
        if self.desired != size {
            self.desired = size;
            self.advance();
        }
        true
    }

    pub(crate) fn stop(&mut self) {
        self.desired = 0;
        self.enabled.clear();
        self.ready.clear();
        self.advance();
    }

    pub(crate) fn install(&mut self, assignment: balance::Balance) {
        self.advance();
        if self.desired > 0 {
            for (slot, share) in self.ready.iter_mut().zip(&assignment.shares) {
                *slot = share.worker;
            }
            self.balance = Some(assignment);
        }
    }
}

/// Management and worker protocol.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum Command {
    /// Read without changing the roster.
    Status,
    /// Completed warmup checks.
    Ready(Run),
    /// Finished terminating the old rank, if any.
    Join(Run, u64),
    /// Require a valid active assignment.
    Check(Run, u64),
    /// Rank zero confirms a durable checkpoint.
    Save(Run, u64, Saved),
    /// Compare current generation and change active rank count.
    Scale(u64, u32),
    /// Withdraw every worker and cancel even the parked slots.
    Stop,
    /// Propose a new ranked split, or install it at a confirmed barrier.
    Balance(u64, u32, bool),
}

/// Current membership and names of the nodes of the ready workers.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct View {
    /// Current durable projection.
    pub members: Membership,
    /// In readiness order.
    pub nodes: Vec<String>,
    /// Cumulative progress already reported by the corresponding attempt.
    pub offsets: Vec<u64>,
    /// A non-mutating recommendation.
    pub proposed: Option<balance::Balance>,
}
