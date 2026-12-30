//! Live durable Format-7 WAL integration for the ecosystem coordinator (`T16.4.2.1`).
//!
//! Wires `SLURM_CONF` / `burst_buffer.conf` bootstrap, submission validation, WCKey
//! admission and completion accrual, burst-buffer reservation/staging/teardown, and
//! idle power-save transitions into `Server` via [`purr_core::event::Event::Ecosystem`].

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;
use std::path::Path;

use purr_core::event::Event;
use purr_core::ids::{JobId, NodeIdx};
use purr_core::job::Job;
use purr_core::machine::Caller;
use purr_core::machine::burst_buffer::BbPhase;
use purr_core::machine::ecosystem::{
    BbDirective, DEFAULT_BB_POOL_GIB, DEFAULT_BB_POOL_NAME, EcosystemEvent, parse_bb_directives,
};
use purr_core::msg::{ApiError, ErrorCode};
use purr_core::spec::JobSpec;
use purr_core::time::Time;

use crate::server::{Server, now};

/// Parse `PoolName=<name> Capacity=<size>` lines from `burst_buffer.conf`.
fn parse_burst_buffer_conf(text: &str) -> Vec<(String, u64)> {
    let mut pools = Vec::new();
    for line in text.lines() {
        let uncommented = line.split('#').next().unwrap_or_default().trim();
        if uncommented.is_empty() {
            continue;
        }
        let mut name = None;
        let mut gib = None;
        for token in uncommented.split_whitespace() {
            let Some((raw_key, raw_val)) = token.split_once('=') else {
                continue;
            };
            match raw_key.to_ascii_lowercase().as_str() {
                "poolname" | "name" => {
                    let clean = raw_val.trim();
                    if !clean.is_empty()
                        && !clean.contains('\0')
                        && !clean.chars().any(char::is_whitespace)
                    {
                        name = Some(clean.to_owned());
                    }
                }
                "capacity" | "totalspace" => {
                    gib = parse_pool_gib(raw_val);
                }
                _ => {}
            }
        }
        if let (Some(pool_name), Some(total_gib)) = (name, gib)
            && total_gib > 0
        {
            pools.push((pool_name, total_gib));
        }
    }
    pools
}

fn parse_pool_gib(raw: &str) -> Option<u64> {
    let text = raw.trim();
    if text.is_empty() {
        return None;
    }
    let split = text
        .find(|ch: char| !ch.is_ascii_digit())
        .unwrap_or(text.len());
    let (digits, unit) = text.split_at(split);
    let value: u64 = digits.parse().ok()?;
    if value == 0 {
        return None;
    }
    let gib = match unit.trim().to_ascii_lowercase().as_str() {
        "" | "g" | "gb" | "gib" => value,
        "m" | "mb" | "mib" => value.div_ceil(1024),
        "t" | "tb" | "tib" => value.checked_mul(1024)?,
        _ => return None,
    };
    Some(gib.max(1))
}

fn job_cpu_secs(job: &Job, finished_at: Time) -> u128 {
    let Some(alloc) = &job.alloc else {
        return 0;
    };
    let cpus: u128 = alloc.nodes.iter().map(|n| u128::from(n.cpus)).sum();
    if cpus == 0 {
        return 0;
    }
    let elapsed_ms = job.elapsed(finished_at).0.max(0) as u128;
    let cpu_ms = elapsed_ms.saturating_mul(cpus);
    if cpu_ms == 0 {
        1
    } else {
        cpu_ms.div_ceil(1000)
    }
}

impl Server {
    fn emit_eco(&mut self, event: EcosystemEvent) {
        if let Err(err) = self.core.apply_ecosystem(event) {
            self.log
                .line(format_args!("ecosystem transition rejected: {err}"));
        }
    }

    fn resolve_user_name(&mut self, uid: u32) -> String {
        if let Some(name) = self.names.get(&uid) {
            return name.to_string();
        }
        if let Some(user) = purr_sys::user::by_uid(uid) {
            let arc: std::sync::Arc<str> = user.name.into();
            let text = arc.to_string();
            self.names.insert(uid, arc);
            return text;
        }
        format!("uid{uid}")
    }

    /// Seed durable ecosystem defaults, `SLURM_CONF` / `burst_buffer.conf` pools, power-save
    /// configuration, node registrations, and fail-closed remote licenses into WAL state.
    pub(crate) fn bootstrap_ecosystem(&mut self) {
        let mut plugin_type: Option<String> = None;
        if let Some(conf_path) = std::env::var_os("SLURM_CONF").filter(|p| !p.is_empty()) {
            let path = Path::new(&conf_path);
            if let Ok(text) = std::fs::read_to_string(path) {
                match purr_conf::parse_ecosystem_config(&text) {
                    Ok(cfg) => {
                        plugin_type.clone_from(&cfg.burst_buffer_type);
                        if cfg.track_wckey || cfg.def_wckey.is_some() {
                            self.emit_eco(EcosystemEvent::WckeyConfigure {
                                track_wckey: cfg.track_wckey,
                                def_wckey: cfg.def_wckey,
                            });
                        }
                        if cfg.suspend_time.is_some()
                            || cfg.suspend_program.is_some()
                            || cfg.resume_program.is_some()
                            || cfg.resume_timeout != self.core.state().ecosystem.resume_timeout()
                        {
                            self.emit_eco(EcosystemEvent::PowerConfigure {
                                suspend_time: cfg.suspend_time,
                                resume_timeout: cfg.resume_timeout,
                                suspend_rate: cfg.suspend_rate,
                                resume_rate: cfg.resume_rate,
                                suspend_program: cfg.suspend_program,
                                resume_program: cfg.resume_program,
                            });
                        }
                        for lic in cfg.remote_licenses {
                            if !self.core.state().ecosystem.has_remote_license(&lic.name) {
                                self.emit_eco(EcosystemEvent::RemoteLicenseDisconnect {
                                    name: lic.name,
                                    server: Some(lic.server),
                                    quota: Some(lic.count),
                                });
                            }
                        }
                    }
                    Err(err) => {
                        self.log
                            .line(format_args!("ecosystem configuration skipped: {err}"));
                    }
                }
            }
            if let Some(parent) = path.parent() {
                let bb_conf = parent.join("burst_buffer.conf");
                if let Ok(bb_text) = std::fs::read_to_string(&bb_conf) {
                    for (pool_name, total_gib) in parse_burst_buffer_conf(&bb_text) {
                        if !self.core.state().ecosystem.has_bb_pool(&pool_name) {
                            self.emit_eco(EcosystemEvent::ConfigureBbPool {
                                plugin_type: plugin_type.clone(),
                                name: pool_name,
                                total_gib,
                            });
                        }
                    }
                }
            }
        }
        if !self.core.state().ecosystem.has_any_bb_pool() {
            self.emit_eco(EcosystemEvent::ConfigureBbPool {
                plugin_type: plugin_type.or_else(|| Some("burst_buffer/datawarp".to_owned())),
                name: DEFAULT_BB_POOL_NAME.to_owned(),
                total_gib: DEFAULT_BB_POOL_GIB,
            });
        }
        let ts = now();
        let node_names: Vec<(NodeIdx, String)> = self
            .core
            .state()
            .node_names
            .iter()
            .enumerate()
            .map(|(i, name)| (NodeIdx(i as u32), name.clone()))
            .collect();
        for (node, name) in node_names {
            if !self.core.state().ecosystem.has_power_node(node) {
                self.emit_eco(EcosystemEvent::PowerRegisterNode { node, name, at: ts });
            }
        }
    }

    /// Validate `spec.wckey` and `spec.burst_buffer` before accepting a submission.
    ///
    /// # Errors
    ///
    /// Returns [`ApiError`] with [`ErrorCode::Invalid`] if the WCKey is malformed/unknown
    /// (under `TrackWCKey=yes`) or if burst-buffer directives reference missing pools,
    /// missing/duplicate persistent buffers, or exceed free pool capacity.
    pub(crate) fn validate_ecosystem_submit(
        &self,
        caller: &Caller,
        spec: &JobSpec,
    ) -> Result<(), ApiError> {
        let invalid = |msg: String| Err(ApiError::new(ErrorCode::Invalid, msg));
        let eco = &self.core.state().ecosystem;
        let user = caller
            .name
            .as_deref()
            .map_or_else(|| format!("uid{}", caller.cred.uid), str::to_owned);

        if let Some(wckey) = &spec.wckey {
            if let Err(err) = eco.validate(&EcosystemEvent::WckeyAdmit {
                job: JobId(0),
                user,
                key: Some(wckey.clone()),
            }) {
                return invalid(err.to_string());
            }
        } else if eco.track_wckey()
            && let Err(err) = eco.validate(&EcosystemEvent::WckeyAdmit {
                job: JobId(0),
                user,
                key: None,
            })
        {
            return invalid(err.to_string());
        }

        let Some(raw_bb) = &spec.burst_buffer else {
            return Ok(());
        };
        let directives = match parse_bb_directives(raw_bb) {
            Ok(list) => list,
            Err(err) => return invalid(err.to_string()),
        };

        let mut reserved_gib: BTreeMap<String, u64> = BTreeMap::new();
        let mut created_names: BTreeSet<String> = BTreeSet::new();
        let mut destroyed_names: BTreeSet<String> = BTreeSet::new();
        let mut saw_job_capacity = false;

        for directive in directives {
            match directive {
                BbDirective::JobCapacity { pool, gib } => {
                    if saw_job_capacity {
                        return invalid(
                            "multiple ephemeral capacity directives for one job are not supported"
                                .to_owned(),
                        );
                    }
                    saw_job_capacity = true;
                    let pool_name = resolve_pool_name(eco, pool.as_deref())?;
                    let free = eco.bb_free_gib_with_persistent(&pool_name);
                    let pending = reserved_gib.get(&pool_name).copied().unwrap_or(0);
                    let remaining = free.saturating_sub(pending);
                    if gib == 0 || gib > remaining {
                        return invalid(format!(
                            "burst buffer pool '{pool_name}' needs {gib} GiB (free {remaining})"
                        ));
                    }
                    *reserved_gib.entry(pool_name).or_insert(0) += gib;
                }
                BbDirective::CreatePersistent { name, pool, gib } => {
                    let exists = (eco.persistent_buffer(&name).is_some()
                        && !destroyed_names.contains(&name))
                        || created_names.contains(&name);
                    if exists {
                        return invalid(format!("persistent burst buffer '{name}' already exists"));
                    }
                    let pool_name = resolve_pool_name(eco, pool.as_deref())?;
                    let free = eco.bb_free_gib_with_persistent(&pool_name);
                    let pending = reserved_gib.get(&pool_name).copied().unwrap_or(0);
                    let remaining = free.saturating_sub(pending);
                    if gib == 0 || gib > remaining {
                        return invalid(format!(
                            "burst buffer pool '{pool_name}' needs {gib} GiB (free {remaining})"
                        ));
                    }
                    *reserved_gib.entry(pool_name).or_insert(0) += gib;
                    destroyed_names.remove(&name);
                    created_names.insert(name);
                }
                BbDirective::DestroyPersistent { name } => {
                    let exists = (eco.persistent_buffer(&name).is_some()
                        && !destroyed_names.contains(&name))
                        || created_names.contains(&name);
                    if !exists {
                        return invalid(format!("persistent burst buffer '{name}' not found"));
                    }
                    created_names.remove(&name);
                    destroyed_names.insert(name);
                }
                BbDirective::UsePersistent { name } => {
                    let exists = (eco.persistent_buffer(&name).is_some()
                        && !destroyed_names.contains(&name))
                        || created_names.contains(&name);
                    if !exists {
                        return invalid(format!("persistent burst buffer '{name}' not found"));
                    }
                }
                _ => return invalid("unsupported burst-buffer directive".to_owned()),
            }
        }
        Ok(())
    }

    /// Emit durable WCKey admissions and burst-buffer staging events for newly queued jobs.
    pub(crate) fn commit_ecosystem_for_new_jobs(&mut self, ids: Range<u32>) {
        self.apply_ecosystem_for_range(ids, true);
    }

    fn apply_ecosystem_for_range(&mut self, ids: Range<u32>, allow_persistent_ops: bool) {
        for raw_id in ids {
            let job_id = JobId(raw_id);
            let Some(job) = self.core.state().jobs.get(job_id).cloned() else {
                continue;
            };
            self.apply_ecosystem_for_job(&job, allow_persistent_ops);
        }
    }

    fn apply_ecosystem_for_job(&mut self, job: &Job, allow_persistent_ops: bool) {
        if !self.core.state().ecosystem.has_job_wckey(job.id)
            && !self.core.state().ecosystem.wckey_accrued(job.id)
        {
            let user = self.resolve_user_name(job.spec.cred.uid);
            if job.spec.wckey.is_some()
                || self.core.state().ecosystem.default_wckey(&user).is_some()
            {
                self.emit_eco(EcosystemEvent::WckeyAdmit {
                    job: job.id,
                    user,
                    key: job.spec.wckey.clone(),
                });
            }
        }

        if job.end.is_some() || self.core.state().ecosystem.bb_claim(job.id).is_some() {
            return;
        }
        let Some(raw_bb) = job.spec.burst_buffer.clone() else {
            return;
        };
        let Ok(directives) = parse_bb_directives(&raw_bb) else {
            return;
        };
        for directive in directives {
            match directive {
                BbDirective::CreatePersistent { name, pool, gib } => {
                    if !allow_persistent_ops {
                        continue;
                    }
                    let Ok(pool_name) =
                        resolve_pool_name(&self.core.state().ecosystem, pool.as_deref())
                    else {
                        continue;
                    };
                    self.emit_eco(EcosystemEvent::BbCreatePersistent {
                        name,
                        pool: pool_name,
                        gib,
                        owner_uid: job.spec.cred.uid,
                    });
                }
                BbDirective::DestroyPersistent { name } => {
                    if !allow_persistent_ops {
                        continue;
                    }
                    self.emit_eco(EcosystemEvent::BbDestroyPersistent { name });
                }
                BbDirective::JobCapacity { pool, gib } => {
                    let Ok(pool_name) =
                        resolve_pool_name(&self.core.state().ecosystem, pool.as_deref())
                    else {
                        continue;
                    };
                    if let Err(err) = self.core.apply_ecosystem(EcosystemEvent::BbReserve {
                        job: job.id,
                        pool: pool_name,
                        gib,
                    }) {
                        self.log.line(format_args!(
                            "burst-buffer reservation skipped for job {}: {err}",
                            job.id
                        ));
                        break;
                    }
                    self.emit_eco(EcosystemEvent::BbBeginStageIn { job: job.id });
                    self.emit_eco(EcosystemEvent::BbFinishStageIn {
                        job: job.id,
                        ok: true,
                    });
                }
                _ => {}
            }
        }
    }

    /// Observe committed state events and emit follow-on WCKey accrual, burst-buffer
    /// stage-out/teardown, and node power-run updates in the same WAL batch.
    pub(crate) fn observe_ecosystem(&mut self, events: &[Event]) {
        for event in events {
            match event {
                Event::Submitted { first, tasks, .. } => {
                    let count = tasks.len().max(1) as u32;
                    self.apply_ecosystem_for_range(first.0..first.0.saturating_add(count), false);
                }
                Event::Started { alloc, at, .. } => {
                    for node_alloc in &alloc.nodes {
                        let active_runs = self.core.jobs_on(node_alloc.node).count() as u32;
                        self.emit_eco(EcosystemEvent::PowerSetRuns {
                            node: node_alloc.node,
                            active_runs,
                            at: *at,
                        });
                    }
                }
                Event::NodeDone { report, at, .. } => {
                    let nodes: Vec<NodeIdx> = self
                        .core
                        .state()
                        .jobs
                        .get(report.run.job)
                        .and_then(|job| job.alloc.as_ref())
                        .map(|alloc| alloc.nodes.iter().map(|n| n.node).collect())
                        .unwrap_or_default();
                    for node in nodes {
                        let active_runs = self.core.jobs_on(node).count() as u32;
                        self.emit_eco(EcosystemEvent::PowerSetRuns {
                            node,
                            active_runs,
                            at: *at,
                        });
                    }
                }
                Event::Finished { run, at, .. } => {
                    let Some(job) = self.core.state().jobs.get(run.job).cloned() else {
                        continue;
                    };
                    if !self.core.state().ecosystem.wckey_accrued(run.job) {
                        let cpu_secs = job_cpu_secs(&job, *at);
                        if self.core.state().ecosystem.has_job_wckey(run.job) {
                            self.emit_eco(EcosystemEvent::WckeyAccrue {
                                job: run.job,
                                cpu_secs,
                            });
                        } else if let Some(key) = job.spec.wckey.clone() {
                            let user = self.resolve_user_name(job.spec.cred.uid);
                            self.emit_eco(EcosystemEvent::WckeyChargeDirect {
                                job: run.job,
                                user,
                                key,
                                cpu_secs,
                            });
                        }
                    }
                    if let Some(phase) = self
                        .core
                        .state()
                        .ecosystem
                        .bb_claim(run.job)
                        .map(|c| c.phase)
                    {
                        match phase {
                            BbPhase::Ready => {
                                self.emit_eco(EcosystemEvent::BbBeginStageOut { job: run.job });
                                self.emit_eco(EcosystemEvent::BbFinishStageOut {
                                    job: run.job,
                                    ok: true,
                                });
                            }
                            BbPhase::Reserved | BbPhase::StageInFailed => {
                                self.emit_eco(EcosystemEvent::BbTeardown {
                                    job: run.job,
                                    force: false,
                                });
                            }
                            BbPhase::StagingIn => {
                                self.emit_eco(EcosystemEvent::BbFinishStageIn {
                                    job: run.job,
                                    ok: false,
                                });
                                self.emit_eco(EcosystemEvent::BbTeardown {
                                    job: run.job,
                                    force: false,
                                });
                            }
                            BbPhase::StagingOut => {
                                self.emit_eco(EcosystemEvent::BbFinishStageOut {
                                    job: run.job,
                                    ok: true,
                                });
                            }
                            BbPhase::StageOutFailed | BbPhase::Released => {}
                        }
                    }
                }
                _ => {}
            }
        }
    }

    /// Evaluate periodic power-save timeouts, idle suspension, and wake-on-demand.
    pub(crate) fn tick_ecosystem(&mut self) {
        let ts = now();
        let timed_out = self.core.state().ecosystem.resume_timeouts(ts);
        for node in timed_out {
            self.emit_eco(EcosystemEvent::PowerResumeTimeout { node, at: ts });
        }
        let to_suspend = self.core.state().ecosystem.eligible_to_suspend(ts);
        for node in to_suspend {
            self.emit_eco(EcosystemEvent::PowerBeginSuspend { node, at: ts });
        }
        if self.core.scheduler().queued() > 0 {
            let to_resume = self.core.state().ecosystem.suspended_nodes();
            for node in to_resume {
                self.emit_eco(EcosystemEvent::PowerBeginResume { node, at: ts });
            }
        }
    }

    /// Next power-save timer deadline for `Server::timeout`.
    pub(crate) fn ecosystem_deadline(&self) -> Option<Time> {
        self.core.state().ecosystem.next_power_deadline()
    }
}

fn resolve_pool_name(
    eco: &purr_core::machine::ecosystem::EcosystemState,
    requested: Option<&str>,
) -> Result<String, ApiError> {
    let pool = match requested {
        Some(name) => name,
        None => eco.default_bb_pool().ok_or_else(|| {
            ApiError::new(ErrorCode::Invalid, "no burst-buffer pool is configured")
        })?,
    };
    if !eco.has_bb_pool(pool) {
        return Err(ApiError::new(
            ErrorCode::Invalid,
            format!("burst buffer pool '{pool}' not configured"),
        ));
    }
    Ok(pool.to_owned())
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use purr_core::cluster::{NodeConfig, PartitionConfig};
    use purr_core::ids::JobId;
    use purr_core::machine::power_save::PowerState;
    use purr_core::msg::{JobSel, Request, SignalScope};
    use purr_core::spec::{Cred, MemReq, Resources};
    use purr_core::time::Span;
    use purr_net::poll::Waker;

    use super::*;
    use crate::query;
    use crate::{Options, Settings};

    fn sync_server(server: &mut Server) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while server.store.durable() < server.committed {
            assert!(Instant::now() < deadline, "store writer stalled");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn open_server(
        run_dir: std::path::PathBuf,
        commands: std::path::PathBuf,
        state_dir: std::path::PathBuf,
    ) -> Result<Server, Box<dyn std::error::Error>> {
        let mut settings = Settings::default();
        settings.cluster.name = "eco".to_owned();
        settings.cluster.nodes = vec![NodeConfig::simple("n0", 4, 1, 4000)];
        settings.cluster.partitions = vec![PartitionConfig::simple("main", vec!["n0".to_owned()])];
        let options = Options {
            run_dir,
            commands,
            state_dir,
            node: None,
            tunnel: None,
            port: None,
        };
        Ok(Server::new(
            Box::new(move || Ok(settings.clone())),
            options,
            Waker::new()?,
            None,
        )?)
    }

    #[test]
    fn ctld_live_ecosystem_wal_wired() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let run_dir = dir.path().join("run");
        let commands = dir.path().join("commands");
        let state_dir = dir.path().join("store");

        let mut server = open_server(run_dir.clone(), commands.clone(), state_dir.clone())?;
        sync_server(&mut server);

        let initial = query::ecosystem(&server.core, now());
        assert_eq!(initial.burst_buffers.pools.len(), 1);
        assert_eq!(initial.burst_buffers.pools[0].name, DEFAULT_BB_POOL_NAME);
        assert_eq!(
            initial.burst_buffers.pools[0].total_gib,
            DEFAULT_BB_POOL_GIB
        );
        assert_eq!(initial.power_save.nodes.len(), 1);

        let uid = rustix::process::geteuid().as_raw();
        let caller = Caller {
            name: Some("alice".into()),
            ..Cred {
                uid,
                gid: 0,
                groups: Vec::new(),
            }
            .into()
        };

        // Invalid over-capacity and missing persistent buffer requests are refused.
        let bad_cap = JobSpec {
            name: "too-big".to_owned(),
            burst_buffer: Some("capacity=99999G".to_owned()),
            ..JobSpec::default()
        };
        assert!(server.validate_ecosystem_submit(&caller, &bad_cap).is_err());

        let bad_persist = JobSpec {
            name: "missing-p".to_owned(),
            burst_buffer: Some("use_persistent name=missing".to_owned()),
            ..JobSpec::default()
        };
        assert!(
            server
                .validate_ecosystem_submit(&caller, &bad_persist)
                .is_err()
        );

        // Create a persistent buffer of 10 GiB via submission.
        let create_spec = JobSpec {
            name: "mk-persist".to_owned(),
            cred: caller.cred.clone(),
            cwd: "/tmp".to_owned(),
            partitions: vec!["main".to_owned()],
            burst_buffer: Some("create_persistent name=p1 capacity=10G".to_owned()),
            script: Some(server.store.put_blob(b"#!/bin/sh\ntrue\n")),
            env: server.store.put_blob(&[]),
            res: Resources {
                mem: Some(MemReq::PerNode(10)),
                ..Resources::default()
            },
            ..JobSpec::default()
        };
        server.validate_ecosystem_submit(&caller, &create_spec)?;
        server.request(10, caller.clone(), Request::Submit(Box::new(create_spec)));
        server.commit(Vec::new(), Vec::new());
        sync_server(&mut server);

        let after_persist = query::ecosystem(&server.core, now());
        assert_eq!(after_persist.persistent_buffers.len(), 1);
        assert_eq!(after_persist.burst_buffers.pools[0].used_gib, 10);
        assert_eq!(
            after_persist.burst_buffers.pools[0].free_gib,
            DEFAULT_BB_POOL_GIB - 10
        );

        // Submit a job using WCKey + ephemeral BB capacity, then finish via cancel.
        let job_spec = JobSpec {
            name: "eco-run".to_owned(),
            cred: caller.cred.clone(),
            cwd: "/tmp".to_owned(),
            partitions: vec!["main".to_owned()],
            wckey: Some("proj-alpha".to_owned()),
            burst_buffer: Some("capacity=4G".to_owned()),
            script: Some(server.store.put_blob(b"#!/bin/sh\ntrue\n")),
            env: server.store.put_blob(&[]),
            res: Resources {
                mem: Some(MemReq::PerNode(10)),
                ..Resources::default()
            },
            ..JobSpec::default()
        };
        server.validate_ecosystem_submit(&caller, &job_spec)?;
        let job_id = JobId(server.core.state().next_job);
        server.request(11, caller.clone(), Request::Submit(Box::new(job_spec)));
        server.commit(Vec::new(), Vec::new());
        sync_server(&mut server);

        let mid = query::ecosystem(&server.core, now());
        assert_eq!(mid.burst_buffers.pools[0].used_gib, 14);
        assert_eq!(mid.burst_buffers.claims.len(), 1);
        assert_eq!(mid.burst_buffers.claims[0].phase, BbPhase::Ready);

        server.request(
            12,
            caller.clone(),
            Request::Cancel {
                jobs: vec![JobSel::job(job_id)],
                signal: None,
                scope: SignalScope::Steps,
            },
        );
        server.commit(Vec::new(), Vec::new());
        sync_server(&mut server);

        let after_finish = query::ecosystem(&server.core, now());
        assert_eq!(after_finish.burst_buffers.pools[0].used_gib, 10);
        assert_eq!(after_finish.burst_buffers.claims.len(), 0);
        assert_eq!(after_finish.recent_bb.len(), 1);
        assert_eq!(after_finish.recent_bb[0].gib, 4);
        assert_eq!(after_finish.recent_bb[0].phase, BbPhase::Released);
        assert_eq!(after_finish.wckeys.len(), 1);
        assert_eq!(after_finish.wckeys[0].name, "proj-alpha");
        assert_eq!(after_finish.wckeys[0].jobs, 1);

        // Configure power saving, suspend idle node, and wake via queued demand.
        let t0 = now();
        server
            .core
            .apply_ecosystem(EcosystemEvent::PowerConfigure {
                suspend_time: Some(Span::from_secs(1)),
                resume_timeout: Span::from_secs(60),
                suspend_rate: 4,
                resume_rate: 4,
                suspend_program: Some("/bin/true".to_owned()),
                resume_program: Some("/bin/true".to_owned()),
            })?;
        server
            .core
            .apply_ecosystem(EcosystemEvent::PowerBeginSuspend {
                node: NodeIdx(0),
                at: Time(t0.0.saturating_add(5_000)),
            })?;
        server
            .core
            .apply_ecosystem(EcosystemEvent::PowerFinishSuspend {
                node: NodeIdx(0),
                ok: true,
            })?;
        server.commit(Vec::new(), Vec::new());
        sync_server(&mut server);
        assert_eq!(
            server.core.state().ecosystem.power_state(NodeIdx(0)),
            PowerState::Suspended
        );
        drop(server);

        // Reopen on the same state-dir and verify full WAL recovery.
        let recovered = open_server(run_dir, commands, state_dir)?;
        let restored = query::ecosystem(&recovered.core, now());
        assert_eq!(restored.persistent_buffers.len(), 1);
        assert_eq!(restored.persistent_buffers[0].name, "p1");
        assert_eq!(restored.recent_bb.len(), 1);
        assert_eq!(restored.recent_bb[0].phase, BbPhase::Released);
        assert_eq!(restored.wckeys.len(), 1);
        assert_eq!(restored.wckeys[0].name, "proj-alpha");
        assert_eq!(restored.wckeys[0].jobs, 1);
        assert_eq!(restored.power_save.nodes[0].state, PowerState::Suspended);
        Ok(())
    }
}
