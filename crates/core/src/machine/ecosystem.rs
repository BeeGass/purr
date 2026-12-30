//! Unified zero-I/O ecosystem coordinator combining WCKey accounting, power saving,
//! burst-buffer staging and fencing, remote license leases, and dynamic node lifecycle.
//!
//! All state transitions stay deterministic and free of I/O or ambient clock reads so
//! the same coordinator runs in unit tests, simulators, and controller integrations.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::acct::wckey::{WckeyBook, WckeyError, WckeyId};
use crate::dynamic_nodes::{
    self, DynamicNodeError, DynamicNodeEvent, DynamicNodeRecord, DynamicNodeState,
};
use crate::ids::{JobId, NodeIdx};
use crate::machine::burst_buffer::{BbClaim, BbError, BbPhase, BurstBufferBook};
use crate::machine::power_save::{PowerSaveBook, PowerState};
use crate::sched::remote_license::{RemoteLicenseBook, RemotePool};
use crate::time::{Span, Time};

/// Upper bound on pre-sized snapshot vectors returned by status views.
const MAX_STATUS_ENTRIES: usize = 65_536;

/// Upper bound on concurrent jobs mapped to WCKeys inside one coordinator.
const MAX_TRACKED_JOBS: usize = 100_000;

/// Configured remote license pool parsed from `Licenses=name@server:count`.
// EXHAUSTIVE-CLOSED-DOMAIN: workspace configuration value struct
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteLicenseConfig {
    /// License resource name (for example, `fluent`).
    pub name: String,
    /// Remote license database/server endpoint (for example, `licdb`).
    pub server: String,
    /// Configured token count visible to this cluster.
    pub count: u32,
}

/// Typed cluster ecosystem configuration derived from `slurm.conf` directives.
// EXHAUSTIVE-CLOSED-DOMAIN: workspace configuration value struct
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EcosystemConfig {
    /// `TrackWCKey`: whether jobs are attributed to workload characterization keys.
    pub track_wckey: bool,
    /// `DefWCKey`: optional default WCKey applied when a job names none.
    pub def_wckey: Option<String>,
    /// `SuspendProgram`: executable path used to suspend idle nodes.
    pub suspend_program: Option<String>,
    /// `ResumeProgram`: executable path used to resume suspended nodes.
    pub resume_program: Option<String>,
    /// `SuspendTime`: idle duration before a node becomes eligible to suspend.
    /// `None` disables idle suspension.
    pub suspend_time: Option<Span>,
    /// `ResumeTimeout`: maximum wait for a resuming node before recording a fault.
    pub resume_timeout: Span,
    /// `SuspendRate`: maximum nodes initiated for suspend per pass (`0` means unlimited).
    pub suspend_rate: u32,
    /// `ResumeRate`: maximum nodes initiated for resume per pass (`0` means unlimited).
    pub resume_rate: u32,
    /// `BurstBufferType`: configured plugin name (`None` when disabled).
    pub burst_buffer_type: Option<String>,
    /// Remote license entries parsed from `Licenses=name@server:count`.
    pub remote_licenses: Vec<RemoteLicenseConfig>,
}

impl Default for EcosystemConfig {
    fn default() -> Self {
        Self {
            track_wckey: false,
            def_wckey: None,
            suspend_program: None,
            resume_program: None,
            suspend_time: None,
            resume_timeout: Span::from_secs(60),
            suspend_rate: 60,
            resume_rate: 60,
            burst_buffer_type: None,
            remote_licenses: Vec::new(),
        }
    }
}

/// Capacity snapshot for one burst-buffer pool.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BurstBufferPoolStatus {
    /// Pool identifier.
    pub name: String,
    /// Total configured capacity in GiB.
    pub total_gib: u64,
    /// Capacity currently reserved or fenced by active claims in GiB.
    pub used_gib: u64,
    /// Remaining unallocated capacity in GiB.
    pub free_gib: u64,
}

/// Snapshot rendered by `scontrol show bbstat` and `scontrol show burstbuffer`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BurstBufferStatusView {
    /// Active burst-buffer plugin type, if configured.
    pub plugin_type: Option<String>,
    /// Per-pool capacity summary sorted by pool name.
    pub pools: Vec<BurstBufferPoolStatus>,
    /// Active and fenced per-job claims sorted by job id.
    pub claims: Vec<BbClaim>,
}

/// Power-save snapshot for one tracked node.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PowerNodeStatus {
    /// Node index.
    pub node: NodeIdx,
    /// Configured node name.
    pub name: String,
    /// Current power state.
    pub state: PowerState,
    /// Active run count blocking suspension.
    pub active_runs: u32,
    /// Seconds the node has been continuously idle, if currently idle.
    pub idle_secs: Option<i64>,
    /// Last power transition fault (for example, resume timeout), if any.
    pub fault: Option<String>,
}

/// Snapshot rendered by `scontrol show power`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PowerSaveStatusView {
    /// Configured idle threshold before suspension (`None` when disabled).
    pub suspend_time: Option<Span>,
    /// Configured resume completion timeout.
    pub resume_timeout: Span,
    /// Maximum nodes suspended per pass (`0` means unlimited).
    pub suspend_rate: u32,
    /// Maximum nodes resumed per pass (`0` means unlimited).
    pub resume_rate: u32,
    /// Optional suspend program path.
    pub suspend_program: Option<String>,
    /// Optional resume program path.
    pub resume_program: Option<String>,
    /// Tracked nodes sorted by node index.
    pub nodes: Vec<PowerNodeStatus>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct PowerNodeMeta {
    name: String,
    active_runs: u32,
    idle_since: Option<Time>,
    resume_started_at: Option<Time>,
    fault: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct LastGoodRemote {
    server: String,
    quota: u32,
    connected: bool,
    last_sync: Time,
}

/// Unified zero-I/O state machine coordinating WCKeys, power saving, burst buffers,
/// remote licenses, and dynamic node membership.
#[derive(Clone, Debug)]
pub struct EcosystemCoordinator {
    track_wckey: bool,
    def_wckey: Option<String>,
    wckeys: WckeyBook,
    wckey_members: BTreeSet<WckeyId>,
    job_wckeys: BTreeMap<JobId, (String, String)>,
    power: PowerSaveBook,
    power_nodes: BTreeMap<NodeIdx, PowerNodeMeta>,
    suspend_time: Option<Span>,
    resume_timeout: Span,
    suspend_rate: u32,
    resume_rate: u32,
    suspend_program: Option<String>,
    resume_program: Option<String>,
    burst_buffer_type: Option<String>,
    burst_buffers: BurstBufferBook,
    bb_pools: BTreeMap<String, u64>,
    bb_jobs: BTreeSet<JobId>,
    remote_licenses: RemoteLicenseBook,
    remote_pools: BTreeMap<String, LastGoodRemote>,
    static_nodes: Vec<String>,
    dynamic_nodes: Vec<DynamicNodeRecord>,
}

impl Default for EcosystemCoordinator {
    fn default() -> Self {
        Self::from_config(&EcosystemConfig::default(), Vec::new())
    }
}

fn normalize_ident(raw: &str) -> Result<String, WckeyError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_whitespace) {
        return Err(WckeyError::InvalidName(raw.to_owned()));
    }
    Ok(trimmed.to_ascii_lowercase())
}

impl EcosystemCoordinator {
    /// Construct a coordinator initialized from `config` and static node names.
    ///
    /// Configured remote license pools start disconnected so grants fail closed
    /// until an authoritative remote sync succeeds.
    #[must_use]
    pub fn from_config(config: &EcosystemConfig, static_nodes: Vec<String>) -> Self {
        let suspend_span = config.suspend_time.unwrap_or(Span(0));
        let mut remote_licenses = RemoteLicenseBook::default();
        let mut remote_pools = BTreeMap::new();
        for lic in &config.remote_licenses {
            remote_licenses.sync_pool(&lic.name, &lic.server, lic.count, Time(0));
            remote_licenses.mark_disconnected(&lic.name);
            remote_pools.insert(
                lic.name.clone(),
                LastGoodRemote {
                    server: lic.server.clone(),
                    quota: lic.count,
                    connected: false,
                    last_sync: Time(0),
                },
            );
        }
        Self {
            track_wckey: config.track_wckey,
            def_wckey: config.def_wckey.clone(),
            wckeys: WckeyBook::default(),
            wckey_members: BTreeSet::new(),
            job_wckeys: BTreeMap::new(),
            power: PowerSaveBook::new(suspend_span),
            power_nodes: BTreeMap::new(),
            suspend_time: config.suspend_time,
            resume_timeout: config.resume_timeout,
            suspend_rate: config.suspend_rate,
            resume_rate: config.resume_rate,
            suspend_program: config.suspend_program.clone(),
            resume_program: config.resume_program.clone(),
            burst_buffer_type: config.burst_buffer_type.clone(),
            burst_buffers: BurstBufferBook::default(),
            bb_pools: BTreeMap::new(),
            bb_jobs: BTreeSet::new(),
            remote_licenses,
            remote_pools,
            static_nodes,
            dynamic_nodes: Vec::new(),
        }
    }

    // --- WCKey accounting --------------------------------------------------------------

    /// Register `(user, key)` and optionally set it as `user`'s default WCKey.
    ///
    /// # Errors
    ///
    /// Returns [`WckeyError::InvalidName`] if `user` or `key` is empty or contains whitespace.
    pub fn track_wckey(
        &mut self,
        user: &str,
        key: &str,
        make_default: bool,
    ) -> Result<WckeyId, WckeyError> {
        let id = self.wckeys.add(user, key, make_default)?;
        self.wckey_members.insert(id.clone());
        Ok(id)
    }

    /// Return the effective default WCKey for `user`, falling back to `DefWCKey`.
    #[must_use]
    pub fn default_wckey(&self, user: &str) -> Option<String> {
        self.wckeys
            .resolve(user, None)
            .or_else(|| self.def_wckey.clone())
    }

    /// Admit `job` under `requested` WCKey or the user's/cluster's default when tracking is on.
    ///
    /// # Errors
    ///
    /// Returns [`WckeyError::InvalidName`] if identifiers are malformed or
    /// [`WckeyError::NotFound`] if tracking is enabled and no valid registered key applies.
    pub fn admit_job_wckey(
        &mut self,
        job: JobId,
        user: &str,
        requested: Option<&str>,
    ) -> Result<Option<String>, WckeyError> {
        if !self.track_wckey {
            return Ok(None);
        }
        let user_n = normalize_ident(user)?;
        let resolved = match requested {
            Some(req) => {
                let req_n = normalize_ident(req)?;
                self.wckeys.resolve(&user_n, Some(&req_n)).ok_or_else(|| {
                    WckeyError::NotFound(WckeyId {
                        user: user_n.clone(),
                        name: req_n,
                    })
                })?
            }
            None => {
                if let Some(key) = self.wckeys.resolve(&user_n, None) {
                    key
                } else if let Some(def) = self.def_wckey.clone() {
                    let id = self.wckeys.add(&user_n, &def, true)?;
                    self.wckey_members.insert(id.clone());
                    id.name
                } else {
                    return Err(WckeyError::NotFound(WckeyId {
                        user: user_n,
                        name: String::new(),
                    }));
                }
            }
        };
        if self.job_wckeys.len() < MAX_TRACKED_JOBS || self.job_wckeys.contains_key(&job) {
            self.job_wckeys.insert(job, (user_n, resolved.clone()));
        }
        Ok(Some(resolved))
    }

    /// Charge `cpu_secs` for a completed `job` to its admitted WCKey, if any.
    ///
    /// # Errors
    ///
    /// Returns [`WckeyError`] if charging the underlying [`WckeyBook`] fails.
    pub fn accrue_completed_job(
        &mut self,
        job: JobId,
        cpu_secs: u128,
    ) -> Result<Option<(String, String)>, WckeyError> {
        let Some((user, key)) = self.job_wckeys.remove(&job) else {
            return Ok(None);
        };
        self.wckeys.charge(&user, &key, cpu_secs)?;
        Ok(Some((user, key)))
    }

    /// Read-only access to the underlying [`WckeyBook`] for reporting.
    #[must_use]
    pub const fn wckeys(&self) -> &WckeyBook {
        &self.wckeys
    }

    /// All registered `(user, wckey)` identities tracked by this coordinator.
    #[must_use]
    pub fn wckey_members(&self) -> Vec<WckeyId> {
        let cap = self.wckey_members.len().min(MAX_STATUS_ENTRIES);
        let mut out = Vec::with_capacity(cap);
        out.extend(self.wckey_members.iter().cloned());
        out
    }

    // --- Power saving ------------------------------------------------------------------

    /// Register a cluster node for power-save tracking.
    pub fn register_power_node(&mut self, node: NodeIdx, name: impl Into<String>, now: Time) {
        self.power.set_runs(node, 0, now);
        self.power_nodes.insert(
            node,
            PowerNodeMeta {
                name: name.into(),
                active_runs: 0,
                idle_since: Some(now),
                resume_started_at: None,
                fault: None,
            },
        );
    }

    /// Update active run count for `node` at timestamp `now`.
    pub fn set_node_runs(&mut self, node: NodeIdx, active_runs: u32, now: Time) {
        self.power.set_runs(node, active_runs, now);
        let entry = self
            .power_nodes
            .entry(node)
            .or_insert_with(|| PowerNodeMeta {
                name: format!("node{}", node.0),
                active_runs,
                idle_since: None,
                resume_started_at: None,
                fault: None,
            });
        entry.active_runs = active_runs;
        if active_runs == 0 {
            entry.idle_since.get_or_insert(now);
        } else {
            entry.idle_since = None;
        }
    }

    /// Select idle nodes eligible to suspend at `now`, respecting `suspend_rate`.
    pub fn select_idle_to_suspend(&mut self, now: Time) -> Vec<NodeIdx> {
        if self
            .suspend_time
            .is_none_or(|s| s.0 <= 0 || s.is_unlimited())
        {
            return Vec::new();
        }
        let limit = if self.suspend_rate == 0 {
            usize::MAX
        } else {
            self.suspend_rate as usize
        };
        let candidates: Vec<NodeIdx> = self.power_nodes.keys().copied().collect();
        let mut selected = Vec::with_capacity(candidates.len().min(limit).min(MAX_STATUS_ENTRIES));
        for node in candidates {
            if selected.len() >= limit {
                break;
            }
            if self.power.begin_suspend(node, now) {
                selected.push(node);
            }
        }
        selected
    }

    /// Record completion of a suspend hook for `node`.
    pub fn complete_suspend(&mut self, node: NodeIdx, ok: bool) {
        self.power.finish_suspend(node, ok);
        if let Some(meta) = self.power_nodes.get_mut(&node) {
            if ok {
                meta.fault = None;
            } else {
                meta.fault = Some("suspend hook failed".to_owned());
            }
        }
    }

    /// Trigger wake-on-demand for suspended nodes required by queued jobs.
    pub fn wake_for_job(&mut self, nodes: &[NodeIdx], now: Time) -> Vec<NodeIdx> {
        let limit = if self.resume_rate == 0 {
            usize::MAX
        } else {
            self.resume_rate as usize
        };
        let mut woken = Vec::with_capacity(nodes.len().min(limit).min(MAX_STATUS_ENTRIES));
        for &node in nodes {
            if woken.len() >= limit {
                break;
            }
            if self.power.begin_resume(node) {
                if let Some(meta) = self.power_nodes.get_mut(&node) {
                    meta.resume_started_at = Some(now);
                    meta.fault = None;
                }
                woken.push(node);
            }
        }
        woken
    }

    /// Record completion of a resume hook for `node`.
    pub fn complete_resume(&mut self, node: NodeIdx, ok: bool, now: Time) {
        self.power.finish_resume(node, ok, now);
        if let Some(meta) = self.power_nodes.get_mut(&node) {
            meta.resume_started_at = None;
            if ok {
                meta.fault = None;
                if meta.active_runs == 0 {
                    meta.idle_since = Some(now);
                }
            } else {
                meta.fault = Some("resume hook failed".to_owned());
            }
        }
    }

    /// Transition any resuming nodes past `resume_timeout` back to `Suspended` with a fault.
    pub fn handle_resume_timeouts(&mut self, now: Time) -> Vec<NodeIdx> {
        if self.resume_timeout.0 <= 0 {
            return Vec::new();
        }
        let timed_out: Vec<NodeIdx> = self
            .power_nodes
            .iter()
            .filter_map(|(&node, meta)| {
                let started = meta.resume_started_at?;
                let elapsed = now.0.saturating_sub(started.0);
                (self.power.state(node) == PowerState::Resuming && elapsed >= self.resume_timeout.0)
                    .then_some(node)
            })
            .collect();
        for &node in &timed_out {
            self.power.finish_resume(node, false, now);
            if let Some(meta) = self.power_nodes.get_mut(&node) {
                meta.resume_started_at = None;
                meta.fault = Some("ResumeTimeout exceeded".to_owned());
            }
        }
        timed_out
    }

    /// Current power state of `node`.
    #[must_use]
    pub fn power_state(&self, node: NodeIdx) -> PowerState {
        self.power.state(node)
    }

    /// Build a snapshot suitable for `scontrol show power`.
    #[must_use]
    pub fn power_save_status(&self, now: Time) -> PowerSaveStatusView {
        let cap = self.power_nodes.len().min(MAX_STATUS_ENTRIES);
        let mut nodes = Vec::with_capacity(cap);
        for (&node, meta) in &self.power_nodes {
            let idle_secs = meta
                .idle_since
                .map(|since| now.0.saturating_sub(since.0) / 1000);
            nodes.push(PowerNodeStatus {
                node,
                name: meta.name.clone(),
                state: self.power.state(node),
                active_runs: meta.active_runs,
                idle_secs,
                fault: meta.fault.clone(),
            });
        }
        PowerSaveStatusView {
            suspend_time: self.suspend_time,
            resume_timeout: self.resume_timeout,
            suspend_rate: self.suspend_rate,
            resume_rate: self.resume_rate,
            suspend_program: self.suspend_program.clone(),
            resume_program: self.resume_program.clone(),
            nodes,
        }
    }

    // --- Burst buffers -----------------------------------------------------------------

    /// Configure total capacity (in GiB) for a burst-buffer pool.
    pub fn configure_bb_pool(&mut self, name: impl Into<String>, total_gib: u64) {
        let name = name.into();
        self.burst_buffers.set_pool(name.clone(), total_gib);
        self.bb_pools.insert(name, total_gib);
    }

    /// Free capacity remaining in `pool`.
    #[must_use]
    pub fn bb_free_gib(&self, pool: &str) -> u64 {
        self.burst_buffers.free_gib(pool)
    }

    /// Reserve `gib` from `pool` for `job`.
    ///
    /// # Errors
    ///
    /// Returns [`BbError`] if `job` already holds a claim or `pool` lacks free capacity.
    pub fn bb_reserve(&mut self, job: JobId, pool: &str, gib: u64) -> Result<(), BbError> {
        self.burst_buffers.reserve(job, pool, gib)?;
        self.bb_jobs.insert(job);
        Ok(())
    }

    /// Advance `job`'s burst buffer from `Reserved` to `StagingIn`.
    ///
    /// # Errors
    ///
    /// Returns [`BbError`] if `job` has no claim or is not in [`BbPhase::Reserved`].
    pub fn bb_begin_stage_in(&mut self, job: JobId) -> Result<(), BbError> {
        self.burst_buffers.begin_stage_in(job)
    }

    /// Complete stage-in (`ok = true -> Ready`, `ok = false -> StageInFailed`).
    ///
    /// # Errors
    ///
    /// Returns [`BbError`] if `job` has no claim or is not in [`BbPhase::StagingIn`].
    pub fn bb_finish_stage_in(&mut self, job: JobId, ok: bool) -> Result<(), BbError> {
        self.burst_buffers.finish_stage_in(job, ok)
    }

    /// Advance `job`'s burst buffer from `Ready` to `StagingOut`.
    ///
    /// # Errors
    ///
    /// Returns [`BbError`] if `job` has no claim or is not in [`BbPhase::Ready`].
    pub fn bb_begin_stage_out(&mut self, job: JobId) -> Result<(), BbError> {
        self.burst_buffers.begin_stage_out(job)
    }

    /// Complete stage-out (`ok = false` fences teardown in [`BbPhase::StageOutFailed`]).
    ///
    /// # Errors
    ///
    /// Returns [`BbError`] if `job` has no claim or is not in [`BbPhase::StagingOut`].
    pub fn bb_finish_stage_out(&mut self, job: JobId, ok: bool) -> Result<(), BbError> {
        self.burst_buffers.finish_stage_out(job, ok)?;
        if ok {
            self.bb_jobs.remove(&job);
        }
        Ok(())
    }

    /// Tear down `job`'s burst-buffer claim; fences [`BbPhase::StageOutFailed`] unless `force`.
    ///
    /// # Errors
    ///
    /// Returns [`BbError`] if `job` has no claim or teardown is fenced without `force`.
    pub fn bb_teardown(&mut self, job: JobId, force: bool) -> Result<(), BbError> {
        self.burst_buffers.teardown(job, force)?;
        self.bb_jobs.remove(&job);
        Ok(())
    }

    /// Inspect `job`'s current burst-buffer claim, if active or fenced.
    #[must_use]
    pub fn bb_claim(&self, job: JobId) -> Option<&BbClaim> {
        self.burst_buffers.claim(job)
    }

    /// Build a snapshot suitable for `scontrol show bbstat` / `show burstbuffer`.
    #[must_use]
    pub fn burst_buffer_status(&self) -> BurstBufferStatusView {
        let mut pools = Vec::with_capacity(self.bb_pools.len().min(MAX_STATUS_ENTRIES));
        for (name, &total_gib) in &self.bb_pools {
            let free_gib = self.burst_buffers.free_gib(name);
            let used_gib = total_gib.saturating_sub(free_gib);
            pools.push(BurstBufferPoolStatus {
                name: name.clone(),
                total_gib,
                used_gib,
                free_gib,
            });
        }
        let mut claims = Vec::with_capacity(self.bb_jobs.len().min(MAX_STATUS_ENTRIES));
        for &job in &self.bb_jobs {
            if let Some(claim) = self.burst_buffers.claim(job) {
                claims.push(claim.clone());
            }
        }
        BurstBufferStatusView {
            plugin_type: self.burst_buffer_type.clone(),
            pools,
            claims,
        }
    }

    // --- Remote licenses ---------------------------------------------------------------

    /// Update a remote license pool quota after a successful sync.
    pub fn sync_remote_license(&mut self, name: &str, server: &str, quota: u32, now: Time) {
        self.remote_licenses.sync_pool(name, server, quota, now);
        self.remote_pools.insert(
            name.to_owned(),
            LastGoodRemote {
                server: server.to_owned(),
                quota,
                connected: true,
                last_sync: now,
            },
        );
    }

    /// Reconcile remote license usage reported by peer clusters and return this cluster's
    /// remaining available tokens.
    pub fn reconcile_remote_usage(
        &mut self,
        name: &str,
        server: &str,
        remote_total: u32,
        remote_used_elsewhere: u32,
        now: Time,
    ) -> u32 {
        let cluster_share = remote_total.saturating_sub(remote_used_elsewhere);
        self.sync_remote_license(name, server, cluster_share, now);
        self.remote_licenses.available(name)
    }

    /// Mark a remote license pool unreachable, failing closed while keeping `last_good` metadata.
    pub fn mark_remote_license_unreachable(&mut self, name: &str) {
        self.remote_licenses.mark_disconnected(name);
        if let Some(pool) = self.remote_pools.get_mut(name) {
            pool.connected = false;
        }
    }

    /// Free tokens available for new remote license grants (`0` when disconnected).
    #[must_use]
    pub fn remote_license_available(&self, name: &str) -> u32 {
        self.remote_licenses.available(name)
    }

    /// Tokens currently leased locally for `name` (preserved even while disconnected).
    #[must_use]
    pub fn remote_license_leased(&self, name: &str) -> u32 {
        self.remote_licenses.leased(name)
    }

    /// Attempt to acquire `count` remote license tokens for `job` until `expires_at`.
    pub fn admit_remote_license(
        &mut self,
        job: JobId,
        name: &str,
        count: u32,
        expires_at: Time,
    ) -> bool {
        self.remote_licenses.acquire(job, name, count, expires_at)
    }

    /// Release remote license tokens held by `job` for `name`.
    pub fn release_remote_license(&mut self, job: JobId, name: &str) -> u32 {
        self.remote_licenses.release(job, name)
    }

    /// Expire remote license leases due at or before `now`.
    pub fn reconcile_remote_licenses(&mut self, now: Time) -> Vec<(JobId, String, u32)> {
        self.remote_licenses.expire_at(now)
    }

    /// Last-known snapshot of one remote license pool.
    #[must_use]
    pub fn remote_license_status(&self, name: &str) -> Option<RemotePool> {
        let meta = self.remote_pools.get(name)?;
        Some(RemotePool {
            server: meta.server.clone(),
            quota: meta.quota,
            leased: self.remote_licenses.leased(name),
            connected: meta.connected,
            last_sync: meta.last_sync,
        })
    }

    // --- Dynamic nodes -----------------------------------------------------------------

    /// Register a dynamic node in `Joining` state.
    ///
    /// # Errors
    ///
    /// Returns [`DynamicNodeError`] if the name is empty, shadows a static node,
    /// or collides with a non-evicted dynamic node.
    pub fn join_dynamic_node(
        &mut self,
        name: impl Into<String>,
        partitions: Vec<String>,
        cpus: u32,
        mem_mb: u64,
        at: Time,
    ) -> Result<(), DynamicNodeError> {
        dynamic_nodes::apply(
            &mut self.dynamic_nodes,
            &self.static_nodes,
            &DynamicNodeEvent::Join {
                name: name.into(),
                partitions,
                cpus,
                mem_mb,
                at,
            },
        )
    }

    /// Promote a `Joining` dynamic node to `Active`.
    ///
    /// # Errors
    ///
    /// Returns [`DynamicNodeError`] if the node is unknown or not in `Joining` state.
    pub fn activate_dynamic_node(&mut self, name: &str) -> Result<(), DynamicNodeError> {
        dynamic_nodes::apply(
            &mut self.dynamic_nodes,
            &self.static_nodes,
            &DynamicNodeEvent::Activate {
                name: name.to_owned(),
            },
        )
    }

    /// Drain an active or joining dynamic node so it accepts no new jobs.
    ///
    /// # Errors
    ///
    /// Returns [`DynamicNodeError`] if the node is unknown or cannot transition to `Draining`.
    pub fn drain_dynamic_node(&mut self, name: &str) -> Result<(), DynamicNodeError> {
        dynamic_nodes::apply(
            &mut self.dynamic_nodes,
            &self.static_nodes,
            &DynamicNodeEvent::Drain {
                name: name.to_owned(),
            },
        )
    }

    /// Update the active job count tracked on a dynamic node.
    ///
    /// # Errors
    ///
    /// Returns [`DynamicNodeError`] if the node is unknown or already evicted.
    pub fn set_dynamic_node_jobs(
        &mut self,
        name: &str,
        active_jobs: u32,
    ) -> Result<(), DynamicNodeError> {
        dynamic_nodes::apply(
            &mut self.dynamic_nodes,
            &self.static_nodes,
            &DynamicNodeEvent::SetActiveRuns {
                name: name.to_owned(),
                runs: active_jobs,
            },
        )
    }

    /// Safely remove (evict) a draining dynamic node only when `active_runs == 0`.
    ///
    /// # Errors
    ///
    /// Returns [`DynamicNodeError`] if the node is unknown, not draining, or still busy.
    pub fn remove_dynamic_node(&mut self, name: &str) -> Result<(), DynamicNodeError> {
        dynamic_nodes::apply(
            &mut self.dynamic_nodes,
            &self.static_nodes,
            &DynamicNodeEvent::Evict {
                name: name.to_owned(),
            },
        )
    }

    /// All dynamic node records known to the coordinator.
    #[must_use]
    pub fn dynamic_nodes(&self) -> &[DynamicNodeRecord] {
        &self.dynamic_nodes
    }

    /// Look up one dynamic node by name.
    #[must_use]
    pub fn dynamic_node(&self, name: &str) -> Option<&DynamicNodeRecord> {
        self.dynamic_nodes.iter().find(|r| r.name == name)
    }

    /// Returns `true` if `name` is an active dynamic node.
    #[must_use]
    pub fn is_dynamic_node_active(&self, name: &str) -> bool {
        self.dynamic_node(name)
            .is_some_and(|r| r.state == DynamicNodeState::Active)
    }

    /// Configured burst-buffer phase helper exported for callers inspecting claims.
    #[must_use]
    pub const fn bb_is_fenced(phase: BbPhase) -> bool {
        matches!(phase, BbPhase::StageInFailed | BbPhase::StageOutFailed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wckey_admission_accrual_and_unknown_rejection() -> Result<(), WckeyError> {
        let cfg = EcosystemConfig {
            track_wckey: true,
            def_wckey: Some("default-proj".to_owned()),
            ..EcosystemConfig::default()
        };
        let mut eco = EcosystemCoordinator::from_config(&cfg, vec!["n0".to_owned()]);
        eco.track_wckey("alice", "Train-A", true)?;
        assert_eq!(eco.default_wckey("alice").as_deref(), Some("train-a"));
        assert_eq!(
            eco.admit_job_wckey(JobId(1), "alice", None)?.as_deref(),
            Some("train-a")
        );
        assert_eq!(
            eco.admit_job_wckey(JobId(2), "bob", None)?.as_deref(),
            Some("default-proj")
        );
        assert!(matches!(
            eco.admit_job_wckey(JobId(3), "alice", Some("missing")),
            Err(WckeyError::NotFound(_))
        ));
        assert_eq!(
            eco.accrue_completed_job(JobId(1), 1800)?,
            Some(("alice".to_owned(), "train-a".to_owned()))
        );
        assert_eq!(eco.wckeys().usage("alice", "train-a").cpu_secs, 1800);
        assert_eq!(eco.accrue_completed_job(JobId(1), 1800)?, None);
        assert_eq!(eco.wckey_members().len(), 2);
        Ok(())
    }

    #[test]
    fn power_save_rates_wake_and_resume_timeout() {
        let cfg = EcosystemConfig {
            suspend_time: Some(Span::from_secs(60)),
            resume_timeout: Span::from_secs(30),
            suspend_rate: 1,
            resume_rate: 1,
            suspend_program: Some("/usr/sbin/suspend.sh".to_owned()),
            resume_program: Some("/usr/sbin/resume.sh".to_owned()),
            ..EcosystemConfig::default()
        };
        let mut eco = EcosystemCoordinator::from_config(&cfg, Vec::new());
        eco.register_power_node(NodeIdx(0), "n0", Time::from_secs(0));
        eco.register_power_node(NodeIdx(1), "n1", Time::from_secs(0));
        eco.register_power_node(NodeIdx(2), "n2", Time::from_secs(0));
        eco.set_node_runs(NodeIdx(0), 1, Time::from_secs(10));

        // Only one idle node may suspend per pass because suspend_rate == 1.
        assert_eq!(
            eco.select_idle_to_suspend(Time::from_secs(60)),
            vec![NodeIdx(1)]
        );
        eco.complete_suspend(NodeIdx(1), true);
        assert_eq!(
            eco.select_idle_to_suspend(Time::from_secs(60)),
            vec![NodeIdx(2)]
        );
        eco.complete_suspend(NodeIdx(2), true);

        // Wake respects resume_rate == 1.
        assert_eq!(
            eco.wake_for_job(&[NodeIdx(1), NodeIdx(2)], Time::from_secs(100)),
            vec![NodeIdx(1)]
        );
        // Timeout at t=130 faults node 1 back to Suspended.
        assert_eq!(
            eco.handle_resume_timeouts(Time::from_secs(130)),
            vec![NodeIdx(1)]
        );
        assert_eq!(eco.power_state(NodeIdx(1)), PowerState::Suspended);
        let status = eco.power_save_status(Time::from_secs(130));
        assert_eq!(
            status.nodes[1].fault.as_deref(),
            Some("ResumeTimeout exceeded")
        );
    }

    #[test]
    fn burst_buffer_fences_stage_out_failure_and_releases_on_force() -> Result<(), BbError> {
        let cfg = EcosystemConfig {
            burst_buffer_type: Some("burst_buffer/datawarp".to_owned()),
            ..EcosystemConfig::default()
        };
        let mut eco = EcosystemCoordinator::from_config(&cfg, Vec::new());
        eco.configure_bb_pool("nvme", 100);
        eco.bb_reserve(JobId(9), "nvme", 60)?;
        eco.bb_begin_stage_in(JobId(9))?;
        eco.bb_finish_stage_in(JobId(9), true)?;
        eco.bb_begin_stage_out(JobId(9))?;
        eco.bb_finish_stage_out(JobId(9), false)?;
        assert_eq!(eco.bb_free_gib("nvme"), 40);
        assert!(EcosystemCoordinator::bb_is_fenced(BbPhase::StageOutFailed));
        assert!(matches!(
            eco.bb_teardown(JobId(9), false),
            Err(BbError::InvalidPhase {
                phase: BbPhase::StageOutFailed,
                ..
            })
        ));
        let view = eco.burst_buffer_status();
        assert_eq!(view.pools[0].used_gib, 60);
        assert_eq!(view.claims.len(), 1);
        eco.bb_teardown(JobId(9), true)?;
        assert_eq!(eco.bb_free_gib("nvme"), 100);
        assert_eq!(eco.burst_buffer_status().claims.len(), 0);
        Ok(())
    }

    #[test]
    fn remote_licenses_start_fail_closed_reconcile_and_degrade() {
        let cfg = EcosystemConfig {
            remote_licenses: vec![RemoteLicenseConfig {
                name: "fluent".to_owned(),
                server: "licdb".to_owned(),
                count: 10,
            }],
            ..EcosystemConfig::default()
        };
        let mut eco = EcosystemCoordinator::from_config(&cfg, Vec::new());
        // Starts disconnected (fail-closed).
        assert_eq!(eco.remote_license_available("fluent"), 0);
        assert!(!eco.admit_remote_license(JobId(1), "fluent", 2, Time::from_secs(60)));

        eco.sync_remote_license("fluent", "licdb", 10, Time::from_secs(10));
        assert!(eco.admit_remote_license(JobId(1), "fluent", 4, Time::from_secs(60)));
        assert_eq!(
            eco.reconcile_remote_usage("fluent", "licdb", 10, 3, Time::from_secs(20)),
            3
        );
        eco.mark_remote_license_unreachable("fluent");
        assert_eq!(eco.remote_license_available("fluent"), 0);
        assert_eq!(eco.remote_license_leased("fluent"), 4);
        assert_eq!(
            eco.remote_license_status("fluent").map(|s| (
                s.server,
                s.quota,
                s.connected,
                s.last_sync
            )),
            Some(("licdb".to_owned(), 7, false, Time::from_secs(20)))
        );
        assert_eq!(
            eco.reconcile_remote_licenses(Time::from_secs(60)),
            vec![(JobId(1), "fluent".to_owned(), 4)]
        );
    }

    #[test]
    fn dynamic_nodes_refuse_static_collision_and_busy_removal() -> Result<(), DynamicNodeError> {
        let mut eco = EcosystemCoordinator::from_config(
            &EcosystemConfig::default(),
            vec!["static0".to_owned()],
        );
        assert!(matches!(
            eco.join_dynamic_node("static0", vec!["batch".to_owned()], 8, 16_384, Time(1)),
            Err(DynamicNodeError::InvalidName(_))
        ));
        eco.join_dynamic_node("dyn0", vec!["batch".to_owned()], 8, 16_384, Time(2))?;
        eco.activate_dynamic_node("dyn0")?;
        assert!(eco.is_dynamic_node_active("dyn0"));
        eco.set_dynamic_node_jobs("dyn0", 1)?;
        eco.drain_dynamic_node("dyn0")?;
        assert!(matches!(
            eco.remove_dynamic_node("dyn0"),
            Err(DynamicNodeError::Busy { active_runs: 1, .. })
        ));
        eco.set_dynamic_node_jobs("dyn0", 0)?;
        eco.remove_dynamic_node("dyn0")?;
        assert_eq!(
            eco.dynamic_node("dyn0").map(|r| r.state),
            Some(DynamicNodeState::Evicted)
        );
        Ok(())
    }
}
