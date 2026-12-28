//! Site-owned hardware profiles. A submitted job names a profile, never
//! a program, physical path, device layout or power limit.

use serde::{Deserialize, Serialize};

use crate::time::Time;

/// An operator-defined memory fabric shared by several partitions and
/// profiles. A profile always attaches the same amount on each assigned node.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryPool {
    /// Stable through an online resize.
    pub name: String,
    /// Backing capacity in MiB.
    pub capacity_mib: u32,
    /// Partition and profile name together identify a binding.
    pub profiles: Vec<(String, String)>,
}

/// Physical binding at grant time, independent of job retention.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attachment {
    /// Exact site driver and profile.
    pub profile: std::sync::Arc<Profile>,
    /// Configured host name and address.
    pub host: (String, String),
}

/// The original node spool must confirm release after the final report.
/// This obligation outlives job eviction and changes to pool membership.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Backing {
    /// Attempt originally granted these bytes.
    pub run: crate::ids::Run,
    /// Stable shared pool name.
    pub key: String,
    /// Which host, partition and adapter must remain available for cleanup.
    pub binding: Attachment,
    /// Loss of the original spool cannot prove that hardware is free.
    pub epoch: [u8; 16],
    /// The job report arrived, or the controller gave the attempt up.
    pub returning: bool,
}

impl MemoryPool {
    /// Stored with a grant. The namespace cannot be requested as a licence.
    #[must_use]
    pub fn key(&self) -> String {
        format!("{}cxl.{}.attached_mib", crate::budget::PREFIX, self.name)
    }

    /// Whether a selected hardware profile uses this fabric.
    #[must_use]
    pub fn contains(&self, profile: &Profile) -> bool {
        self.profiles
            .iter()
            .any(|(p, n)| p == &profile.partition && n == &profile.name)
    }

    /// Operator view, with no control paths.
    #[must_use]
    pub fn describe(&self) -> String {
        let names = self
            .profiles
            .iter()
            .map(|(p, n)| format!("{p}/{n}"))
            .collect::<Vec<_>>();
        format!(
            "{} CapacityMiB={} Profiles={}",
            self.name,
            self.capacity_mib,
            names.join(",")
        )
    }
}

/// Pool claims retain their committed identity and width across a reload.
#[must_use]
pub fn pooled(key: &str) -> bool {
    key.starts_with("purr.budget.cxl.") && key.ends_with(".attached_mib")
}

/// The physical attachment is indivisible, even for a smaller job memory
/// request. A zero or unrepresentable claim is never a free allocation.
#[must_use]
pub fn attachment(per_node: u32, nodes: u32, available: u32) -> Option<u32> {
    let required = per_node.checked_mul(nodes)?;
    (required > 0 && required <= available).then_some(required)
}

/// Extract the extra memory available to a node from a committed allocation.
#[must_use]
pub fn per_node(alloc: &crate::job::Alloc) -> Option<u32> {
    let mut claims = alloc.licenses.iter().filter(|(k, _)| pooled(k));
    let (_, amount) = claims.next()?;
    let n = u32::try_from(alloc.nodes.len()).ok()?;
    (n > 0 && *amount > 0 && amount.is_multiple_of(n) && claims.next().is_none())
        .then(|| amount / n)
}

/// Enforce the same choice at the node, during reload and on recovery.
///
/// # Errors
/// Returns an error if the allocation's pooled memory claim differs from the
/// selected hardware profile.
// GUARDRAIL-ALLOW(DESIGN-STRINGLY-ERR): owner=API-DESIGN reason=preserves cross-crate Result<_, &'static str> contract
pub fn check_grant(
    params: &crate::cluster::NodeParams,
    partition: &str,
    requested: Option<&str>,
    alloc: &crate::job::Alloc,
) -> Result<(), &'static str> {
    let mut held = alloc.licenses.iter().filter(|(k, _)| pooled(k));
    let binding = select(&params.hardware, partition, requested)
        .ok()
        .flatten()
        .and_then(|p| {
            params
                .memory_pools
                .iter()
                .find(|pool| pool.contains(p))
                .map(|pool| (pool, p))
        });
    match (binding, held.next()) {
        (None, None) => Ok(()),
        (Some((pool, profile)), Some((key, _)))
            if !alloc.guest
                && *key == pool.key()
                && profile.attach_mib.is_some()
                && per_node(alloc) == profile.attach_mib =>
        {
            Ok(())
        }
        _ => Err("live memory pool claim differs from the hardware profile"),
    }
}

/// Pool capacity may be lowered under running holders. A grant cannot be
/// forgotten, moved to another pool or retroactively attached.
#[must_use]
pub fn compatible(cfg: &crate::cluster::ClusterConfig, state: &crate::state::State) -> bool {
    let params = &cfg.params.node;
    for (node, hold) in &state.backing {
        let Some(name) = state.node_names.get(node.idx()) else {
            return false;
        };
        let binding = &hold.binding;
        let profile = binding.profile.as_ref();
        if !params
            .memory_pools
            .iter()
            .any(|pool| pool.key() == hold.key && pool.contains(profile))
            || !params.hardware.contains(profile)
            || !cfg.nodes.iter().any(|n| {
                &n.name == name && n.hostname == binding.host.0 && n.addr == binding.host.1
            })
            || !cfg
                .partitions
                .iter()
                .any(|p| p.name == profile.partition && p.nodes.contains(name))
        {
            return false;
        }
    }
    state.jobs.iter().filter(|j| j.holds_resources()).all(|j| {
        let Some(a) = &j.alloc else { return false };
        if params.memory_pools.is_empty() && !a.licenses.iter().any(|(k, _)| pooled(k)) {
            return true;
        }
        let Some(part) = j.parts.first().and_then(|p| state.part_names.get(p.idx())) else {
            return false;
        };
        check_grant(params, part, j.spec.res.hardware_profile(), a).is_ok()
    })
}

/// Daily half-open UTC interval, in minutes since midnight.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Window {
    /// First peak minute.
    pub start: u16,
    /// First off-peak minute.
    pub end: u16,
}

impl Window {
    /// Midnight can fall inside a window. Equal endpoints are invalid.
    #[must_use]
    pub const fn contains(self, minute: u16) -> bool {
        if self.start >= 1440 || self.end >= 1440 || minute >= 1440 {
            false
        } else if self.start <= self.end {
            self.start <= minute && minute < self.end
        } else {
            self.start <= minute || minute < self.end
        }
    }

    /// UTC, including timestamps before the epoch.
    #[must_use]
    pub fn active(self, now: Time) -> bool {
        self.contains(now.secs().div_euclid(60).rem_euclid(1440) as u16)
    }
}

/// Per-node limits in whole watts. Zero leaves the original value untouched.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Caps {
    /// CPU package or site-defined aggregate RAPL cap.
    pub cpu: u32,
    /// GPU or site-defined aggregate accelerator cap.
    pub gpu: u32,
}

/// The operator may select native microwatt files or a named program.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Driver {
    /// Read and write Linux power limits in microwatts.
    Sysfs {
        /// CPU constraint.
        cpu: Option<String>,
        /// GPU limit.
        gpu: Option<String>,
    },
    /// A trusted absolute path implementing the hardware transaction protocol.
    Program(String),
}

/// One profile allowed in one exclusive partition.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Profile {
    /// User-facing name.
    pub name: String,
    /// Jobs of this partition may select the profile.
    pub partition: String,
    /// Apply also to jobs without an explicit request.
    pub default: bool,
    /// Trusted hardware interface.
    pub driver: Driver,
    /// Base caps.
    pub caps: Caps,
    /// Optional daily reductions. Unspecified fields inherit the base cap.
    pub peak: Option<(Window, Caps)>,
    /// Named slice layout and exact number of visible instances.
    pub layout: Option<(String, u16)>,
    /// Pooled memory to attach in MiB.
    pub attach_mib: Option<u32>,
    /// Upper bound on each site operation in seconds.
    pub timeout: u16,
}

/// A single short name, safe to include in a driver request.
#[must_use]
pub fn name(s: &str) -> bool {
    (1..=64).contains(&s.len())
        && s.as_bytes()[0].is_ascii_alphanumeric()
        && s.bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
}

/// Select a named profile only within the winning partition. A missing
/// explicit request is always an error, including after a policy reload.
///
/// # Errors
/// Returns an error if an explicitly requested profile is not available in
/// the given partition.
// GUARDRAIL-ALLOW(DESIGN-STRINGLY-ERR): owner=API-DESIGN reason=preserves cross-crate Result<_, &'static str> contract
pub fn select<'a>(
    profiles: &'a [Profile],
    partition: &str,
    asked: Option<&str>,
) -> Result<Option<&'a Profile>, &'static str> {
    let mut available = profiles.iter().filter(|p| p.partition == partition);
    let selected = available.find(|p| asked.map_or(p.default, |n| n == p.name));
    if asked.is_some() && selected.is_none() {
        return Err("hardware profile is not available in this partition");
    }
    Ok(selected)
}

/// Only the power-limit attributes are writable by the native adapter.
#[must_use]
pub fn constraint_name(label: &str, cpu: bool) -> bool {
    let number = if cpu {
        label
            .strip_prefix("constraint_")
            .and_then(|s| s.strip_suffix("_power_limit_uw"))
    } else {
        label
            .strip_prefix("power")
            .and_then(|s| s.strip_suffix("_cap"))
    };
    number.is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

impl Profile {
    /// Peak windows can only tighten an existing limit.
    #[must_use]
    pub fn valid(&self) -> bool {
        let peak = self.peak.map_or(Caps::default(), |(_, caps)| caps);
        let cpu = self.caps.cpu > 0 || peak.cpu > 0;
        let gpu = self.caps.gpu > 0 || peak.gpu > 0;
        if !name(&self.name)
            || self.partition.is_empty()
            || !(1..=120).contains(&self.timeout)
            || self.attach_mib == Some(0)
            || self
                .layout
                .as_ref()
                .is_some_and(|(label, n)| !name(label) || *n == 0)
            || (!cpu && !gpu && self.layout.is_none() && self.attach_mib.is_none())
            || self.peak.is_some_and(|(w, p)| {
                w.start >= 1440
                    || w.end >= 1440
                    || w.start == w.end
                    || p == Caps::default()
                    || self.caps.cpu > 0 && p.cpu > self.caps.cpu
                    || self.caps.gpu > 0 && p.gpu > self.caps.gpu
            })
        {
            return false;
        }
        match &self.driver {
            Driver::Program(path) => path.starts_with('/') && !path.contains('\0'),
            Driver::Sysfs { cpu: c, gpu: g } => {
                let sysfs = |path: &String, cpu| {
                    path.starts_with("/sys/")
                        && !path.split('/').any(|p| p == "..")
                        && path
                            .rsplit('/')
                            .next()
                            .is_some_and(|n| constraint_name(n, cpu))
                };
                self.layout.is_none()
                    && self.attach_mib.is_none()
                    && cpu == c.is_some()
                    && gpu == g.is_some()
                    && c.as_ref().is_none_or(|path| sysfs(path, true))
                    && g.as_ref().is_none_or(|path| sysfs(path, false))
                    && c != g
            }
        }
    }

    /// Limits for this instant, in microwatts. Even a configured base cap
    /// must not increase a tighter original device limit.
    #[must_use]
    pub fn limits(&self, now: Time, cpu: u64, gpu: u64) -> (u64, u64) {
        let peak = self
            .peak
            .filter(|(w, _)| w.active(now))
            .map_or(Caps::default(), |(_, c)| c);
        (
            cap(cpu, self.caps.cpu, peak.cpu),
            cap(gpu, self.caps.gpu, peak.gpu),
        )
    }
}

/// Per-device cap in microwatts. A nonzero peak overrides the base.
#[must_use]
pub fn cap(old: u64, base: u32, high: u32) -> u64 {
    let watts = if high > 0 { high } else { base };
    if watts == 0 {
        old
    } else {
        old.min(u64::from(watts) * 1_000_000)
    }
}
