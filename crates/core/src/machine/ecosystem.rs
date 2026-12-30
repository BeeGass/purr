// GUARDRAIL-ALLOW(DESIGN-PARSE-DONT-VALIDATE): owner=T16.4.1 reason=boundary validation of user-supplied Slurm wckey, burst-buffer, and license tokens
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

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct PowerNodeMeta {
    name: String,
    active_runs: u32,
    idle_since: Option<Time>,
    resume_started_at: Option<Time>,
    fault: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct LastGoodRemote {
    server: String,
    quota: u32,
    connected: bool,
    last_sync: Time,
}

/// Unified zero-I/O state machine coordinating WCKeys, power saving, burst buffers,
/// remote licenses, and dynamic node membership.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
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

/// Maximum number of recently completed burst-buffer claims retained for status queries.
pub const MAX_RECENT_BB_CLAIMS: usize = 128;

/// Maximum number of completed job ids remembered to prevent double WCKey accrual.
pub const MAX_ACCRUED_WCKEY_JOBS: usize = 65_536;

/// Maximum byte length allowed for `--bb` or `--bbf` directive specifications.
pub const MAX_BB_DIRECTIVE_BYTES: usize = 64 * 1024;

/// Fallback burst-buffer pool name provisioned when no explicit pool is configured.
pub const DEFAULT_BB_POOL_NAME: &str = "default";

/// Fallback burst-buffer pool capacity (in GiB) provisioned when no explicit pool is configured.
pub const DEFAULT_BB_POOL_GIB: u64 = 1024;

/// Named persistent burst-buffer allocation backed by a configured pool.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistentBuffer {
    /// Unique persistent buffer name.
    pub name: String,
    /// Backing burst-buffer pool name.
    pub pool: String,
    /// Reserved capacity in GiB.
    pub gib: u64,
    /// Owning user id.
    pub owner_uid: u32,
}

/// Serializable WCKey membership and cumulative usage row for [`EcosystemView`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WckeyRow {
    /// Owning username (lowercase normalized).
    pub user: String,
    /// WCKey name (lowercase normalized).
    pub name: String,
    /// Whether this key is `user`'s default WCKey.
    pub is_default: bool,
    /// Completed jobs charged to this key.
    pub jobs: u64,
    /// Cumulative allocated CPU-seconds charged to this key.
    pub cpu_secs: u128,
}

/// Parsed burst-buffer directive from `--bb` or `--bbf`.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum BbDirective {
    /// Ephemeral per-job reservation (`capacity=... [pool=...]`).
    JobCapacity {
        /// Optional pool override (`None` selects the default pool).
        pool: Option<String>,
        /// Requested capacity in GiB (non-zero).
        gib: u64,
    },
    /// Create a named persistent buffer (`create_persistent name=... capacity=... [pool=...]`).
    CreatePersistent {
        /// Buffer name.
        name: String,
        /// Optional pool override (`None` selects the default pool).
        pool: Option<String>,
        /// Requested capacity in GiB (non-zero).
        gib: u64,
    },
    /// Destroy a named persistent buffer (`destroy_persistent name=...`).
    DestroyPersistent {
        /// Buffer name.
        name: String,
    },
    /// Reference an existing persistent buffer (`use_persistent name=...`).
    UsePersistent {
        /// Buffer name.
        name: String,
    },
}

/// Error returned by durable ecosystem validation or state application.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum EcosystemError {
    /// WCKey validation or lookup failure.
    Wckey(WckeyError),
    /// Burst-buffer capacity or phase-fencing failure.
    BurstBuffer(BbError),
    /// Malformed identifier or directive.
    InvalidInput(String),
    /// Referenced persistent burst buffer does not exist.
    PersistentNotFound(String),
    /// Persistent burst buffer already exists.
    PersistentExists(String),
    /// Named burst-buffer pool is not configured.
    PoolNotFound(String),
    /// Power-save transition is invalid for the node's current state.
    InvalidPowerTransition {
        /// Node index.
        node: NodeIdx,
        /// Requested action.
        action: &'static str,
    },
    /// Remote license pool or lease failure.
    RemoteLicense(String),
}

impl std::fmt::Display for EcosystemError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Wckey(err) => err.fmt(f),
            Self::BurstBuffer(err) => err.fmt(f),
            Self::InvalidInput(msg) => write!(f, "invalid ecosystem input: {msg}"),
            Self::PersistentNotFound(name) => {
                write!(f, "persistent burst buffer '{name}' not found")
            }
            Self::PersistentExists(name) => {
                write!(f, "persistent burst buffer '{name}' already exists")
            }
            Self::PoolNotFound(pool) => write!(f, "burst buffer pool '{pool}' not configured"),
            Self::InvalidPowerTransition { node, action } => {
                write!(f, "cannot {action} node {node} in its current power state")
            }
            Self::RemoteLicense(msg) => write!(f, "remote license error: {msg}"),
        }
    }
}

impl std::error::Error for EcosystemError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Wckey(err) => Some(err),
            Self::BurstBuffer(err) => Some(err),
            Self::InvalidInput(_)
            | Self::PersistentNotFound(_)
            | Self::PersistentExists(_)
            | Self::PoolNotFound(_)
            | Self::InvalidPowerTransition { .. }
            | Self::RemoteLicense(_) => None,
        }
    }
}

impl From<WckeyError> for EcosystemError {
    fn from(value: WckeyError) -> Self {
        Self::Wckey(value)
    }
}

impl From<BbError> for EcosystemError {
    fn from(value: BbError) -> Self {
        Self::BurstBuffer(value)
    }
}

/// Durable state transition recorded in [`crate::event::Event::Ecosystem`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub enum EcosystemEvent {
    /// Configure or update a burst-buffer pool capacity.
    ConfigureBbPool {
        /// Active burst-buffer plugin type, if any.
        plugin_type: Option<String>,
        /// Pool name.
        name: String,
        /// Total pool capacity in GiB.
        total_gib: u64,
    },
    /// Reserve ephemeral burst-buffer capacity for a job.
    BbReserve {
        /// Owning job.
        job: JobId,
        /// Pool name.
        pool: String,
        /// Capacity in GiB.
        gib: u64,
    },
    /// Transition a job's burst-buffer claim from `Reserved` to `StagingIn`.
    BbBeginStageIn {
        /// Owning job.
        job: JobId,
    },
    /// Finish stage-in for a job's burst-buffer claim.
    BbFinishStageIn {
        /// Owning job.
        job: JobId,
        /// Whether stage-in succeeded.
        ok: bool,
    },
    /// Transition a job's burst-buffer claim from `Ready` to `StagingOut`.
    BbBeginStageOut {
        /// Owning job.
        job: JobId,
    },
    /// Finish stage-out for a job's burst-buffer claim.
    BbFinishStageOut {
        /// Owning job.
        job: JobId,
        /// Whether stage-out succeeded.
        ok: bool,
    },
    /// Tear down a job's burst-buffer claim (`force` overrides `StageOutFailed`).
    BbTeardown {
        /// Owning job.
        job: JobId,
        /// Force teardown of a fenced `StageOutFailed` claim.
        force: bool,
    },
    /// Create a named persistent burst buffer backed by a pool.
    BbCreatePersistent {
        /// Persistent buffer name.
        name: String,
        /// Backing pool name.
        pool: String,
        /// Capacity in GiB.
        gib: u64,
        /// Owning user id.
        owner_uid: u32,
    },
    /// Destroy an existing persistent burst buffer.
    BbDestroyPersistent {
        /// Persistent buffer name.
        name: String,
    },
    /// Configure cluster WCKey tracking defaults.
    WckeyConfigure {
        /// Whether strict WCKey tracking is enabled.
        track_wckey: bool,
        /// Optional cluster default WCKey.
        def_wckey: Option<String>,
    },
    /// Register a `(user, key)` WCKey membership.
    WckeyRegister {
        /// Username.
        user: String,
        /// WCKey name.
        key: String,
        /// Whether to set as the user's default key.
        make_default: bool,
    },
    /// Admit a job under a WCKey (auto-registering when `track_wckey` is `false`).
    WckeyAdmit {
        /// Job identifier.
        job: JobId,
        /// Username.
        user: String,
        /// Requested WCKey name.
        key: Option<String>,
    },
    /// Charge completed job CPU-seconds to its admitted WCKey.
    WckeyAccrue {
        /// Completed job identifier.
        job: JobId,
        /// Allocated CPU-seconds to charge.
        cpu_secs: u128,
    },
    /// Directly register (if needed) and charge CPU-seconds for a completed job.
    WckeyChargeDirect {
        /// Completed job identifier.
        job: JobId,
        /// Username.
        user: String,
        /// WCKey name.
        key: String,
        /// Allocated CPU-seconds to charge.
        cpu_secs: u128,
    },
    /// Configure power-saving parameters.
    PowerConfigure {
        /// Idle duration before suspending (`None` disables suspension).
        suspend_time: Option<Span>,
        /// Timeout for a resuming node before faulting back to `Suspended`.
        resume_timeout: Span,
        /// Max nodes initiated for suspend per pass (`0` means unlimited).
        suspend_rate: u32,
        /// Max nodes initiated for resume per pass (`0` means unlimited).
        resume_rate: u32,
        /// Optional suspend program path.
        suspend_program: Option<String>,
        /// Optional resume program path.
        resume_program: Option<String>,
    },
    /// Register a node in power-save tracking.
    PowerRegisterNode {
        /// Node index.
        node: NodeIdx,
        /// Node name.
        name: String,
        /// Registration timestamp.
        at: Time,
    },
    /// Update active run count on a node.
    PowerSetRuns {
        /// Node index.
        node: NodeIdx,
        /// Active run count.
        active_runs: u32,
        /// Transition timestamp.
        at: Time,
    },
    /// Initiate node suspension.
    PowerBeginSuspend {
        /// Node index.
        node: NodeIdx,
        /// Transition timestamp.
        at: Time,
    },
    /// Record completion of a node suspend hook.
    PowerFinishSuspend {
        /// Node index.
        node: NodeIdx,
        /// Whether suspension succeeded.
        ok: bool,
    },
    /// Initiate node resume.
    PowerBeginResume {
        /// Node index.
        node: NodeIdx,
        /// Transition timestamp.
        at: Time,
    },
    /// Record completion of a node resume hook.
    PowerFinishResume {
        /// Node index.
        node: NodeIdx,
        /// Whether resume succeeded.
        ok: bool,
        /// Transition timestamp.
        at: Time,
    },
    /// Transition a timed-out resuming node back to `Suspended`.
    PowerResumeTimeout {
        /// Node index.
        node: NodeIdx,
        /// Timestamp when timeout fired.
        at: Time,
    },
    /// Sync a remote license pool quota from an authoritative server.
    RemoteLicenseSync {
        /// License resource name.
        name: String,
        /// Remote server endpoint.
        server: String,
        /// Quota granted to this cluster.
        quota: u32,
        /// Sync timestamp.
        at: Time,
    },
    /// Mark a remote license pool disconnected (fail closed on new grants).
    RemoteLicenseDisconnect {
        /// License resource name.
        name: String,
        /// Optional server endpoint metadata when seeding an unknown pool.
        server: Option<String>,
        /// Optional configured quota metadata when seeding an unknown pool.
        quota: Option<u32>,
    },
    /// Acquire remote license tokens for a job.
    RemoteLicenseAcquire {
        /// Owning job.
        job: JobId,
        /// License pool name.
        name: String,
        /// Token count.
        count: u32,
        /// Lease expiration time.
        expires_at: Time,
    },
    /// Release remote license tokens held by a job.
    RemoteLicenseRelease {
        /// Owning job.
        job: JobId,
        /// License pool name.
        name: String,
    },
}

/// Read-only projection of live durable [`EcosystemState`] served via [`crate::view::Query::Ecosystem`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EcosystemView {
    /// Whether strict WCKey tracking is enabled.
    pub track_wckey: bool,
    /// Optional cluster default WCKey.
    pub def_wckey: Option<String>,
    /// Registered WCKey memberships and cumulative usage rows.
    pub wckeys: Vec<WckeyRow>,
    /// Job ids whose CPU-seconds have already been accrued in `wckeys`.
    pub accrued_wckey_jobs: Vec<JobId>,
    /// Active burst-buffer pools and live claims.
    pub burst_buffers: BurstBufferStatusView,
    /// Named persistent burst buffers sorted by name.
    pub persistent_buffers: Vec<PersistentBuffer>,
    /// Recently completed burst-buffer claims (bounded, newest last).
    pub recent_bb: Vec<BbClaim>,
    /// Live power-save configuration and node power states.
    pub power_save: PowerSaveStatusView,
    /// Known remote license pools sorted by pool name.
    pub remote_licenses: Vec<(String, RemotePool)>,
}

/// Durable Format-7 WAL-backed ecosystem state embedded in [`crate::state::State`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EcosystemState {
    track_wckey: bool,
    def_wckey: Option<String>,
    wckeys: WckeyBook,
    wckey_members: BTreeSet<WckeyId>,
    job_wckeys: BTreeMap<JobId, (String, String)>,
    accrued_wckey_jobs: BTreeSet<JobId>,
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
    persistent_buffers: BTreeMap<String, PersistentBuffer>,
    recent_bb: Vec<BbClaim>,
    remote_licenses: RemoteLicenseBook,
    remote_pools: BTreeMap<String, LastGoodRemote>,
    remote_leases: BTreeSet<(JobId, String)>,
}

impl Default for EcosystemState {
    fn default() -> Self {
        Self {
            track_wckey: false,
            def_wckey: None,
            wckeys: WckeyBook::default(),
            wckey_members: BTreeSet::new(),
            job_wckeys: BTreeMap::new(),
            accrued_wckey_jobs: BTreeSet::new(),
            power: PowerSaveBook::new(Span(0)),
            power_nodes: BTreeMap::new(),
            suspend_time: None,
            resume_timeout: Span::from_secs(60),
            suspend_rate: 60,
            resume_rate: 60,
            suspend_program: None,
            resume_program: None,
            burst_buffer_type: None,
            burst_buffers: BurstBufferBook::default(),
            bb_pools: BTreeMap::new(),
            bb_jobs: BTreeSet::new(),
            persistent_buffers: BTreeMap::new(),
            recent_bb: Vec::new(),
            remote_licenses: RemoteLicenseBook::default(),
            remote_pools: BTreeMap::new(),
            remote_leases: BTreeSet::new(),
        }
    }
}

fn validate_token(raw: &str, label: &str) -> Result<String, EcosystemError> {
    if raw.contains('\0') {
        return Err(EcosystemError::InvalidInput(format!(
            "{label} contains NUL byte"
        )));
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_whitespace) {
        return Err(EcosystemError::InvalidInput(format!(
            "{label} '{trimmed}' must be non-empty without whitespace"
        )));
    }
    Ok(trimmed.to_owned())
}

fn validate_wckey_ident(raw: &str) -> Result<String, EcosystemError> {
    if raw.contains('\0') {
        return Err(EcosystemError::Wckey(WckeyError::InvalidName(
            raw.to_owned(),
        )));
    }
    Ok(normalize_ident(raw)?)
}

fn parse_capacity_gib(raw: &str) -> Result<u64, EcosystemError> {
    let text = raw.trim();
    if text.is_empty() {
        return Err(EcosystemError::InvalidInput(
            "burst-buffer capacity is empty".to_owned(),
        ));
    }
    let split = text
        .find(|ch: char| !ch.is_ascii_digit())
        .unwrap_or(text.len());
    let (digits, unit) = text.split_at(split);
    let value: u64 = digits
        .parse()
        .map_err(|_| EcosystemError::InvalidInput(format!("invalid capacity '{raw}'")))?;
    if value == 0 {
        return Err(EcosystemError::InvalidInput(
            "burst-buffer capacity must be greater than zero".to_owned(),
        ));
    }
    let gib = match unit.trim().to_ascii_lowercase().as_str() {
        "" | "g" | "gb" | "gib" => value,
        "m" | "mb" | "mib" => value.div_ceil(1024),
        "t" | "tb" | "tib" => value
            .checked_mul(1024)
            .ok_or_else(|| EcosystemError::InvalidInput(format!("capacity overflow '{raw}'")))?,
        other => {
            return Err(EcosystemError::InvalidInput(format!(
                "unsupported capacity unit '{other}' in '{raw}'"
            )));
        }
    };
    Ok(gib.max(1))
}

/// Parse `--bb` or `--bbf` directive text into validated [`BbDirective`] items.
///
/// Accepts single-line directives (`capacity=4G`, `create_persistent name=p capacity=8G`,
/// `destroy_persistent name=p`, `use_persistent name=p`) as well as multi-line `#DW` / `#BB`
/// batch-script directives.
///
/// # Errors
///
/// Returns [`EcosystemError::InvalidInput`] if the input exceeds [`MAX_BB_DIRECTIVE_BYTES`],
/// contains a NUL byte, has an unknown directive, or specifies an invalid capacity or name.
pub fn parse_bb_directives(raw: &str) -> Result<Vec<BbDirective>, EcosystemError> {
    if raw.len() > MAX_BB_DIRECTIVE_BYTES {
        return Err(EcosystemError::InvalidInput(format!(
            "burst-buffer specification exceeds {MAX_BB_DIRECTIVE_BYTES} bytes"
        )));
    }
    if raw.contains('\0') {
        return Err(EcosystemError::InvalidInput(
            "burst-buffer specification contains NUL byte".to_owned(),
        ));
    }
    let mut out = Vec::new();
    for line in raw.lines() {
        let mut trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(rest) = trimmed
            .strip_prefix("#DW")
            .or_else(|| trimmed.strip_prefix("#BB"))
        {
            trimmed = rest.trim();
        } else if trimmed.starts_with('#') {
            continue;
        }
        if trimmed.is_empty() {
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("jobdw")
            && (rest.is_empty() || rest.starts_with(char::is_whitespace))
        {
            trimmed = rest.trim();
        }
        let mut tokens = trimmed.split_whitespace();
        let Some(first) = tokens.next() else {
            continue;
        };
        match first {
            "create_persistent" => {
                let mut name = None;
                let mut pool = None;
                let mut gib = None;
                for tok in tokens {
                    if let Some(v) = tok.strip_prefix("name=") {
                        name = Some(validate_token(v, "persistent buffer name")?);
                    } else if let Some(v) = tok.strip_prefix("pool=") {
                        pool = Some(validate_token(v, "burst-buffer pool")?);
                    } else if let Some(v) = tok.strip_prefix("capacity=") {
                        gib = Some(parse_capacity_gib(v)?);
                    }
                }
                let name = name.ok_or_else(|| {
                    EcosystemError::InvalidInput("create_persistent requires name=...".to_owned())
                })?;
                let gib = gib.ok_or_else(|| {
                    EcosystemError::InvalidInput(
                        "create_persistent requires capacity=...".to_owned(),
                    )
                })?;
                out.push(BbDirective::CreatePersistent { name, pool, gib });
            }
            "destroy_persistent" => {
                let mut name = None;
                for tok in tokens {
                    if let Some(v) = tok.strip_prefix("name=") {
                        name = Some(validate_token(v, "persistent buffer name")?);
                    }
                }
                let name = name.ok_or_else(|| {
                    EcosystemError::InvalidInput("destroy_persistent requires name=...".to_owned())
                })?;
                out.push(BbDirective::DestroyPersistent { name });
            }
            "use_persistent" => {
                let mut name = None;
                for tok in tokens {
                    if let Some(v) = tok.strip_prefix("name=") {
                        name = Some(validate_token(v, "persistent buffer name")?);
                    }
                }
                let name = name.ok_or_else(|| {
                    EcosystemError::InvalidInput("use_persistent requires name=...".to_owned())
                })?;
                out.push(BbDirective::UsePersistent { name });
            }
            _ => {
                let mut pool = None;
                let mut gib = None;
                for tok in std::iter::once(first).chain(tokens) {
                    if let Some(v) = tok.strip_prefix("pool=") {
                        pool = Some(validate_token(v, "burst-buffer pool")?);
                    } else if let Some(v) = tok.strip_prefix("capacity=") {
                        gib = Some(parse_capacity_gib(v)?);
                    }
                }
                let gib = gib.ok_or_else(|| {
                    EcosystemError::InvalidInput(format!(
                        "unrecognized burst-buffer directive '{trimmed}'"
                    ))
                })?;
                out.push(BbDirective::JobCapacity { pool, gib });
            }
        }
    }
    if out.is_empty() {
        return Err(EcosystemError::InvalidInput(
            "burst-buffer specification contains no directives".to_owned(),
        ));
    }
    Ok(out)
}

impl EcosystemState {
    /// Total GiB currently held by persistent buffers in `pool`.
    #[must_use]
    pub fn persistent_gib(&self, pool: &str) -> u64 {
        self.persistent_buffers
            .values()
            .filter(|b| b.pool == pool)
            .fold(0_u64, |acc, b| acc.saturating_add(b.gib))
    }

    /// Free capacity in `pool` after subtracting both ephemeral job claims and persistent buffers.
    #[must_use]
    pub fn bb_free_gib_with_persistent(&self, pool: &str) -> u64 {
        self.burst_buffers
            .free_gib(pool)
            .saturating_sub(self.persistent_gib(pool))
    }

    /// Whether `pool` is configured.
    #[must_use]
    pub fn has_bb_pool(&self, pool: &str) -> bool {
        self.bb_pools.contains_key(pool)
    }

    /// Whether any burst-buffer pool is configured.
    #[must_use]
    pub fn has_any_bb_pool(&self) -> bool {
        !self.bb_pools.is_empty()
    }

    /// Default pool name (`"default"` if present, otherwise the lexicographically first pool).
    #[must_use]
    pub fn default_bb_pool(&self) -> Option<&str> {
        if self.bb_pools.contains_key(DEFAULT_BB_POOL_NAME) {
            Some(DEFAULT_BB_POOL_NAME)
        } else {
            self.bb_pools.keys().next().map(String::as_str)
        }
    }

    /// Active or fenced burst-buffer claim for `job`, if any.
    #[must_use]
    pub fn bb_claim(&self, job: JobId) -> Option<&BbClaim> {
        self.burst_buffers.claim(job)
    }

    /// Look up a named persistent buffer.
    #[must_use]
    pub fn persistent_buffer(&self, name: &str) -> Option<&PersistentBuffer> {
        self.persistent_buffers.get(name)
    }

    /// Effective default WCKey for `user`, falling back to `DefWCKey`.
    #[must_use]
    pub fn default_wckey(&self, user: &str) -> Option<String> {
        self.wckeys
            .resolve(user, None)
            .or_else(|| self.def_wckey.clone())
    }

    /// Whether `job` has already been charged to its WCKey.
    #[must_use]
    pub fn wckey_accrued(&self, job: JobId) -> bool {
        self.accrued_wckey_jobs.contains(&job)
    }

    /// Whether `job` has an admitted pending WCKey binding awaiting completion accrual.
    #[must_use]
    pub fn has_job_wckey(&self, job: JobId) -> bool {
        self.job_wckeys.contains_key(&job)
    }

    /// Whether strict WCKey tracking is enabled.
    #[must_use]
    pub const fn track_wckey(&self) -> bool {
        self.track_wckey
    }

    /// Whether `node` has been registered for power-save tracking.
    #[must_use]
    pub fn has_power_node(&self, node: NodeIdx) -> bool {
        self.power_nodes.contains_key(&node)
    }

    /// Whether power-save programs and idle threshold are actively configured.
    #[must_use]
    pub fn power_save_active(&self) -> bool {
        self.suspend_time
            .is_some_and(|s| s.0 > 0 && !s.is_unlimited())
            && self.suspend_program.is_some()
            && self.resume_program.is_some()
    }

    /// Configured idle threshold before node suspension, if enabled.
    #[must_use]
    pub const fn suspend_time(&self) -> Option<Span> {
        self.suspend_time
    }

    /// Configured resume completion timeout.
    #[must_use]
    pub const fn resume_timeout(&self) -> Span {
        self.resume_timeout
    }

    /// Current power state of `node`.
    #[must_use]
    pub fn power_state(&self, node: NodeIdx) -> PowerState {
        self.power.state(node)
    }

    /// Awake idle nodes eligible to begin suspending at `now`, respecting `suspend_rate`.
    #[must_use]
    pub fn eligible_to_suspend(&self, now: Time) -> Vec<NodeIdx> {
        if !self.power_save_active() {
            return Vec::new();
        }
        let limit = if self.suspend_rate == 0 {
            usize::MAX
        } else {
            self.suspend_rate as usize
        };
        let mut out = Vec::with_capacity(self.power_nodes.len().min(limit).min(MAX_STATUS_ENTRIES));
        for &node in self.power_nodes.keys() {
            if out.len() >= limit {
                break;
            }
            if self.power.eligible_to_suspend(node, now) {
                out.push(node);
            }
        }
        out
    }

    /// Currently suspended nodes in node-index order, respecting `resume_rate`.
    #[must_use]
    pub fn suspended_nodes(&self) -> Vec<NodeIdx> {
        let limit = if self.resume_rate == 0 {
            usize::MAX
        } else {
            self.resume_rate as usize
        };
        let mut out = Vec::with_capacity(self.power_nodes.len().min(limit).min(MAX_STATUS_ENTRIES));
        for &node in self.power_nodes.keys() {
            if out.len() >= limit {
                break;
            }
            if self.power.state(node) == PowerState::Suspended {
                out.push(node);
            }
        }
        out
    }

    /// Resuming nodes whose `resume_timeout` has elapsed at `now`.
    #[must_use]
    pub fn resume_timeouts(&self, now: Time) -> Vec<NodeIdx> {
        if self.resume_timeout.0 <= 0 {
            return Vec::new();
        }
        self.power_nodes
            .iter()
            .filter_map(|(&node, meta)| {
                let started = meta.resume_started_at?;
                let elapsed = now.0.saturating_sub(started.0);
                (self.power.state(node) == PowerState::Resuming && elapsed >= self.resume_timeout.0)
                    .then_some(node)
            })
            .collect()
    }

    /// Earliest future power-save deadline (suspend eligibility or resume timeout).
    #[must_use]
    pub fn next_power_deadline(&self) -> Option<Time> {
        let mut best: Option<Time> = None;
        if let Some(suspend) = self.suspend_time
            && self.power_save_active()
        {
            for (&node, meta) in &self.power_nodes {
                if self.power.state(node) == PowerState::Awake
                    && meta.active_runs == 0
                    && let Some(since) = meta.idle_since
                {
                    let due = since + suspend;
                    best = Some(best.map_or(due, |prev| prev.min(due)));
                }
            }
        }
        if self.resume_timeout.0 > 0 {
            for (&node, meta) in &self.power_nodes {
                if self.power.state(node) == PowerState::Resuming
                    && let Some(started) = meta.resume_started_at
                {
                    let due = started + self.resume_timeout;
                    best = Some(best.map_or(due, |prev| prev.min(due)));
                }
            }
        }
        best
    }

    /// Whether a remote license pool is already tracked.
    #[must_use]
    pub fn has_remote_license(&self, name: &str) -> bool {
        self.remote_pools.contains_key(name)
    }

    /// Validate `event` against current state without mutating `self`.
    ///
    /// # Errors
    ///
    /// Returns [`EcosystemError`] if `event` violates any capacity, fencing, WCKey,
    /// power-save, or remote-license invariant.
    pub fn validate(&self, event: &EcosystemEvent) -> Result<(), EcosystemError> {
        match event {
            EcosystemEvent::ConfigureBbPool {
                plugin_type,
                name,
                total_gib: _,
            } => {
                validate_token(name, "burst-buffer pool")?;
                if let Some(kind) = plugin_type
                    && kind.contains('\0')
                {
                    return Err(EcosystemError::InvalidInput(
                        "burst-buffer plugin type contains NUL byte".to_owned(),
                    ));
                }
                Ok(())
            }
            EcosystemEvent::BbReserve { job, pool, gib } => {
                if self.bb_jobs.contains(job) {
                    return Err(EcosystemError::BurstBuffer(BbError::AlreadyReserved(*job)));
                }
                if !self.bb_pools.contains_key(pool) {
                    return Err(EcosystemError::PoolNotFound(pool.clone()));
                }
                let free = self.bb_free_gib_with_persistent(pool);
                if *gib == 0 || *gib > free {
                    return Err(EcosystemError::BurstBuffer(BbError::InsufficientCapacity {
                        pool: pool.clone(),
                        want: *gib,
                        free,
                    }));
                }
                Ok(())
            }
            EcosystemEvent::BbBeginStageIn { job } => {
                let claim = self
                    .burst_buffers
                    .claim(*job)
                    .ok_or(BbError::NotFound(*job))?;
                if claim.phase != BbPhase::Reserved {
                    return Err(EcosystemError::BurstBuffer(BbError::InvalidPhase {
                        job: *job,
                        phase: claim.phase,
                        action: "begin stage-in",
                    }));
                }
                Ok(())
            }
            EcosystemEvent::BbFinishStageIn { job, .. } => {
                let claim = self
                    .burst_buffers
                    .claim(*job)
                    .ok_or(BbError::NotFound(*job))?;
                if claim.phase != BbPhase::StagingIn {
                    return Err(EcosystemError::BurstBuffer(BbError::InvalidPhase {
                        job: *job,
                        phase: claim.phase,
                        action: "finish stage-in",
                    }));
                }
                Ok(())
            }
            EcosystemEvent::BbBeginStageOut { job } => {
                let claim = self
                    .burst_buffers
                    .claim(*job)
                    .ok_or(BbError::NotFound(*job))?;
                if claim.phase != BbPhase::Ready {
                    return Err(EcosystemError::BurstBuffer(BbError::InvalidPhase {
                        job: *job,
                        phase: claim.phase,
                        action: "begin stage-out",
                    }));
                }
                Ok(())
            }
            EcosystemEvent::BbFinishStageOut { job, .. } => {
                let claim = self
                    .burst_buffers
                    .claim(*job)
                    .ok_or(BbError::NotFound(*job))?;
                if claim.phase != BbPhase::StagingOut {
                    return Err(EcosystemError::BurstBuffer(BbError::InvalidPhase {
                        job: *job,
                        phase: claim.phase,
                        action: "finish stage-out",
                    }));
                }
                Ok(())
            }
            EcosystemEvent::BbTeardown { job, force } => {
                let claim = self
                    .burst_buffers
                    .claim(*job)
                    .ok_or(BbError::NotFound(*job))?;
                match claim.phase {
                    BbPhase::Reserved | BbPhase::StageInFailed => Ok(()),
                    BbPhase::StageOutFailed if *force => Ok(()),
                    phase => Err(EcosystemError::BurstBuffer(BbError::InvalidPhase {
                        job: *job,
                        phase,
                        action: "teardown",
                    })),
                }
            }
            EcosystemEvent::BbCreatePersistent {
                name,
                pool,
                gib,
                owner_uid: _,
            } => {
                let name_clean = validate_token(name, "persistent buffer name")?;
                if self.persistent_buffers.contains_key(&name_clean) {
                    return Err(EcosystemError::PersistentExists(name_clean));
                }
                if !self.bb_pools.contains_key(pool) {
                    return Err(EcosystemError::PoolNotFound(pool.clone()));
                }
                let free = self.bb_free_gib_with_persistent(pool);
                if *gib == 0 || *gib > free {
                    return Err(EcosystemError::BurstBuffer(BbError::InsufficientCapacity {
                        pool: pool.clone(),
                        want: *gib,
                        free,
                    }));
                }
                Ok(())
            }
            EcosystemEvent::BbDestroyPersistent { name } => {
                if !self.persistent_buffers.contains_key(name) {
                    return Err(EcosystemError::PersistentNotFound(name.clone()));
                }
                Ok(())
            }
            EcosystemEvent::WckeyConfigure {
                track_wckey: _,
                def_wckey,
            } => {
                if let Some(def) = def_wckey {
                    validate_wckey_ident(def)?;
                }
                Ok(())
            }
            EcosystemEvent::WckeyRegister {
                user,
                key,
                make_default: _,
            }
            | EcosystemEvent::WckeyChargeDirect {
                job: _,
                user,
                key,
                cpu_secs: _,
            } => {
                validate_wckey_ident(user)?;
                validate_wckey_ident(key)?;
                Ok(())
            }
            EcosystemEvent::WckeyAdmit { job: _, user, key } => {
                let user_n = validate_wckey_ident(user)?;
                if let Some(req) = key {
                    let req_n = validate_wckey_ident(req)?;
                    if self.track_wckey && self.wckeys.resolve(&user_n, Some(&req_n)).is_none() {
                        return Err(EcosystemError::Wckey(WckeyError::NotFound(WckeyId {
                            user: user_n,
                            name: req_n,
                        })));
                    }
                } else if self.track_wckey
                    && self.wckeys.resolve(&user_n, None).is_none()
                    && self.def_wckey.is_none()
                {
                    return Err(EcosystemError::Wckey(WckeyError::NotFound(WckeyId {
                        user: user_n,
                        name: String::new(),
                    })));
                }
                Ok(())
            }
            EcosystemEvent::WckeyAccrue { .. }
            | EcosystemEvent::PowerSetRuns { .. }
            | EcosystemEvent::RemoteLicenseRelease { .. } => Ok(()),
            EcosystemEvent::PowerConfigure {
                suspend_program,
                resume_program,
                ..
            } => {
                if let Some(prog) = suspend_program
                    && prog.contains('\0')
                {
                    return Err(EcosystemError::InvalidInput(
                        "suspend program contains NUL byte".to_owned(),
                    ));
                }
                if let Some(prog) = resume_program
                    && prog.contains('\0')
                {
                    return Err(EcosystemError::InvalidInput(
                        "resume program contains NUL byte".to_owned(),
                    ));
                }
                Ok(())
            }
            EcosystemEvent::PowerRegisterNode { name, .. } => {
                validate_token(name, "power node name")?;
                Ok(())
            }
            EcosystemEvent::PowerBeginSuspend { node, at } => {
                if !self.power.eligible_to_suspend(*node, *at) {
                    return Err(EcosystemError::InvalidPowerTransition {
                        node: *node,
                        action: "begin suspend",
                    });
                }
                Ok(())
            }
            EcosystemEvent::PowerFinishSuspend { node, .. } => {
                if self.power.state(*node) != PowerState::Suspending {
                    return Err(EcosystemError::InvalidPowerTransition {
                        node: *node,
                        action: "finish suspend",
                    });
                }
                Ok(())
            }
            EcosystemEvent::PowerBeginResume { node, .. } => {
                if self.power.state(*node) != PowerState::Suspended {
                    return Err(EcosystemError::InvalidPowerTransition {
                        node: *node,
                        action: "begin resume",
                    });
                }
                Ok(())
            }
            EcosystemEvent::PowerFinishResume { node, .. } => {
                if self.power.state(*node) != PowerState::Resuming {
                    return Err(EcosystemError::InvalidPowerTransition {
                        node: *node,
                        action: "finish resume",
                    });
                }
                Ok(())
            }
            EcosystemEvent::PowerResumeTimeout { node, .. } => {
                if self.power.state(*node) != PowerState::Resuming {
                    return Err(EcosystemError::InvalidPowerTransition {
                        node: *node,
                        action: "timeout resume",
                    });
                }
                Ok(())
            }
            EcosystemEvent::RemoteLicenseSync { name, server, .. } => {
                validate_token(name, "remote license name")?;
                validate_token(server, "remote license server")?;
                Ok(())
            }
            EcosystemEvent::RemoteLicenseDisconnect { name, server, .. } => {
                validate_token(name, "remote license name")?;
                if let Some(srv) = server {
                    validate_token(srv, "remote license server")?;
                }
                Ok(())
            }
            EcosystemEvent::RemoteLicenseAcquire {
                job,
                name,
                count,
                expires_at: _,
            } => {
                if *count == 0 {
                    return Err(EcosystemError::RemoteLicense(
                        "remote license count must be greater than zero".to_owned(),
                    ));
                }
                if self.remote_leases.contains(&(*job, name.clone())) {
                    return Err(EcosystemError::RemoteLicense(format!(
                        "job {job} already holds remote license '{name}'"
                    )));
                }
                let avail = self.remote_licenses.available(name);
                if avail < *count {
                    return Err(EcosystemError::RemoteLicense(format!(
                        "remote license '{name}' needs {count} tokens (available {avail})"
                    )));
                }
                Ok(())
            }
        }
    }

    /// Apply a durable [`EcosystemEvent`] deterministically (called by [`crate::state::State::apply`]).
    ///
    /// # Errors
    ///
    /// Returns [`EcosystemError`] if `event` contradicts the current state.
    pub fn apply(&mut self, event: &EcosystemEvent) -> Result<(), EcosystemError> {
        self.validate(event)?;
        match event {
            EcosystemEvent::ConfigureBbPool {
                plugin_type,
                name,
                total_gib,
            } => {
                if let Some(kind) = plugin_type {
                    self.burst_buffer_type = Some(kind.clone());
                }
                self.burst_buffers.set_pool(name.clone(), *total_gib);
                self.bb_pools.insert(name.clone(), *total_gib);
            }
            EcosystemEvent::BbReserve { job, pool, gib } => {
                self.burst_buffers.reserve(*job, pool, *gib)?;
                self.bb_jobs.insert(*job);
            }
            EcosystemEvent::BbBeginStageIn { job } => {
                self.burst_buffers.begin_stage_in(*job)?;
            }
            EcosystemEvent::BbFinishStageIn { job, ok } => {
                self.burst_buffers.finish_stage_in(*job, *ok)?;
            }
            EcosystemEvent::BbBeginStageOut { job } => {
                self.burst_buffers.begin_stage_out(*job)?;
            }
            EcosystemEvent::BbFinishStageOut { job, ok } => {
                let completed = if *ok {
                    self.burst_buffers.claim(*job).cloned()
                } else {
                    None
                };
                self.burst_buffers.finish_stage_out(*job, *ok)?;
                if *ok {
                    self.bb_jobs.remove(job);
                    if let Some(mut claim) = completed {
                        claim.phase = BbPhase::Released;
                        push_recent_bb(&mut self.recent_bb, claim);
                    }
                }
            }
            EcosystemEvent::BbTeardown { job, force } => {
                let completed = self.burst_buffers.claim(*job).cloned();
                self.burst_buffers.teardown(*job, *force)?;
                self.bb_jobs.remove(job);
                if let Some(mut claim) = completed {
                    claim.phase = BbPhase::Released;
                    push_recent_bb(&mut self.recent_bb, claim);
                }
            }
            EcosystemEvent::BbCreatePersistent {
                name,
                pool,
                gib,
                owner_uid,
            } => {
                let clean = name.trim().to_owned();
                self.persistent_buffers.insert(
                    clean.clone(),
                    PersistentBuffer {
                        name: clean,
                        pool: pool.clone(),
                        gib: *gib,
                        owner_uid: *owner_uid,
                    },
                );
            }
            EcosystemEvent::BbDestroyPersistent { name } => {
                self.persistent_buffers.remove(name);
            }
            EcosystemEvent::WckeyConfigure {
                track_wckey,
                def_wckey,
            } => {
                self.track_wckey = *track_wckey;
                self.def_wckey = match def_wckey {
                    Some(def) => Some(validate_wckey_ident(def)?),
                    None => None,
                };
            }
            EcosystemEvent::WckeyRegister {
                user,
                key,
                make_default,
            } => {
                let id = self.wckeys.add(user, key, *make_default)?;
                self.wckey_members.insert(id);
            }
            EcosystemEvent::WckeyAdmit { job, user, key } => {
                let user_n = validate_wckey_ident(user)?;
                let resolved = if let Some(req) = key {
                    let req_n = validate_wckey_ident(req)?;
                    if self.track_wckey {
                        self.wckeys.resolve(&user_n, Some(&req_n))
                    } else {
                        let id = self.wckeys.add(&user_n, &req_n, false)?;
                        self.wckey_members.insert(id.clone());
                        Some(id.name)
                    }
                } else if let Some(found) = self.wckeys.resolve(&user_n, None) {
                    Some(found)
                } else if let Some(def) = self.def_wckey.clone() {
                    let id = self.wckeys.add(&user_n, &def, true)?;
                    self.wckey_members.insert(id.clone());
                    Some(id.name)
                } else {
                    None
                };
                if let Some(name) = resolved
                    && (self.job_wckeys.len() < MAX_TRACKED_JOBS
                        || self.job_wckeys.contains_key(job))
                {
                    self.job_wckeys.insert(*job, (user_n, name));
                }
            }
            EcosystemEvent::WckeyAccrue { job, cpu_secs } => {
                if !self.accrued_wckey_jobs.contains(job)
                    && let Some((user, key)) = self.job_wckeys.remove(job)
                {
                    self.wckeys.charge(&user, &key, *cpu_secs)?;
                    record_accrued_job(&mut self.accrued_wckey_jobs, *job);
                }
            }
            EcosystemEvent::WckeyChargeDirect {
                job,
                user,
                key,
                cpu_secs,
            } => {
                if !self.accrued_wckey_jobs.contains(job) {
                    self.job_wckeys.remove(job);
                    let id = self.wckeys.add(user, key, false)?;
                    self.wckey_members.insert(id.clone());
                    self.wckeys.charge(&id.user, &id.name, *cpu_secs)?;
                    record_accrued_job(&mut self.accrued_wckey_jobs, *job);
                }
            }
            EcosystemEvent::PowerConfigure {
                suspend_time,
                resume_timeout,
                suspend_rate,
                resume_rate,
                suspend_program,
                resume_program,
            } => {
                let suspend_changed = self.suspend_time != *suspend_time;
                self.suspend_time = *suspend_time;
                self.resume_timeout = *resume_timeout;
                self.suspend_rate = *suspend_rate;
                self.resume_rate = *resume_rate;
                self.suspend_program.clone_from(suspend_program);
                self.resume_program.clone_from(resume_program);
                if self.power_nodes.is_empty()
                    || (suspend_changed
                        && self
                            .power_nodes
                            .keys()
                            .all(|n| self.power.state(*n) == PowerState::Awake))
                {
                    let mut rebuilt = PowerSaveBook::new(suspend_time.unwrap_or(Span(0)));
                    for (&node, meta) in &self.power_nodes {
                        rebuilt.set_runs(
                            node,
                            meta.active_runs,
                            meta.idle_since.unwrap_or(Time(0)),
                        );
                    }
                    self.power = rebuilt;
                }
            }
            EcosystemEvent::PowerRegisterNode { node, name, at } => {
                if !self.power_nodes.contains_key(node) {
                    self.power.set_runs(*node, 0, *at);
                    self.power_nodes.insert(
                        *node,
                        PowerNodeMeta {
                            name: name.clone(),
                            active_runs: 0,
                            idle_since: Some(*at),
                            resume_started_at: None,
                            fault: None,
                        },
                    );
                }
            }
            EcosystemEvent::PowerSetRuns {
                node,
                active_runs,
                at,
            } => {
                self.power.set_runs(*node, *active_runs, *at);
                let entry = self
                    .power_nodes
                    .entry(*node)
                    .or_insert_with(|| PowerNodeMeta {
                        name: format!("node{}", node.0),
                        active_runs: *active_runs,
                        idle_since: None,
                        resume_started_at: None,
                        fault: None,
                    });
                entry.active_runs = *active_runs;
                if *active_runs == 0 {
                    entry.idle_since.get_or_insert(*at);
                } else {
                    entry.idle_since = None;
                }
            }
            EcosystemEvent::PowerBeginSuspend { node, at } => {
                if !self.power.begin_suspend(*node, *at) {
                    return Err(EcosystemError::InvalidPowerTransition {
                        node: *node,
                        action: "begin suspend",
                    });
                }
            }
            EcosystemEvent::PowerFinishSuspend { node, ok } => {
                self.power.finish_suspend(*node, *ok);
                if let Some(meta) = self.power_nodes.get_mut(node) {
                    meta.fault = if *ok {
                        None
                    } else {
                        Some("suspend hook failed".to_owned())
                    };
                }
            }
            EcosystemEvent::PowerBeginResume { node, at } => {
                if !self.power.begin_resume(*node) {
                    return Err(EcosystemError::InvalidPowerTransition {
                        node: *node,
                        action: "begin resume",
                    });
                }
                if let Some(meta) = self.power_nodes.get_mut(node) {
                    meta.resume_started_at = Some(*at);
                    meta.fault = None;
                }
            }
            EcosystemEvent::PowerFinishResume { node, ok, at } => {
                self.power.finish_resume(*node, *ok, *at);
                if let Some(meta) = self.power_nodes.get_mut(node) {
                    meta.resume_started_at = None;
                    if *ok {
                        meta.fault = None;
                        if meta.active_runs == 0 {
                            meta.idle_since = Some(*at);
                        }
                    } else {
                        meta.fault = Some("resume hook failed".to_owned());
                    }
                }
            }
            EcosystemEvent::PowerResumeTimeout { node, at } => {
                self.power.finish_resume(*node, false, *at);
                if let Some(meta) = self.power_nodes.get_mut(node) {
                    meta.resume_started_at = None;
                    meta.fault = Some("ResumeTimeout exceeded".to_owned());
                }
            }
            EcosystemEvent::RemoteLicenseSync {
                name,
                server,
                quota,
                at,
            } => {
                self.remote_licenses.sync_pool(name, server, *quota, *at);
                self.remote_pools.insert(
                    name.clone(),
                    LastGoodRemote {
                        server: server.clone(),
                        quota: *quota,
                        connected: true,
                        last_sync: *at,
                    },
                );
            }
            EcosystemEvent::RemoteLicenseDisconnect {
                name,
                server,
                quota,
            } => {
                if !self.remote_pools.contains_key(name)
                    && let (Some(srv), Some(q)) = (server, quota)
                {
                    self.remote_licenses.sync_pool(name, srv, *q, Time(0));
                    self.remote_pools.insert(
                        name.clone(),
                        LastGoodRemote {
                            server: srv.clone(),
                            quota: *q,
                            connected: false,
                            last_sync: Time(0),
                        },
                    );
                }
                self.remote_licenses.mark_disconnected(name);
                if let Some(pool) = self.remote_pools.get_mut(name) {
                    pool.connected = false;
                }
            }
            EcosystemEvent::RemoteLicenseAcquire {
                job,
                name,
                count,
                expires_at,
            } => {
                if !self
                    .remote_licenses
                    .acquire(*job, name, *count, *expires_at)
                {
                    return Err(EcosystemError::RemoteLicense(format!(
                        "failed to acquire {count} tokens of '{name}' for job {job}"
                    )));
                }
                self.remote_leases.insert((*job, name.clone()));
            }
            EcosystemEvent::RemoteLicenseRelease { job, name } => {
                self.remote_licenses.release(*job, name);
                self.remote_leases.remove(&(*job, name.clone()));
            }
        }
        Ok(())
    }

    /// Build a burst-buffer status view counting both ephemeral claims and persistent buffers.
    #[must_use]
    pub fn burst_buffer_status(&self) -> BurstBufferStatusView {
        let mut pools = Vec::with_capacity(self.bb_pools.len().min(MAX_STATUS_ENTRIES));
        for (name, &total_gib) in &self.bb_pools {
            let free_gib = self.bb_free_gib_with_persistent(name);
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

    /// Build a power-save status view at timestamp `now`.
    #[must_use]
    pub fn power_save_status(&self, now: Time) -> PowerSaveStatusView {
        let mut nodes = Vec::with_capacity(self.power_nodes.len().min(MAX_STATUS_ENTRIES));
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

    /// Build the full read-only [`EcosystemView`] projection at `now`.
    #[must_use]
    pub fn view(&self, now: Time) -> EcosystemView {
        let mut wckeys = Vec::with_capacity(self.wckey_members.len().min(MAX_STATUS_ENTRIES));
        for id in &self.wckey_members {
            let usage = self.wckeys.usage(&id.user, &id.name);
            let is_default =
                self.wckeys.resolve(&id.user, None).as_deref() == Some(id.name.as_str());
            wckeys.push(WckeyRow {
                user: id.user.clone(),
                name: id.name.clone(),
                is_default,
                jobs: usage.jobs,
                cpu_secs: usage.cpu_secs,
            });
        }
        let persistent_buffers: Vec<PersistentBuffer> =
            self.persistent_buffers.values().cloned().collect();
        let remote_licenses: Vec<(String, RemotePool)> = self
            .remote_pools
            .iter()
            .map(|(name, meta)| {
                (
                    name.clone(),
                    RemotePool {
                        server: meta.server.clone(),
                        quota: meta.quota,
                        leased: self.remote_licenses.leased(name),
                        connected: meta.connected,
                        last_sync: meta.last_sync,
                    },
                )
            })
            .collect();
        EcosystemView {
            track_wckey: self.track_wckey,
            def_wckey: self.def_wckey.clone(),
            wckeys,
            accrued_wckey_jobs: self.accrued_wckey_jobs.iter().copied().collect(),
            burst_buffers: self.burst_buffer_status(),
            persistent_buffers,
            recent_bb: self.recent_bb.clone(),
            power_save: self.power_save_status(now),
            remote_licenses,
        }
    }
}

fn push_recent_bb(recent: &mut Vec<BbClaim>, claim: BbClaim) {
    if recent.len() >= MAX_RECENT_BB_CLAIMS {
        let overflow = recent.len() + 1 - MAX_RECENT_BB_CLAIMS;
        recent.drain(0..overflow);
    }
    recent.push(claim);
}

fn record_accrued_job(accrued: &mut BTreeSet<JobId>, job: JobId) {
    accrued.insert(job);
    while accrued.len() > MAX_ACCRUED_WCKEY_JOBS {
        accrued.pop_first();
    }
}

impl super::Core {
    /// Validate and emit a durable [`EcosystemEvent`] against live controller state.
    ///
    /// # Errors
    ///
    /// Returns [`EcosystemError`] without emitting any event if validation fails.
    pub fn apply_ecosystem(&mut self, event: EcosystemEvent) -> Result<(), EcosystemError> {
        self.st.ecosystem.validate(&event)?;
        self.emit(super::Event::Ecosystem(Box::new(event)));
        Ok(())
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
