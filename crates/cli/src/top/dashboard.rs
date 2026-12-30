//! Headless SSH-friendly cluster dashboard snapshots for `purr top`: partition utilization bars,
//! compact node state heatmap grid, GPU/MIG/lent-spare breakdown, and controller HA/WAL health.

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;

use purr_core::cluster::{NodeAdmin, PartitionState};
use purr_core::ids::NodeIdx;
use purr_core::job::JobState;
use purr_core::time::Time;
use purr_core::view::{ClusterView, JobsView, NodeView, StatsView};

use crate::facts::People;
use crate::json::Json;
use crate::text;

/// Upper bound used when pre-sizing partition collections.
pub const MAX_PARTITIONS: usize = 1024;
/// Upper bound used when pre-sizing node collections.
pub const MAX_NODES: usize = 65_536;
/// Maximum heatmap cells rendered on a single line.
pub const HEATMAP_ROW_WIDTH: usize = 64;

/// Filters applied to a dashboard snapshot.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DashboardFilter {
    /// Keep only jobs and nodes belonging to this partition (case-insensitive).
    pub partition: Option<String>,
    /// Keep only jobs submitted by this login name or numeric UID.
    pub user: Option<String>,
    /// Keep only jobs matching this state name or short code (case-insensitive).
    pub state: Option<String>,
}

impl DashboardFilter {
    /// Returns `true` when no filter constraints are set.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.partition.is_none() && self.user.is_none() && self.state.is_none()
    }
}

/// Controller replication role shown in the HA health header.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum HaRole {
    /// Single standalone controller with no active replication peer reported.
    #[default]
    Standalone,
    /// Active HA leader accepting mutations and replicating WAL entries.
    Leader,
    /// Standby replica tailing the leader WAL.
    Follower,
}

impl HaRole {
    /// Lowercase role label for text and JSON output.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Standalone => "standalone",
            Self::Leader => "leader",
            Self::Follower => "follower",
        }
    }
}

/// Controller HA and WAL durability metrics shown in the dashboard header.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HaHealth {
    /// Active controller role.
    pub role: HaRole,
    /// Current consensus/fencing epoch when HA metadata is available.
    pub epoch: Option<u64>,
    /// Standby replication lag in milliseconds when reported.
    pub replica_lag_ms: Option<u64>,
    /// Total WAL batches flushed by the controller.
    pub wal_batches: u64,
    /// Total WAL bytes written by the controller.
    pub wal_bytes: u64,
    /// Mean WAL fsync latency in microseconds (`total_sync_us / wal_batches`).
    pub wal_avg_sync_us: Option<u64>,
}

impl HaHealth {
    /// Populates WAL metrics from a controller [`StatsView`] while keeping HA replication fields
    /// unset (`Standalone`, no fabricated epoch or lag).
    #[must_use]
    pub fn from_stats(stats: &StatsView) -> Self {
        let [wal_batches, wal_bytes, total_sync_us] = stats.log;
        let wal_avg_sync_us = (wal_batches > 0).then(|| total_sync_us / wal_batches);
        Self {
            role: HaRole::Standalone,
            epoch: None,
            replica_lag_ms: None,
            wal_batches,
            wal_bytes,
            wal_avg_sync_us,
        }
    }
}

/// Compact node classification for the cluster heatmap grid.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NodeHeatmapState {
    /// Node is up, responding, and holds no active work.
    Idle,
    /// Node is up, responding, and partially allocated.
    Mixed,
    /// Node is up, responding, and fully allocated.
    Allocated,
    /// Node is draining or in qualification soak.
    Draining,
    /// Node is down, quarantined, or not responding.
    Down,
    /// Node is powered down for energy savings.
    PowerSave,
}

impl NodeHeatmapState {
    /// Single ASCII glyph used in the compact node heatmap grid.
    #[must_use]
    pub const fn symbol(self) -> char {
        match self {
            Self::Idle => '.',
            Self::Mixed => 'm',
            Self::Allocated => '#',
            Self::Draining => 'd',
            Self::Down => 'X',
            Self::PowerSave => '~',
        }
    }

    /// Canonical lowercase label for legends and JSON output.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Mixed => "mixed",
            Self::Allocated => "allocated",
            Self::Draining => "draining",
            Self::Down => "down",
            Self::PowerSave => "power_save",
        }
    }
}

/// One node cell inside [`DashboardSnapshot::node_states`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NodeStateCell {
    /// Configured node name.
    pub name: String,
    /// Classified heatmap state.
    pub state: NodeHeatmapState,
}

/// Aggregated resource and queue summary for a single partition.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PartitionSummary {
    /// Partition name.
    pub name: String,
    /// Partition state (`UP`, `DOWN`, `DRAIN`, or `INACTIVE`).
    pub state: &'static str,
    /// Allocated CPUs across nodes in this partition.
    pub allocated_cpus: u64,
    /// Total configured CPUs across nodes in this partition.
    pub total_cpus: u64,
    /// Allocated memory in MiB.
    pub allocated_mem_mb: u64,
    /// Total configured memory in MiB.
    pub total_mem_mb: u64,
    /// Allocated whole/shared GPU devices.
    pub allocated_gpus: u64,
    /// Total GPU devices.
    pub total_gpus: u64,
    /// Matching running/suspended/completing jobs queued in this partition.
    pub running_jobs: u64,
    /// Matching pending jobs queued in this partition.
    pub pending_jobs: u64,
    /// Partition allows lending idle owner capacity to guests.
    pub lends_spare: bool,
    /// Partition schedules guest jobs on spare/lent capacity.
    pub is_spare: bool,
}

/// Aggregated GPU, MIG, and lent/spare-capacity utilization breakdown.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GpuBreakdown {
    /// Total configured GPU devices across visible nodes.
    pub total_gpus: u64,
    /// GPU devices currently holding at least one allocation unit.
    pub allocated_gpus: u64,
    /// GPU devices with live telemetry reports.
    pub measured_gpus: u64,
    /// Measured GPUs currently throttled by heat or power limits.
    pub throttled_gpus: u64,
    /// Total reported VRAM in use in MiB.
    pub vram_used_mb: u64,
    /// Total reported VRAM capacity in MiB.
    pub vram_total_mb: u64,
    /// Average owner compute percentage across measured GPUs.
    pub owner_busy_avg_pct: u8,
    /// Average guest compute percentage across measured GPUs.
    pub guest_busy_avg_pct: u8,
    /// Allocated MIG slices/units across visible nodes.
    pub mig_allocated: u64,
    /// Total configured MIG slices/units across visible nodes.
    pub mig_total: u64,
    /// GPU devices currently lending or carrying guest activity.
    pub lent_gpu_devices: u64,
    /// Matching running/suspended jobs executing as spare guests.
    pub spare_guest_jobs: u64,
    /// CPUs held by matching spare guest jobs.
    pub spare_guest_cpus: u64,
    /// GPU allocations held by matching spare guest jobs.
    pub spare_guest_gpus: u64,
    /// Visible partitions configured with `Lend`.
    pub lending_partitions: u64,
    /// Visible partitions configured with `Spare`.
    pub spare_partitions: u64,
}

/// Aggregated headless cluster dashboard snapshot.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DashboardSnapshot {
    /// Cluster name.
    pub cluster: String,
    /// Snapshot timestamp.
    pub now: Time,
    /// Total matching running/suspended/completing jobs.
    pub total_running: u64,
    /// Total matching pending jobs.
    pub total_pending: u64,
    /// Total jobs matching the filter (including terminal states if present).
    pub total_filtered_jobs: u64,
    /// Number of visible nodes in the heatmap.
    pub total_nodes: u64,
    /// Optional controller HA and WAL health metrics.
    pub ha: Option<HaHealth>,
    /// Per-partition utilization summaries.
    pub partitions: Vec<PartitionSummary>,
    /// Compact node heatmap cells.
    pub node_states: Vec<NodeStateCell>,
    /// GPU, MIG, and lent/spare breakdown.
    pub gpu: GpuBreakdown,
}

impl DashboardSnapshot {
    /// Aggregates a snapshot from controller views in a single linear pass over jobs and nodes.
    #[must_use]
    pub fn from_views(
        cluster: &ClusterView,
        jobs: &JobsView,
        stats: Option<&StatsView>,
        ha: Option<HaHealth>,
        people: &People,
        filter: &DashboardFilter,
    ) -> Self {
        let part_filter = filter
            .partition
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(str::to_ascii_lowercase);
        let user_filter = filter
            .user
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(|u| (u.to_ascii_lowercase(), u.parse::<u32>().ok()));
        let state_filter = filter
            .state
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(str::to_ascii_lowercase);

        let mut partitions = Vec::with_capacity(cluster.partitions.len().min(MAX_PARTITIONS));
        let mut part_index_by_name: HashMap<String, usize> =
            HashMap::with_capacity(cluster.partitions.len().min(MAX_PARTITIONS));
        let mut allowed_nodes: HashSet<&str> = HashSet::new();
        let mut lending_nodes: HashSet<&str> = HashSet::new();
        let mut node_by_name: HashMap<&str, &NodeView> =
            HashMap::with_capacity(cluster.nodes.len().min(MAX_NODES));

        for node in &cluster.nodes {
            node_by_name.insert(node.config.name.as_str(), node);
        }

        let mut gpu = GpuBreakdown::default();
        for part in &cluster.partitions {
            let lower_name = part.name.to_ascii_lowercase();
            if part_filter
                .as_deref()
                .is_some_and(|wanted| lower_name != wanted)
            {
                continue;
            }
            let mut summary = PartitionSummary {
                name: part.name.clone(),
                state: partition_state_label(part.state),
                lends_spare: part.sharing.lend,
                is_spare: part.sharing.spare,
                ..PartitionSummary::default()
            };
            if part.sharing.lend {
                gpu.lending_partitions += 1;
            }
            if part.sharing.spare {
                gpu.spare_partitions += 1;
            }
            for node_name in &part.nodes {
                allowed_nodes.insert(node_name.as_str());
                if part.sharing.lend {
                    lending_nodes.insert(node_name.as_str());
                }
                if let Some(node) = node_by_name.get(node_name.as_str()) {
                    summary.allocated_cpus += u64::from(node.alloc_cpus);
                    summary.total_cpus += u64::from(node.config.cpus());
                    summary.allocated_mem_mb += node.alloc_mem_mb;
                    summary.total_mem_mb += node.config.mem_mb;
                    let (alloc_g, total_g) = node_gpu_counts(node);
                    summary.allocated_gpus += alloc_g;
                    summary.total_gpus += total_g;
                }
            }
            let idx = partitions.len();
            part_index_by_name.insert(part.name.clone(), idx);
            partitions.push(summary);
        }

        let job_part_map: Vec<Option<usize>> = jobs
            .names
            .partitions
            .iter()
            .map(|name| part_index_by_name.get(name).copied())
            .collect();
        let is_gpu_gres: Vec<bool> = jobs
            .names
            .gres
            .iter()
            .map(|name| name == "gpu" || name.starts_with("gpu:"))
            .collect();

        let mut uid_match_cache: HashMap<u32, bool> = HashMap::new();
        let mut guest_devices: HashSet<(NodeIdx, u16)> = HashSet::new();
        let mut total_running = 0_u64;
        let mut total_pending = 0_u64;
        let mut total_filtered_jobs = 0_u64;

        for job in &jobs.jobs {
            if let Some(wanted) = state_filter.as_deref()
                && !job.state.name().eq_ignore_ascii_case(wanted)
                && !job.state.code().eq_ignore_ascii_case(wanted)
            {
                continue;
            }
            if let Some((wanted_name, wanted_uid)) = user_filter.as_ref() {
                let uid = job.spec.cred.uid;
                let matched = *uid_match_cache.entry(uid).or_insert_with(|| {
                    if *wanted_uid == Some(uid) {
                        return true;
                    }
                    let mut hit = false;
                    people.with_user_in(jobs, uid, |login| {
                        hit = login.eq_ignore_ascii_case(wanted_name);
                    });
                    hit
                });
                if !matched {
                    continue;
                }
            }

            let mut matched_part_indices = [None; 4];
            let mut matched_any_part = false;
            let mut matched_count = 0usize;
            for part_idx in &job.parts {
                if let Some(Some(local_idx)) = job_part_map.get(part_idx.idx()) {
                    matched_any_part = true;
                    if matched_count < matched_part_indices.len() {
                        matched_part_indices[matched_count] = Some(*local_idx);
                    }
                    matched_count += 1;
                }
            }
            if part_filter.is_some() && !matched_any_part {
                continue;
            }

            total_filtered_jobs += 1;
            let holds = matches!(job.state, JobState::Running | JobState::Suspended)
                || job.ending.is_some();
            if holds {
                total_running += 1;
            } else if job.state == JobState::Pending {
                total_pending += 1;
            }

            if matched_count <= matched_part_indices.len() {
                for local_idx in matched_part_indices.into_iter().flatten() {
                    if let Some(part) = partitions.get_mut(local_idx) {
                        if holds {
                            part.running_jobs += 1;
                        } else if job.state == JobState::Pending {
                            part.pending_jobs += 1;
                        }
                    }
                }
            } else {
                for part_idx in &job.parts {
                    if let Some(Some(local_idx)) = job_part_map.get(part_idx.idx())
                        && let Some(part) = partitions.get_mut(*local_idx)
                    {
                        if holds {
                            part.running_jobs += 1;
                        } else if job.state == JobState::Pending {
                            part.pending_jobs += 1;
                        }
                    }
                }
            }

            if holds
                && let Some(alloc) = job.alloc.as_ref()
                && alloc.guest
            {
                gpu.spare_guest_jobs += 1;
                for node_alloc in &alloc.nodes {
                    gpu.spare_guest_cpus += u64::from(node_alloc.cpus);
                    for dev in &node_alloc.devices {
                        if is_gpu_gres
                            .get(usize::from(dev.kind.0))
                            .copied()
                            .unwrap_or(false)
                        {
                            gpu.spare_guest_gpus += 1;
                            guest_devices.insert((node_alloc.node, dev.device));
                        }
                    }
                }
            }
        }

        let mut node_states = Vec::with_capacity(cluster.nodes.len().min(MAX_NODES));
        let mut owner_busy_sum = 0_u64;
        let mut guest_busy_sum = 0_u64;
        for node in &cluster.nodes {
            if part_filter.is_some() && !allowed_nodes.contains(node.config.name.as_str()) {
                continue;
            }
            node_states.push(NodeStateCell {
                name: node.config.name.clone(),
                state: classify_node(node),
            });
            let is_lending = lending_nodes.contains(node.config.name.as_str());
            let report = node.gpus.as_deref();
            for (at, dev) in node.config.devices.iter().enumerate() {
                if dev.kind == "gpu" {
                    gpu.total_gpus += 1;
                    let held = node.alloc_devices.get(at).is_some_and(|&units| units > 0);
                    gpu.allocated_gpus += u64::from(held);
                    let telemetry = report.and_then(|r| r.devices.get(at).copied().flatten());
                    let guest_active = u16::try_from(at)
                        .is_ok_and(|dev_idx| guest_devices.contains(&(node.node, dev_idx)));
                    let lent_telemetry = telemetry.is_some_and(|s| s.guests > 0 || s.quiet);
                    if guest_active || (is_lending && lent_telemetry) {
                        gpu.lent_gpu_devices += 1;
                    }
                    if let Some(state) = telemetry {
                        gpu.measured_gpus += 1;
                        gpu.vram_used_mb += state.used_mb;
                        gpu.vram_total_mb += state.mem_mb;
                        owner_busy_sum += u64::from(state.owners);
                        guest_busy_sum += u64::from(state.guests);
                        gpu.throttled_gpus += u64::from(state.slowed);
                    }
                }
                if is_mig_device(dev) {
                    gpu.mig_total += u64::from(dev.units.max(1));
                    gpu.mig_allocated +=
                        u64::from(node.alloc_devices.get(at).copied().unwrap_or(0));
                }
            }
        }

        gpu.owner_busy_avg_pct = owner_busy_sum.checked_div(gpu.measured_gpus).unwrap_or(0) as u8;
        gpu.guest_busy_avg_pct = guest_busy_sum.checked_div(gpu.measured_gpus).unwrap_or(0) as u8;

        let ha = ha.or_else(|| stats.map(HaHealth::from_stats));
        let total_nodes = node_states.len() as u64;

        Self {
            cluster: cluster.name.clone(),
            now: cluster.now,
            total_running,
            total_pending,
            total_filtered_jobs,
            total_nodes,
            ha,
            partitions,
            node_states,
            gpu,
        }
    }
}

const fn partition_state_label(state: PartitionState) -> &'static str {
    match state {
        PartitionState::Up => "UP",
        PartitionState::Down => "DOWN",
        PartitionState::Drain => "DRAIN",
        PartitionState::Inactive => "INACTIVE",
    }
}

fn node_gpu_counts(node: &NodeView) -> (u64, u64) {
    let mut alloc = 0_u64;
    let mut total = 0_u64;
    for (at, dev) in node.config.devices.iter().enumerate() {
        if dev.kind == "gpu" {
            total += 1;
            if node.alloc_devices.get(at).is_some_and(|&units| units > 0) {
                alloc += 1;
            }
        }
    }
    (alloc, total)
}

fn is_mig_device(dev: &purr_core::cluster::DeviceConfig) -> bool {
    dev.kind.eq_ignore_ascii_case("mig")
        || dev
            .shared_as
            .as_deref()
            .is_some_and(|s| s.eq_ignore_ascii_case("mig"))
        || dev
            .file
            .as_deref()
            .is_some_and(|f| f.starts_with("/dev/nvidia-caps"))
}

fn classify_node(node: &NodeView) -> NodeHeatmapState {
    let is_power_save_reason = node.status.reason.as_ref().is_some_and(|reason| {
        let lower = reason.text.to_ascii_lowercase();
        lower.contains("power-save")
            || lower.contains("powersave")
            || lower.contains("power save")
            || lower.contains("powered down")
    });
    let is_power_save_feature = node.config.features.iter().any(|feat| {
        feat.eq_ignore_ascii_case("power-save") || feat.eq_ignore_ascii_case("powersave")
    }) && !node.responding
        && node.jobs == 0;
    if (node.status.admin == NodeAdmin::Down && is_power_save_reason) || is_power_save_feature {
        return NodeHeatmapState::PowerSave;
    }
    match node.status.admin {
        NodeAdmin::Drain | NodeAdmin::Soak => NodeHeatmapState::Draining,
        NodeAdmin::Down | NodeAdmin::Quarantine => NodeHeatmapState::Down,
        NodeAdmin::Up if !node.responding => NodeHeatmapState::Down,
        NodeAdmin::Up => {
            let total_cpus = node.config.cpus();
            if node.alloc_cpus == 0 && node.alloc_mem_mb == 0 && node.jobs == 0 {
                NodeHeatmapState::Idle
            } else if total_cpus > 0 && node.alloc_cpus >= total_cpus {
                NodeHeatmapState::Allocated
            } else {
                NodeHeatmapState::Mixed
            }
        }
    }
}

fn pct(used: u64, total: u64) -> u64 {
    if total == 0 {
        return 0;
    }
    used.saturating_mul(100) / total
}

fn utilization_meter(used: u64, total: u64, width: usize) -> String {
    let share = pct(used, total).min(100) as usize;
    let filled = (share * width + 50) / 100;
    let mut out = String::with_capacity(width + 2);
    out.push('[');
    for _ in 0..filled {
        out.push('#');
    }
    for _ in filled..width {
        out.push('.');
    }
    out.push(']');
    out
}

fn mem_label(mb: u64) -> String {
    if mb >= 1_048_576 {
        format!("{:.1}T", mb as f64 / 1_048_576.0)
    } else if mb >= 1024 {
        format!("{:.1}G", mb as f64 / 1024.0)
    } else {
        format!("{mb}M")
    }
}

fn count_states(cells: &[NodeStateCell]) -> [u64; 6] {
    let mut counts = [0_u64; 6];
    for cell in cells {
        match cell.state {
            NodeHeatmapState::Idle => counts[0] += 1,
            NodeHeatmapState::Mixed => counts[1] += 1,
            NodeHeatmapState::Allocated => counts[2] += 1,
            NodeHeatmapState::Draining => counts[3] += 1,
            NodeHeatmapState::Down => counts[4] += 1,
            NodeHeatmapState::PowerSave => counts[5] += 1,
        }
    }
    counts
}

/// Renders an SSH-friendly plain-text dashboard snapshot without requiring cursor movement.
#[must_use]
pub fn render_dashboard(
    snapshot: &DashboardSnapshot,
    filter: &DashboardFilter,
    width: usize,
) -> String {
    let width = width.max(40);
    let mut out = String::with_capacity(1024);
    let cluster = text::safe(&snapshot.cluster);
    let ok = writeln!(
        out,
        "purr top dashboard  {cluster}  running={}  pending={}  matched={}  nodes={}",
        snapshot.total_running,
        snapshot.total_pending,
        snapshot.total_filtered_jobs,
        snapshot.total_nodes,
    );
    debug_assert!(ok.is_ok());

    if !filter.is_empty() {
        out.push_str("Filters:");
        if let Some(part) = &filter.partition {
            let ok = write!(out, " partition={}", text::safe(part));
            debug_assert!(ok.is_ok());
        }
        if let Some(user) = &filter.user {
            let ok = write!(out, " user={}", text::safe(user));
            debug_assert!(ok.is_ok());
        }
        if let Some(state) = &filter.state {
            let ok = write!(out, " state={}", text::safe(state));
            debug_assert!(ok.is_ok());
        }
        out.push('\n');
    }

    // Controller HA & WAL health header.
    out.push_str("HA/WAL:\n");
    if let Some(ha) = &snapshot.ha {
        let epoch = ha.epoch.map_or_else(|| "n/a".to_owned(), |e| e.to_string());
        let lag = ha
            .replica_lag_ms
            .map_or_else(|| "n/a".to_owned(), |ms| format!("{ms}ms"));
        let sync = ha
            .wal_avg_sync_us
            .map_or_else(|| "n/a".to_owned(), |us| format!("{us}us"));
        let ok = writeln!(
            out,
            "  role={}  epoch={epoch}  replica_lag={lag}  wal_batches={}  wal_bytes={}  wal_sync_avg={sync}",
            ha.role.as_str(),
            ha.wal_batches,
            ha.wal_bytes,
        );
        debug_assert!(ok.is_ok());
    } else {
        out.push_str("  unavailable\n");
    }

    // Partition utilization summary bars.
    out.push_str("Partitions:\n");
    if snapshot.partitions.is_empty() {
        out.push_str("  (none)\n");
    } else {
        let bar_w = if width >= 110 { 16 } else { 10 };
        for part in &snapshot.partitions {
            let name = text::safe(&part.name);
            let mut flags = String::new();
            if part.lends_spare {
                flags.push_str(" lend");
            }
            if part.is_spare {
                flags.push_str(" spare");
            }
            let ok = writeln!(
                out,
                "  {name:<12} {:<8} cpu {} {}/{}  mem {} {}/{}  gpu {}/{}  R={} PD={}{flags}",
                part.state,
                utilization_meter(part.allocated_cpus, part.total_cpus, bar_w),
                part.allocated_cpus,
                part.total_cpus,
                utilization_meter(part.allocated_mem_mb, part.total_mem_mb, bar_w),
                mem_label(part.allocated_mem_mb),
                mem_label(part.total_mem_mb),
                part.allocated_gpus,
                part.total_gpus,
                part.running_jobs,
                part.pending_jobs,
            );
            debug_assert!(ok.is_ok());
        }
    }

    // Compact node state heatmap grid.
    let counts = count_states(&snapshot.node_states);
    out.push_str("Nodes:\n");
    let ok = writeln!(
        out,
        "  idle={}  mixed={}  alloc={}  drain={}  down={}  power_save={}",
        counts[0], counts[1], counts[2], counts[3], counts[4], counts[5],
    );
    debug_assert!(ok.is_ok());
    if snapshot.node_states.is_empty() {
        out.push_str("  (none)\n");
    } else {
        let row_width = HEATMAP_ROW_WIDTH.min(width.saturating_sub(4).max(16));
        for chunk in snapshot.node_states.chunks(row_width) {
            out.push_str("  ");
            for cell in chunk {
                out.push(cell.state.symbol());
            }
            out.push('\n');
        }
        out.push_str("  legend: .=idle m=mixed #=alloc d=drain X=down ~=power_save\n");
    }

    // GPU / MIG / lent-spare breakdown.
    let g = &snapshot.gpu;
    out.push_str("GPUs/MIG/Spare:\n");
    let ok = writeln!(
        out,
        "  gpus {} {}/{}  measured={}  throttled={}  vram {}/{}  busy owner={}% guest={}%",
        utilization_meter(g.allocated_gpus, g.total_gpus, 12),
        g.allocated_gpus,
        g.total_gpus,
        g.measured_gpus,
        g.throttled_gpus,
        mem_label(g.vram_used_mb),
        mem_label(g.vram_total_mb),
        g.owner_busy_avg_pct,
        g.guest_busy_avg_pct,
    );
    debug_assert!(ok.is_ok());
    let ok = writeln!(
        out,
        "  mig {}/{}  lent_gpus={}  spare_jobs={}  spare_cpus={}  spare_gpus={}  lending_parts={}  spare_parts={}",
        g.mig_allocated,
        g.mig_total,
        g.lent_gpu_devices,
        g.spare_guest_jobs,
        g.spare_guest_cpus,
        g.spare_guest_gpus,
        g.lending_partitions,
        g.spare_partitions,
    );
    debug_assert!(ok.is_ok());
    out
}

/// Serializes a dashboard snapshot and active filter state as a JSON document.
#[must_use]
pub fn render_dashboard_json(snapshot: &DashboardSnapshot, filter: &DashboardFilter) -> String {
    let counts = count_states(&snapshot.node_states);
    let heatmap: String = snapshot
        .node_states
        .iter()
        .map(|cell| cell.state.symbol())
        .collect();
    Json::document(|j| {
        j.str("cluster", &snapshot.cluster);
        j.raw("timestamp_ms", snapshot.now.0);
        j.obj("filter", |j| {
            match &filter.partition {
                Some(v) => j.str("partition", v),
                None => j.raw("partition", "null"),
            }
            match &filter.user {
                Some(v) => j.str("user", v),
                None => j.raw("user", "null"),
            }
            match &filter.state {
                Some(v) => j.str("state", v),
                None => j.raw("state", "null"),
            }
        });
        j.obj("totals", |j| {
            j.raw("running", snapshot.total_running);
            j.raw("pending", snapshot.total_pending);
            j.raw("matched_jobs", snapshot.total_filtered_jobs);
            j.raw("nodes", snapshot.total_nodes);
        });
        match &snapshot.ha {
            Some(ha) => j.obj("ha", |j| {
                j.str("role", ha.role.as_str());
                match ha.epoch {
                    Some(epoch) => j.raw("epoch", epoch),
                    None => j.raw("epoch", "null"),
                }
                match ha.replica_lag_ms {
                    Some(ms) => j.raw("replica_lag_ms", ms),
                    None => j.raw("replica_lag_ms", "null"),
                }
                j.raw("wal_batches", ha.wal_batches);
                j.raw("wal_bytes", ha.wal_bytes);
                match ha.wal_avg_sync_us {
                    Some(us) => j.raw("wal_avg_sync_us", us),
                    None => j.raw("wal_avg_sync_us", "null"),
                }
            }),
            None => j.raw("ha", "null"),
        }
        j.arr("partitions", |j| {
            for part in &snapshot.partitions {
                j.obj("", |j| {
                    j.str("name", &part.name);
                    j.str("state", part.state);
                    j.raw("allocated_cpus", part.allocated_cpus);
                    j.raw("total_cpus", part.total_cpus);
                    j.raw("allocated_mem_mb", part.allocated_mem_mb);
                    j.raw("total_mem_mb", part.total_mem_mb);
                    j.raw("allocated_gpus", part.allocated_gpus);
                    j.raw("total_gpus", part.total_gpus);
                    j.raw("running_jobs", part.running_jobs);
                    j.raw("pending_jobs", part.pending_jobs);
                    j.raw("lends_spare", part.lends_spare);
                    j.raw("is_spare", part.is_spare);
                });
            }
        });
        j.obj("nodes", |j| {
            j.raw("idle", counts[0]);
            j.raw("mixed", counts[1]);
            j.raw("allocated", counts[2]);
            j.raw("draining", counts[3]);
            j.raw("down", counts[4]);
            j.raw("power_save", counts[5]);
            j.str("heatmap", &heatmap);
        });
        j.obj("gpu", |j| {
            let g = &snapshot.gpu;
            j.raw("total", g.total_gpus);
            j.raw("allocated", g.allocated_gpus);
            j.raw("measured", g.measured_gpus);
            j.raw("throttled", g.throttled_gpus);
            j.raw("vram_used_mb", g.vram_used_mb);
            j.raw("vram_total_mb", g.vram_total_mb);
            j.raw("owner_busy_avg_pct", g.owner_busy_avg_pct);
            j.raw("guest_busy_avg_pct", g.guest_busy_avg_pct);
            j.raw("mig_allocated", g.mig_allocated);
            j.raw("mig_total", g.mig_total);
            j.raw("lent_gpu_devices", g.lent_gpu_devices);
            j.raw("spare_guest_jobs", g.spare_guest_jobs);
            j.raw("spare_guest_cpus", g.spare_guest_cpus);
            j.raw("spare_guest_gpus", g.spare_guest_gpus);
            j.raw("lending_partitions", g.lending_partitions);
            j.raw("spare_partitions", g.spare_partitions);
        });
    })
}
