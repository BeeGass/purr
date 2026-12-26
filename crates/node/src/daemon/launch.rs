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
fn lacking(launch: &Launch, topology: &Topology, gpus: &[PathBuf]) -> Option<String> {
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
        if device.kind != "gpu" {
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
            facts: self.facts(&launch),
            enforce: None,
            shepherd: None,
            process: None,
            report: None,
            dir,
        };
        if let Err((end, why)) = self.start_run(run, launch, &mut record) {
            log(format!("job {}: {why}", run.job));
            let report = Report {
                run,
                end,
                exit: Exit { code: 1, signal: 0 },
                note: Some(why),
                ..Report::default()
            };
            keep(&record.dir, &report);
            record.report = Some(report.clone());
            self.send(&NodeMsg::Report(Box::new(report)));
        }
        if record.report.is_none() {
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
            guest: info.alloc.guest,
            came: info.started.0,
            cards: Vec::new(),
        };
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
        spool::make_dir(dir, 0o711).map_err(|e| {
            let why = format!("cannot create {}: {e}", dir.display());
            (NodeEnd::BadNode, why)
        })?;
        if self.uid != 0 && record.facts.owner != self.uid {
            let why = "a node daemon without root can only run jobs of its own user";
            return Err((NodeEnd::BadJob, why.to_owned()));
        }
        if let Some(why) = lacking(&launch, &self.topology, &self.gpus) {
            return Err((NodeEnd::BadNode, why));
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
        let order = postcard::to_stdvec(&order).ok();
        let Some(order) = order.filter(|o| o.len() <= LARGEST_ORDER) else {
            let why = "the job's script and environment are too large";
            return Err((NodeEnd::BadJob, why.to_owned()));
        };
        self.start_shepherd(run, &order, record)
            .map_err(|e| (NodeEnd::BadNode, format!("cannot start a shepherd: {e}")))
    }

    fn start_shepherd(&mut self, run: Run, order: &[u8], record: &mut Record) -> io::Result<()> {
        let dir = record.dir.clone();
        spool::write(&dir.join(spool::RECORD), record.facts.write().as_bytes())?;
        spool::write(&dir.join(spool::LAUNCH), order)?;
        // We make the socket, so that connecting to it works from the start and fails only
        // once the shepherd is gone.
        let socket = spool::socket_path(&dir.join(spool::SOCKET))?;
        let listener = UnixListener::bind(&socket.path)?;
        std::fs::set_permissions(&socket.path, std::fs::Permissions::from_mode(0o600))?;
        let mut child = Command::new("/proc/self/exe")
            .arg0("purr")
            .arg("shepherd")
            .arg(&dir)
            .stdin(Stdio::from(OwnedFd::from(listener)))
            .stdout(Stdio::null())
            .stderr(spool::create(&dir.join(spool::LOG), 0o600)?)
            .spawn()?;
        match self.listen_to(run, &dir) {
            Ok(shepherd) => record.shepherd = Some(shepherd),
            // Its job was over before we came: it has reported and closed its socket.
            Err(_) if stored_report(&dir).is_some() => {}
            Err(e) => {
                let _ = child.kill();
                let status = child.wait();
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
