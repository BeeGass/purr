//! What sinfo and `scontrol show node` say about a node.

use std::collections::BTreeMap;

use purr_core::cluster::{DeviceConfig, NodeAdmin, NodeConfig, PartitionConfig};
use purr_core::reserve::Reservation;
use purr_core::view::{ClusterView, NodeView};

use crate::facts::Tres;
use crate::text;

/// The base state of a node, numbered as Slurm sorts them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Base {
    /// It never registered.
    Unknown = 0,
    /// Out of service.
    Down = 1,
    /// Nothing allocated.
    Idle = 2,
    /// Every CPU allocated.
    Allocated = 3,
    /// Something allocated.
    Mixed = 5,
    /// Isolated while qualifying.
    Soak = 6,
    /// Failed qualification or isolated by an operator.
    Quarantine = 7,
}

/// The base state of a node and its flags.
// GUARDRAIL-ALLOW(DESIGN-BOOL-STATE-MATRIX): owner=API-DESIGN reason=orthogonal Slurm node state flags (drain, completing, busy, planned, silent, reserved, maintenance)
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct State {
    /// What it is doing.
    pub base: Base,
    /// Set to drain.
    pub drain: bool,
    /// Jobs on it are being cleaned up.
    pub completing: bool,
    /// Jobs hold something on it.
    pub busy: bool,
    /// Held for a job that waits.
    pub planned: bool,
    /// Its daemon does not answer.
    pub silent: bool,
    /// A reservation holds it now.
    pub reserved: bool,
    /// And that one is for maintenance.
    pub maintenance: bool,
}

/// The reservation that is on and holds a node, one for maintenance before others.
#[must_use]
pub fn kept<'a>(view: &'a ClusterView, node: &NodeView) -> Option<&'a Reservation> {
    let name = &node.config.name;
    let holds = |r: &&Reservation| r.period.is_on(view.now) && r.nodes.contains(name);
    view.reservations
        .iter()
        .filter(holds)
        .max_by_key(|r| r.maintenance)
}

impl State {
    /// Reads the state of a node.
    #[must_use]
    pub fn of(node: &NodeView) -> Self {
        let held = node
            .alloc_devices
            .iter()
            .chain(&node.alloc_counts)
            .any(|n| *n > 0);
        let busy = node.alloc_cpus > 0 || held;
        let base = if node.status.admin == NodeAdmin::Soak {
            Base::Soak
        } else if node.status.admin == NodeAdmin::Quarantine {
            Base::Quarantine
        } else if node.status.admin == NodeAdmin::Down {
            Base::Down
        } else if node.hardware.is_none() {
            Base::Unknown
        } else if node.alloc_cpus >= node.config.usable_cpus() && busy {
            Base::Allocated
        } else if busy {
            Base::Mixed
        } else {
            Base::Idle
        };
        Self {
            base,
            drain: node.status.admin == NodeAdmin::Drain,
            completing: node.completing,
            busy,
            planned: node.planned && matches!(base, Base::Idle | Base::Mixed),
            silent: !node.responding,
            reserved: false,
            maintenance: false,
        }
    }

    /// The state of a node, with what the reservations add to it.
    #[must_use]
    pub fn in_view(node: &NodeView, view: &ClusterView) -> Self {
        let mut state = Self::of(node);
        if let Some(reservation) = kept(view, node) {
            state.reserved = true;
            state.maintenance = reservation.maintenance;
        }
        state
    }

    /// The word of sinfo and its marker; `long` picks `%T` over `%t`.
    #[must_use]
    pub fn word(self, long: bool) -> String {
        let busy = self.busy || self.completing;
        let (short, full) = if self.drain && busy {
            ("drng", "draining")
        } else if self.drain {
            ("drain", "drained")
        } else {
            match self.base {
                Base::Down => ("down", "down"),
                Base::Soak => ("soak", "soak"),
                Base::Quarantine => ("quar", "quarantine"),
                Base::Allocated => ("alloc", "allocated"),
                _ if self.completing => ("comp", "completing"),
                Base::Idle if self.maintenance => ("maint", "maint"),
                Base::Idle if self.reserved => ("resv", "reserved"),
                Base::Idle if self.planned => ("plnd", "planned"),
                Base::Idle => ("idle", "idle"),
                Base::Mixed => ("mix", "mixed"),
                Base::Unknown => ("unk", "unknown"),
            }
        };
        let marker = if self.silent {
            "*"
        } else if self.maintenance && short != "maint" {
            "$"
        } else if self.completing && self.base == Base::Allocated && !self.drain {
            "+"
        } else if self.planned && self.base == Base::Mixed && !self.drain {
            "-"
        } else {
            ""
        };
        format!("{}{marker}", if long { full } else { short })
    }

    /// `BASE` and its flags, as `scontrol show node` and JSON list them.
    #[must_use]
    pub fn list(self) -> Vec<&'static str> {
        let base = match self.base {
            Base::Unknown => "UNKNOWN",
            Base::Down => "DOWN",
            Base::Soak => "SOAK",
            Base::Quarantine => "QUARANTINE",
            Base::Idle => "IDLE",
            Base::Allocated => "ALLOCATED",
            Base::Mixed => "MIXED",
        };
        let flags = [
            (self.completing, "COMPLETING"),
            (self.drain, "DRAIN"),
            (self.maintenance, "MAINTENANCE"),
            (self.reserved, "RESERVED"),
            (self.silent, "NOT_RESPONDING"),
            (self.planned, "PLANNED"),
        ];
        let set = flags.into_iter().filter(|f| f.0).map(|f| f.1);
        std::iter::once(base).chain(set).collect()
    }

    /// Whether the node can take no new allocation by administrative policy.
    #[must_use]
    pub fn unavailable(self) -> bool {
        self.drain || matches!(self.base, Base::Down | Base::Soak | Base::Quarantine)
    }

    /// Where the state sorts: flagged states first, then mixed, allocated, idle, down.
    #[must_use]
    pub fn rank(self) -> u32 {
        let flags = u32::from(self.maintenance) * 16
            + u32::from(self.drain) * 8
            + u32::from(self.completing) * 4
            + u32::from(self.silent) * 2
            + u32::from(self.planned || self.reserved);
        flags * 16 + self.base as u32
    }
}

/// Devices grouped by kind and model, in the order they are configured.
fn groups(config: &NodeConfig) -> Vec<(&str, Option<&str>, Vec<usize>)> {
    let mut groups: Vec<(&str, Option<&str>, Vec<usize>)> = Vec::new();
    for (i, d) in config.devices.iter().enumerate() {
        let key = (d.kind.as_str(), d.model.as_deref());
        match groups.iter_mut().find(|g| (g.0, g.1) == key) {
            Some(g) => g.2.push(i),
            None => groups.push((key.0, key.1, vec![i])),
        }
    }
    groups
}

/// Shares configured on the devices, by sharing resource.
fn shares(config: &NodeConfig) -> Vec<(&str, Vec<usize>)> {
    let mut shares: Vec<(&str, Vec<usize>)> = Vec::new();
    for (i, d) in config.devices.iter().enumerate() {
        let Some(name) = d.shared_as.as_deref() else {
            continue;
        };
        match shares.iter_mut().find(|s| s.0 == name) {
            Some(s) => s.1.push(i),
            None => shares.push((name, vec![i])),
        }
    }
    shares
}

/// Core affinity of the devices, known where there is only one socket to have it.
fn affinity(config: &NodeConfig, devices: &[usize]) -> &'static str {
    let filed = devices.iter().all(|i| config.devices[*i].file.is_some());
    if config.sockets == 1 && filed {
        "(S:0)"
    } else {
        ""
    }
}

/// `gpu:a100:2(S:0),shard:96(S:0)`, or an empty string.
#[must_use]
pub fn gres(config: &NodeConfig) -> String {
    let mut all = Vec::new();
    for (kind, model, devices) in groups(config) {
        let model = model.map(|m| format!(":{m}")).unwrap_or_default();
        let near = affinity(config, &devices);
        all.push(format!("{kind}{model}:{}{near}", devices.len()));
    }
    for (name, devices) in shares(config) {
        let units: u32 = devices.iter().map(|i| config.devices[*i].units).sum();
        all.push(format!("{name}:{units}{}", affinity(config, &devices)));
    }
    for c in &config.counts {
        let model = c
            .model
            .as_ref()
            .map(|m| format!(":{m}"))
            .unwrap_or_default();
        all.push(format!("{}{model}:{}", c.kind, c.count));
    }
    all.join(",")
}

/// Units held on a device as a whole, and as shares.
fn held(node: &NodeView, config: &DeviceConfig, at: usize) -> (bool, u32) {
    let units = node.alloc_devices.get(at).copied().unwrap_or(0);
    let whole = units > 0 && units >= config.units;
    (whole, if whole { 0 } else { units })
}

/// `gpu:(null):0(IDX:N/A),shard:(null):8(8/96)`.
#[must_use]
pub fn gres_used(node: &NodeView) -> String {
    let config = &node.config;
    let mut all = Vec::new();
    for (kind, model, devices) in groups(config) {
        let index: Vec<u32> = devices
            .iter()
            .filter(|i| held(node, &config.devices[**i], **i).0)
            .map(|i| *i as u32)
            .collect();
        let list = if index.is_empty() {
            "N/A".to_owned()
        } else {
            text::number_set(&index)
        };
        let model = model.unwrap_or("(null)");
        all.push(format!("{kind}:{model}:{}(IDX:{list})", index.len()));
    }
    for (name, devices) in shares(config) {
        let each: Vec<(u32, u32)> = devices
            .iter()
            .map(|i| {
                (
                    held(node, &config.devices[*i], *i).1,
                    config.devices[*i].units,
                )
            })
            .collect();
        let total: u32 = each.iter().map(|e| e.0).sum();
        let each: Vec<String> = each.iter().map(|(n, of)| format!("{n}/{of}")).collect();
        all.push(format!("{name}:(null):{total}({})", each.join(",")));
    }
    for (i, c) in config.counts.iter().enumerate() {
        let used = node.alloc_counts.get(i).copied().unwrap_or(0);
        all.push(format!("{}:(null):{used}(IDX:N/A)", c.kind));
    }
    all.join(",")
}

/// `CfgTRES` without the node count.
#[must_use]
pub fn configured(config: &NodeConfig) -> Tres {
    let mut tres = Tres {
        cpu: config.cpus().into(),
        mem_mb: config.mem_mb,
        node: 1,
        gres: BTreeMap::new(),
    };
    for (kind, _, devices) in groups(config) {
        *tres.gres.entry(format!("gres/{kind}")).or_default() += devices.len() as u64;
    }
    for (name, devices) in shares(config) {
        let units: u64 = devices
            .iter()
            .map(|i| u64::from(config.devices[*i].units))
            .sum();
        *tres.gres.entry(format!("gres/{name}")).or_default() += units;
    }
    for c in &config.counts {
        *tres.gres.entry(format!("gres/{}", c.kind)).or_default() += u64::from(c.count);
    }
    tres
}

/// `AllocTRES`.
#[must_use]
pub fn allocated(node: &NodeView) -> Tres {
    let config = &node.config;
    let mut tres = Tres {
        cpu: node.alloc_cpus.into(),
        mem_mb: node.alloc_mem_mb,
        node: 1,
        gres: BTreeMap::new(),
    };
    for (i, device) in config.devices.iter().enumerate() {
        let (whole, part) = held(node, device, i);
        if whole {
            *tres
                .gres
                .entry(format!("gres/{}", device.kind))
                .or_default() += 1;
        }
        if let Some(name) = device.shared_as.as_ref().filter(|_| part > 0) {
            *tres.gres.entry(format!("gres/{name}")).or_default() += u64::from(part);
        }
    }
    for (i, c) in config.counts.iter().enumerate() {
        let used = node.alloc_counts.get(i).copied().unwrap_or(0);
        *tres.gres.entry(format!("gres/{}", c.kind)).or_default() += u64::from(used);
    }
    tres
}

/// Hidden partitions and those closed to the user's groups are left out without `--all`.
#[must_use]
pub fn closed(partition: &PartitionConfig) -> bool {
    let uid = rustix::process::getuid().as_raw();
    let mine = || {
        let mut mine = vec![rustix::process::getgid().as_raw()];
        let groups = rustix::process::getgroups().unwrap_or_default();
        mine.extend(groups.iter().map(|g| g.as_raw()));
        mine
    };
    closed_to(partition, uid, mine)
}

/// Whether the partition is one of those for this user, who is in the groups `gids` gives.
pub(crate) fn closed_to(
    partition: &PartitionConfig,
    uid: u32,
    gids: impl FnOnce() -> Vec<u32>,
) -> bool {
    if uid == 0 {
        return false;
    }
    let allowed = || {
        let mine = gids();
        partition.allow_gids.iter().any(|g| mine.contains(g))
    };
    partition.hidden || (!partition.allow_gids.is_empty() && !allowed())
}

#[cfg(test)]
pub(crate) mod fixture {
    //! The two nodes of the invented cluster: `n1` half used, `n2` with a GPU and idle.

    use std::sync::Arc;

    use purr_core::cluster::{DeviceConfig, PartitionConfig};
    use purr_core::ids::NodeIdx;
    use purr_core::msg::{Hardware, NodeStatus};
    use purr_core::time::Time;
    use purr_core::view::{ClusterView, NodeView};

    use crate::facts::fixture::{NOW, config};

    pub(crate) fn node(at: u32, alloc_cpus: u32) -> NodeView {
        let mut cfg = config().nodes[at as usize].clone();
        if at == 1 {
            cfg.devices.push(DeviceConfig {
                kind: "gpu".into(),
                model: None,
                file: Some("/dev/nvidia0".into()),
                units: 96,
                shared_as: Some("shard".into()),
            });
        }
        NodeView {
            node: NodeIdx(at),
            alloc_devices: vec![0; cfg.devices.len()],
            alloc_counts: Vec::new(),
            config: Arc::new(cfg),
            status: NodeStatus::default(),
            hardware: Some(Arc::new(Hardware {
                os: "Linux test".into(),
                arch: "x86_64".into(),
                booted: Time::from_secs(NOW - 86_400),
                ..Hardware::default()
            })),
            responding: true,
            seen: Some(Time::from_secs(NOW - 3600)),
            alloc_cpus,
            alloc_mem_mb: u64::from(alloc_cpus) * 1024,
            jobs: u32::from(alloc_cpus > 0),
            completing: false,
            planned: false,
            free_mem_mb: 20_000,
            load: 150,
            gpus: None,
            health: None,
            reboot: None,
        }
    }

    pub(crate) fn cluster() -> ClusterView {
        let partitions: Vec<PartitionConfig> = config().partitions;
        let partitions = partitions
            .into_iter()
            .enumerate()
            .map(|(i, mut p)| {
                p.default = i == 0;
                p
            })
            .collect();
        ClusterView {
            now: Time::from_secs(NOW),
            name: "test".into(),
            nodes: vec![node(0, 4), node(1, 0)],
            partitions,
            reservations: Vec::new(),
            licenses: Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fixture::node;
    use super::*;

    #[test]
    fn states_read_as_sinfo_and_scontrol_write_them() {
        let mut n = node(0, 4);
        let state = State::of(&n);
        assert_eq!(
            (state.word(false), state.word(true)),
            ("mix".into(), "mixed".into())
        );
        n.planned = true;
        assert_eq!(State::of(&n).word(false), "mix-");
        assert_eq!(State::of(&n).list(), ["MIXED", "PLANNED"]);
        n.status.admin = NodeAdmin::Drain;
        assert_eq!(State::of(&n).word(true), "draining");
        n.alloc_cpus = 0;
        n.responding = false;
        assert_eq!(State::of(&n).word(false), "drain*");
        assert_eq!(
            State::of(&n).list(),
            ["IDLE", "DRAIN", "NOT_RESPONDING", "PLANNED"]
        );
        n.status.admin = NodeAdmin::Down;
        assert_eq!(State::of(&n).word(false), "down*");
        let mut full = node(0, 16);
        full.completing = true;
        assert_eq!(State::of(&full).word(false), "alloc+");
        assert!(State::of(&node(1, 0)).rank() < State::of(&node(0, 4)).rank());
    }

    #[test]
    fn devices_and_shares_are_counted_apart() {
        let mut n = node(1, 4);
        assert_eq!(gres(&n.config), "gpu:1(S:0),shard:96(S:0)");
        n.alloc_devices = vec![8];
        assert_eq!(gres_used(&n), "gpu:(null):0(IDX:N/A),shard:(null):8(8/96)");
        assert_eq!(
            configured(&n.config).listing(false, true),
            "cpu=16,mem=32G,billing=16,gres/gpu=1,gres/shard=96"
        );
        assert_eq!(
            allocated(&n).listing(false, false),
            "cpu=4,mem=4G,gres/shard=8"
        );
        n.alloc_devices = vec![96];
        assert_eq!(gres_used(&n), "gpu:(null):1(IDX:0),shard:(null):0(0/96)");
        assert_eq!(
            allocated(&n).listing(false, false),
            "cpu=4,mem=4G,gres/gpu=1"
        );
    }
}
