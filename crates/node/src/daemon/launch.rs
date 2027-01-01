//! Starting a run: whether the node has what it needs, its run directory and its shepherd.

use std::io;
use std::os::fd::OwnedFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};

use purr_core::ids::Run;
use purr_core::job::{Exit, NodeEnd};
use purr_core::msg::{Launch, NodeMsg, Report};

use super::runs::{keep, said, stored_report};
use super::{Daemon, Record, log};
use crate::cgroup::{self, Delegation};
use crate::gpu::Gpus;
use crate::hardware::Topology;
use crate::proto::{Facts, Order};
use crate::spool;

/// Most that a job's script, environment and the rest of its launch may weigh.
const LARGEST_ORDER: usize = 32 << 20;

/// What of an allocation this machine does not have.
fn lacking(launch: &Launch, topology: &Topology, gpus: &[PathBuf], remap: bool) -> Option<String> {
    let info = &launch.info;
    let rank = launch.rank as usize;
    let (Some(alloc), Some(peer)) = (info.alloc.nodes.get(rank), info.peers.get(rank)) else {
        return Some("the launch names no allocation for this node".to_owned());
    };
    let cpus: usize = topology.cores.iter().map(Vec::len).sum();
    if alloc.cpus as usize > cpus || alloc.cores.iter().any(|c| c >= cpus) {
        let cores: Vec<usize> = alloc.cores.iter().collect();
        return Some(format!(
            "the launch names {} CPUs on cores {cores:?}; there are {cpus}",
            alloc.cpus
        ));
    }
    for held in &alloc.devices {
        let Some(device) = peer.devices.get(usize::from(held.device)) else {
            return Some(format!("there is no device {} on this node", held.device));
        };
        if device.kind != "gpu" || remap {
            continue;
        }
        let ordinal = peer.devices[..usize::from(held.device)]
            .iter()
            .filter(|d| d.kind == "gpu")
            .count();
        let file = device.file.as_ref().map(PathBuf::from);
        if !file
            .or_else(|| gpus.get(ordinal).cloned())
            .is_some_and(|f| f.exists())
        {
            return Some(format!("GPU {ordinal} of the configuration is not there"));
        }
    }
    None
}

impl Daemon {
    pub(super) fn launch(&mut self, launch: Launch) {
        let run = launch.info.run;
        if self.runs.contains_key(&run) {
            return;
        }
        let dir = self.options.spool_dir.join(spool::run_name(run));
        let mut record = Record {
            managed: false,
            scrub: false,
            tenant: false,
            facts: self.facts(&launch),
            enforce: None,
            shepherd: None,
            process: None,
            report: None,
            retry_report_at: None,
            dir,
        };
        if let Err((end, why)) = self.start_run(run, launch, &mut record) {
            log(format!("job {}: {why}", run.job));
            let end = if record.managed
                && !record.scrub
                && !crate::equipment::clearance::before_payload(&self.options.spool_dir, run)
            {
                NodeEnd::CleanupFailed
            } else {
                end
            };
            let report = Report {
                run,
                end,
                exit: Exit { code: 1, signal: 0 },
                note: Some(why),
                ..Report::default()
            };
            record.retry_report_at = keep(&record.dir, &report);
            if record.managed {
                // The supervisor could have started before its control
                // connection failed. Settle its cgroup and durable intent
                // through the same recovery gate as a later crash.
                self.hardware_owner = Some(run);
                self.runs.insert(run, record);
                return self.abandon(run);
            }
            if record.tenant
                && matches!(
                    crate::tenant::pending(&self.options.spool_dir),
                    Ok(Some(_)) | Err(_)
                )
            {
                // The supervisor could have written tenant intent before its
                // control connection failed, or the intent state is unreadable.
                // Settle its cgroup and durable intent through the same
                // recovery gate as a later crash.
                self.tenant_owner = Some(run);
                self.runs.insert(run, record);
                return self.abandon(run);
            }
            record.report = Some(report.clone());
            self.send(&NodeMsg::Report(Box::new(report)));
        }
        if record.report.is_none() {
            if record.managed {
                self.hardware_owner = Some(run);
            }
            if record.tenant {
                self.tenant_owner = Some(run);
            }
            self.tenants.join(run, &record.facts, &record.dir);
        }
        self.runs.insert(run, record);
        // A shepherd that left before we could connect is taken as one that has gone.
        let left = |r: &Record| r.shepherd.is_none() && r.report.is_none();
        if self.runs.get(&run).is_some_and(left) {
            self.shepherd_gone(run);
        }
        self.serve_callers();
    }

    /// What is noted about a run, and about the GPUs of the node.
    fn facts(&mut self, launch: &Launch) -> Facts {
        let info = &launch.info;
        let rank = launch.rank as usize;
        let mut facts = Facts {
            owner: info.spec.cred.uid,
            gpu_policy: crate::gpu_mode::stamp(self.params.gpu_pools.get(&info.partition)),
            guest: info.alloc.guest,
            cooperative: info.spec.save_and_yield,
            came: info.started.0,
            cards: Vec::new(),
            nodes: info
                .peers
                .iter()
                .map(|p| (p.name.clone(), p.addr.clone()))
                .collect(),
        };
        // A pre-layout ordinal cannot identify a remapped slice. Disable
        // stale per-device accounting until a fresh meter can attest to it.
        if purr_core::equipment::select(
            &self.params.hardware,
            &info.partition,
            info.spec.res.hardware_profile(),
        )
        .is_ok_and(|p| p.is_some_and(|p| p.layout.is_some()))
        {
            return facts;
        }
        if let (Some(alloc), Some(peer)) = (info.alloc.nodes.get(rank), info.peers.get(rank)) {
            let held = &alloc.devices;
            let (files, slices) = (&self.gpus, &self.slices);
            let gpus = Gpus::new(&peer.devices, files, slices, held, &info.gres_names, false);
            for (position, units, file) in gpus.node() {
                self.tenants.device(position, units, file);
            }
            facts.cards = gpus.cards();
        }
        facts
    }

    fn start_run(
        &mut self,
        run: Run,
        launch: Launch,
        record: &mut Record,
    ) -> Result<(), (NodeEnd, String)> {
        let dir = &record.dir;
        if self.restart.is_some()
            || (self
                .options
                .spool_dir
                .join("restart-active-v1")
                .try_exists()
                .unwrap_or(true)
                && self.restart_lock().is_err())
        {
            return Err((
                NodeEnd::BadNode,
                "restart program still active or unverified".into(),
            ));
        }
        spool::make_dir(dir, 0o711).map_err(|e| {
            let why = format!("cannot create {}: {e}", dir.display());
            (NodeEnd::BadNode, why)
        })?;
        crate::equipment::clearance::available(&self.options.spool_dir, run).map_err(|e| {
            (
                NodeEnd::BadNode,
                format!("unresolved or retired hardware admission: {e}"),
            )
        })?;
        if self.uid != 0 && record.facts.owner != self.uid {
            let why = "a node daemon without root can only run jobs of its own user";
            return Err((NodeEnd::BadJob, why.to_owned()));
        }
        if (!self.params.gpu_pools.is_empty()
            || !self.params.gpu_scrub.is_empty()
            || self.scrub_enrolled)
            && launch
                .info
                .peers
                .get(launch.rank as usize)
                .is_none_or(|p| p.name != self.options.name)
        {
            return Err((NodeEnd::BadNode, "managed launch names another node".into()));
        }
        if self.runs.values().any(|r| {
            r.report.is_none()
                && (r.facts.gpu_policy != record.facts.gpu_policy
                    || record.facts.gpu_policy.is_some() && r.facts.owner == u32::MAX)
        }) {
            return Err((
                NodeEnd::BadNode,
                "running jobs have a different managed GPU policy".into(),
            ));
        }
        let profile = purr_core::equipment::select(
            &self.params.hardware,
            &launch.info.partition,
            launch.info.spec.res.hardware_profile(),
        )
        .map_err(|why| (NodeEnd::BadJob, why.to_owned()))?;
        if let Some(why) = &self.hardware_fault {
            return Err((NodeEnd::BadNode, why.clone()));
        }
        let scrub = crate::gpu_scrub::selected(
            &self.options.spool_dir,
            &self.options.name,
            &launch.info.partition,
            &self.params,
            self.scrub_enrolled,
        )
        .map_err(|e| (NodeEnd::BadNode, e.to_string()))?;
        if scrub
            && (profile.is_some()
                || self.uid != 0
                || launch.info.alloc.guest
                || launch.info.spec.tenant.is_some()
                || launch.info.spec.res.gpu_consent().is_some()
                || matches!(record.facts.owner, 0 | u32::MAX))
        {
            return Err((
                NodeEnd::BadJob,
                "GpuScrub requires an unprivileged whole-device job on a system node".into(),
            ));
        }
        if self.hardware_owner.is_some()
            || ((profile.is_some() || scrub)
                && self.runs.values().any(|other| other.report.is_none()))
        {
            return Err((
                NodeEnd::BadNode,
                "hardware transition requires an idle node".into(),
            ));
        }
        if profile.is_some() && launch.info.alloc.guest {
            return Err((
                NodeEnd::BadJob,
                "a guest cannot reconfigure hardware".into(),
            ));
        }
        let managed = profile.is_some();
        if let Some(bundle) = &launch.info.spec.oci {
            bundle
                .admit(&launch.info.spec, &self.params)
                .map_err(|why| (NodeEnd::BadJob, why.to_owned()))?;
            if self.uid != 0
                || managed
                || self
                    .cgroups
                    .as_ref()
                    .is_none_or(|g| !g.tree.cpuset || !g.tree.memory)
                || launch
                    .info
                    .alloc
                    .nodes
                    .iter()
                    .any(|n| !n.devices.is_empty() || n.mem_mb == 0)
            {
                return Err((NodeEnd::BadJob, "OCI requires a system daemon with enforced CPU and memory cgroups, without assigned devices".into()));
            }
        }
        let remap = profile.is_some_and(|p| p.layout.is_some());
        let info = &launch.info;
        let policy = purr_core::tenant::selected(
            &self.params.tenants,
            &info.partition,
            info.spec.tenant.as_deref(),
        )
        .map_err(|e| (NodeEnd::BadJob, e.to_owned()))?;
        if let Some(why) = &self.tenant_fault {
            return Err((NodeEnd::BadNode, why.clone()));
        }
        if self.params.require_tenant && policy.is_none()
            || info
                .spec
                .res
                .required_tenant()
                .is_some_and(|required| policy.is_none_or(|p| p.name != required))
        {
            return Err((
                NodeEnd::BadJob,
                "this cluster requires a tenant identity".into(),
            ));
        }
        if self.tenant_owner.is_some()
            || policy.is_some() && self.runs.values().any(|r| r.report.is_none())
        {
            return Err((
                NodeEnd::BadNode,
                "tenant isolation requires an idle node".into(),
            ));
        }
        if let Some(p) = policy {
            if managed
                || info.alloc.guest
                || info.limit > purr_core::time::Span::from_secs(i64::from(p.seconds))
                || info.spec.kind == purr_core::spec::JobKind::Alloc
                || info.spec.throwaway
                || !info.spec.res.gres.is_empty()
            {
                return Err((NodeEnd::BadJob, "incompatible tenant request".into()));
            }
            if self.uid != 0 {
                return Err((
                    NodeEnd::BadNode,
                    "tenant isolation needs a privileged node daemon".into(),
                ));
            }
        }
        let isolated = policy.is_some();
        if !purr_core::gpu_mode::compatible(&info.spec)
            || (managed || isolated) && info.spec.res.gpu_consent().is_some()
        {
            return Err((NodeEnd::BadJob, "incompatible managed GPU workload".into()));
        }
        if let Some(why) = lacking(&launch, &self.topology, &self.gpus, remap) {
            return Err((NodeEnd::BadNode, why));
        }
        if let Err(fault) = self.check_health(purr_core::soak::Trigger::Launch(run)) {
            return Err((
                NodeEnd::BadNode,
                format!("pre-launch health check failed: {fault:?}"),
            ));
        }
        if isolated {
            spool::write(&dir.join(crate::tenant::MARKER), b"1")
                .map_err(|e| (NodeEnd::BadNode, format!("cannot record tenant lease: {e}")))?;
            record.tenant = true;
        }
        if scrub {
            spool::write(&dir.join(crate::gpu_scrub::MARKER), b"1")
                .map_err(|e| (NodeEnd::BadNode, format!("cannot record GPU cleanup: {e}")))?;
            self.scrub_enrolled = true;
            record.managed = true;
            record.scrub = true;
        }
        if managed {
            crate::equipment::clearance::offer(&self.options.spool_dir, run).map_err(|e| {
                (
                    NodeEnd::BadNode,
                    format!("cannot admit hardware owner: {e}"),
                )
            })?;
            record.managed = true;
            spool::write(&dir.join(crate::equipment::MANAGED), b"1").map_err(|e| {
                (
                    NodeEnd::BadNode,
                    format!("cannot fence hardware owner: {e}"),
                )
            })?;
        }
        // A scope whose keeper was killed goes with its last job: make another for new ones.
        if self.cgroups.as_ref().is_some_and(Delegation::gone) {
            self.cgroups = cgroup::delegate(&self.options.name, &self.options.spool_dir);
        }
        let order = Order {
            launch,
            run_dir: self.options.run_dir.clone(),
            params: self.params.clone(),
            cgroups: self.cgroups.as_ref().map(|d| d.tree.clone()),
            topology: self.topology.clone(),
            gpus: self.gpus.clone(),
            slices: self.slices.clone(),
        };
        // The job chooses most of this, and a big one must not fill the spool.
        let Some(order) = purr_net::to_vec_within(&order, LARGEST_ORDER).ok() else {
            let why = "the job's script and environment are too large";
            return Err((NodeEnd::BadJob, why.to_owned()));
        };
        self.start_shepherd(run, &order, record)
            .map_err(|e| (NodeEnd::BadNode, format!("cannot start a shepherd: {e}")))
    }

    fn start_shepherd(&mut self, run: Run, order: &[u8], record: &mut Record) -> io::Result<()> {
        let dir = record.dir.clone();
        spool::note(&dir, spool::RECORD, record.facts.write().as_bytes())?;
        spool::note(&dir, spool::LAUNCH, order)?;
        // We make the socket, so that connecting to it works from the start and fails only
        // once the shepherd is gone.
        let socket = spool::socket_path(&dir.join(spool::SOCKET))?;
        let listener = UnixListener::bind(&socket.path)?;
        std::fs::set_permissions(&socket.path, std::fs::Permissions::from_mode(0o600))?;
        let spawned_marker = dir.join(spool::SPAWNED);
        drop(spool::create(&spawned_marker, 0o600)?);
        let mut child = match Command::new("/proc/self/exe")
            .arg0("purr")
            .arg("shepherd")
            .arg(&dir)
            .stdin(Stdio::from(OwnedFd::from(listener)))
            .stdout(Stdio::null())
            .stderr(spool::create(&dir.join(spool::LOG), 0o600)?)
            .spawn()
        {
            Ok(child) => child,
            Err(err) => {
                // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort rollback of SPAWNED marker when fork/exec itself failed
                let _ = std::fs::remove_file(&spawned_marker);
                return Err(err);
            }
        };
        match self.listen_to(run, &dir) {
            Ok(shepherd) => record.shepherd = Some(shepherd),
            // Its job was over before we came: it has reported and closed its socket.
            Err(_) if stored_report(&dir).is_some() => {}
            Err(e) => {
                // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort kill of shepherd after failed initial connect
                let _ = child.kill();
                let status = child.wait();
                // A final report may have won the race between the failed
                // connection and the kill. Never replace it with a retry.
                if stored_report(&dir).is_some_and(|r| r.run == run) {
                    return Ok(());
                }
                let how = status.map_or_else(|e| e.to_string(), |s| s.to_string());
                let why = format!("{e}; it ended with {how}{}", said(&dir));
                return Err(io::Error::new(e.kind(), why));
            }
        }
        // The record is not synced. After a power failure the controller sees that the node has
        // booted again, and gives up what the node does not know any more.
        record.process = Some(child);
        Ok(())
    }
}
