//! Explicit consent and site policy for using existing, managed GPU pools.
//! No controller or scheduler operation provisions or repartitions a device.

use serde::{Deserialize, Serialize};

use crate::spec::{Per, Resources};

/// Check on admission and again at launch. A single owner's opt-in cannot
/// authorize another component, tenant, service or hardware transition.
#[must_use]
pub fn compatible(job: &crate::spec::JobSpec) -> bool {
    job.res.gpu_consent().is_none()
        || (job.group.is_none()
            && job.service.is_none()
            && job.tenant.is_none()
            && job.res.hardware_profile().is_none())
}

/// The job classes eligible for automatic packing.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Workload {
    /// Serving.
    Inference,
    /// Development.
    Dev,
    /// Evaluation.
    Eval,
    /// Backfill.
    Backfill,
}

impl Workload {
    /// The exact CLI and site vocabulary.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "inference" => Some(Self::Inference),
            "dev" => Some(Self::Dev),
            "eval" => Some(Self::Eval),
            "backfill" => Some(Self::Backfill),
            _ => None, // exhaustive-ok: matching &str input vocabulary
        }
    }

    /// Stable display text.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Inference => "inference",
            Self::Dev => "dev",
            Self::Eval => "eval",
            Self::Backfill => "backfill",
        }
    }
}

/// The controller binds consent to the authenticated job owner.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Consent {
    /// Explicit application class.
    pub class: Workload,
    /// Filled by the controller. Never rely on the caller's value.
    pub uid: u32,
}

/// One service identity and one standing, site-managed MPS broker.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Mps {
    /// Only this unprivileged service user may share a card.
    pub uid: u32,
    /// Units out of 100 on one physical GPU.
    pub percent: u8,
    /// Hard per-allocation limit attested by the broker.
    pub memory_mb: u64,
    /// Maximum measured busy percentage immediately before admission.
    pub max_busy: u8,
    /// Root's local Unix stream listener.
    pub broker: String,
    /// Directory whose per-device children contain the service pipes.
    pub pipes: String,
}

impl Mps {
    /// A checked service definition. No implicit public MPS pipe.
    #[must_use]
    pub fn valid(&self) -> bool {
        let path = |p: &str| {
            p.starts_with('/')
                && p.len() > 1
                && !p.chars().any(char::is_control)
                && !p.split('/').any(|s| matches!(s, "." | ".."))
        };
        (1..u32::MAX).contains(&self.uid)
            && (1..100).contains(&self.percent)
            && self.memory_mb > 0
            && self.max_busy < 100
            && path(&self.broker)
            && self.broker.len() < 108
            && path(&self.pipes)
            && self.pipes.len() < 80
    }

    /// The sample is measured at the broker, after earlier reservations.
    /// Unknown or stale data, pressure and insufficient room all refuse.
    #[must_use]
    pub fn admits(&self, age_ms: u64, busy: u64, free_mb: u64, reserved: u64) -> bool {
        age_ms <= 1000
            && busy <= u64::from(self.max_busy)
            && free_mb >= self.memory_mb
            && reserved <= 100
            && u64::from(self.percent) <= 100 - reserved
    }
}

/// What the site has already provisioned.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Backend {
    /// One individually fenced compute instance per job.
    Mig,
    /// A bounded share on a card managed by the site.
    Mps(Mps),
}

impl Backend {
    /// Stable display text.
    #[must_use]
    pub const fn name(&self) -> &'static str {
        match self {
            Self::Mig => "mig",
            Self::Mps(_) => "mps",
        }
    }
}

/// One opt-in partition, dedicated to a workload class.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pool {
    /// The exact nodes dedicated to this partition, for launch-side checks.
    pub nodes: std::collections::BTreeSet<String>,
    /// Required consent.
    pub class: Workload,
    /// One provisioned mechanism per partition.
    pub backend: Backend,
}

impl Pool {
    /// Rechecked at admission, shape construction and launch.
    #[must_use]
    pub fn accepts(&self, requested: Consent) -> bool {
        requested.class == self.class
            && match &self.backend {
                Backend::Mig => true,
                Backend::Mps(m) => m.valid() && m.uid == requested.uid,
            }
    }
}

/// Legacy clusters do not opt in. Once enabled, ordinary partitions are
/// strict for distributed training and only explicitly marked pools pack.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Rule {
    /// No site opt-in.
    #[default]
    Legacy,
    /// Distributed GPU jobs take complete nodes and whole cards.
    Whole,
    /// Explicitly managed partition.
    Packed(Box<Pool>),
}

impl Rule {
    /// Filter which partitions a request may consider.
    #[must_use]
    pub fn permits(&self, consent: Option<Consent>) -> bool {
        match (self, consent) {
            (Self::Packed(pool), Some(request)) => pool.accepts(request),
            (Self::Whole | Self::Legacy, None) => true,
            (Self::Packed(_), None) | (Self::Whole | Self::Legacy, Some(_)) => false,
        }
    }

    /// Only a single GPU of one node can enter an automatic packing pool.
    ///
    /// # Errors
    /// Returns an error if the request lacks matching consent and policy, asks
    /// to share GPUs outside an opted-in pool, or requests more than one GPU
    /// or node from a packed pool.
    // GUARDRAIL-ALLOW(DESIGN-STRINGLY-ERR): owner=API-DESIGN reason=preserves cross-crate Result<_, String> contract
    pub fn check(&self, r: &Resources) -> Result<(), String> {
        if !self.permits(r.gpu_consent()) {
            return Err(
                "GPU sharing needs matching partition policy, owner and explicit workload consent"
                    .into(),
            );
        }
        match self {
            Self::Legacy => Ok(()),
            Self::Whole => {
                if r.gres
                    .iter()
                    .any(|g| matches!(g.kind.as_str(), "mps" | "shard") && g.count > 0)
                {
                    Err("a managed cluster only shares GPUs through opted-in pools".into())
                } else {
                    Ok(())
                }
            }
            Self::Packed(_) => {
                if r.exclusive
                    || r.min_nodes > 1
                    || r.max_nodes.is_some_and(|m| m != 1)
                    || r.nodelist.len() > 1
                    || !matches!(r.gres.as_slice(),[g] if g.kind=="gpu" && g.count==1 && (g.per!=Per::Task || r.ntasks.unwrap_or(1)==1 && r.ntasks_per_node.unwrap_or(1)==1))
                {
                    return Err("GPU sharing requires one GPU on a single nonexclusive node".into());
                }
                Ok(())
            }
        }
    }
}
