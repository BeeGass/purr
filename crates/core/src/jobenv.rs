//! The `SLURM_*` variables that describe a job.
//!
//! They are read back by scripts, launchers and `srun` itself, so names and formats are
//! exactly Slurm's. What depends on the files of a node, such as the user's name or which GPU
//! is which, is added by the node.

use crate::hostlist;
use crate::msg::RunInfo;
use crate::spec::{DepTerm, Dependency, MemReq, Per};

/// What Slurm calls the end of a job without a time limit: a year after its start.
const UNLIMITED_END: i64 = 365 * 24 * 60 * 60;

/// Writes per-node counts as Slurm does: `8(x2),4`.
pub fn run_length(values: impl IntoIterator<Item = u32>) -> String {
    let mut runs: Vec<(u32, u32)> = Vec::new();
    for v in values {
        match runs.last_mut() {
            Some((last, n)) if *last == v => *n += 1,
            _ => runs.push((v, 1)),
        }
    }
    let written: Vec<String> = runs
        .into_iter()
        .map(|(v, n)| match n {
            1 => v.to_string(),
            _ => format!("{v}(x{n})"),
        })
        .collect();
    written.join(",")
}

/// A dependency as it would be typed.
fn dependency(d: &Dependency) -> String {
    let term = |t: &DepTerm| match t {
        DepTerm::After(job, delay) if delay.0 > 0 => {
            format!("after:{job}+{}", delay.secs() / 60)
        }
        DepTerm::After(job, _) => format!("after:{job}"),
        DepTerm::AfterAny(job) => format!("afterany:{job}"),
        DepTerm::AfterOk(job) => format!("afterok:{job}"),
        DepTerm::AfterNotOk(job) => format!("afternotok:{job}"),
        DepTerm::AfterCorr(job) => format!("aftercorr:{job}"),
        DepTerm::Singleton => "singleton".to_owned(),
    };
    let terms: Vec<String> = d.terms.iter().map(term).collect();
    terms.join(if d.all { "," } else { "?" })
}

/// Variables set for everything that runs in a job: batch scripts, tasks and the shell of
/// `salloc`. `rank` is the position of the node in the job, or `None` on the submitting host,
/// where what concerns one node has no place.
pub fn job_env(info: &RunInfo, rank: Option<usize>) -> Vec<(String, String)> {
    let spec = &info.spec;
    let res = &spec.res;
    let nodes = &info.alloc.nodes;
    let mut env = Vec::new();
    let mut set = |name: &str, value: String| env.push((name.to_owned(), value));

    set("SLURM_JOB_ID", info.run.job.to_string());
    set("SLURM_JOBID", info.run.job.to_string());
    set("SLURM_JOB_NAME", spec.name.clone());
    set("SLURM_CLUSTER_NAME", info.cluster.clone());
    // Whoever submitted it: what the job starts in turn belongs to its scope too.
    if let Some(scope) = &spec.scope {
        set("PURR_SCOPE", scope.clone());
    }
    set("SLURM_JOB_PARTITION", info.partition.clone());
    let names: Vec<&str> = info.peers.iter().map(|p| p.name.as_str()).collect();
    let list = hostlist::compress(&names);
    set("SLURM_JOB_NODELIST", list.clone());
    set("SLURM_NODELIST", list);
    set("SLURM_JOB_NUM_NODES", nodes.len().to_string());
    set("SLURM_NNODES", nodes.len().to_string());
    set(
        "SLURM_JOB_CPUS_PER_NODE",
        run_length(nodes.iter().map(|n| n.cpus)),
    );
    let asked = res.ntasks.is_some() || res.ntasks_per_node.is_some();
    let per_task = res.cpus_per_task.unwrap_or(1).max(1);
    let tasks = nodes
        .iter()
        .map(|n| if asked { n.tasks } else { n.cpus / per_task });
    set("SLURM_TASKS_PER_NODE", run_length(tasks));
    set("SLURM_SUBMIT_DIR", spec.cwd.clone());
    set("SLURM_SUBMIT_HOST", spec.submit_host.clone());
    if let Some(account) = &spec.account {
        set("SLURM_JOB_ACCOUNT", account.clone());
    }
    if let Some(qos) = &spec.qos {
        set("SLURM_JOB_QOS", qos.clone());
    }
    if let Some(reservation) = &res.reservation {
        set("SLURM_JOB_RESERVATION", reservation.clone());
    }
    if let Some(n) = res.ntasks.or_else(|| {
        res.ntasks_per_node
            .map(|per| per.saturating_mul(nodes.len() as u32))
    }) {
        set("SLURM_NTASKS", n.to_string());
        set("SLURM_NPROCS", n.to_string());
    }
    if let Some(n) = res.ntasks_per_node {
        set("SLURM_NTASKS_PER_NODE", n.to_string());
    }
    let mut tres = Vec::new();
    if let Some(n) = res.cpus_per_task {
        set("SLURM_CPUS_PER_TASK", n.to_string());
        tres.push(format!("cpu={n}"));
    }
    for g in res.gres.iter().filter(|g| g.per == Per::Task) {
        let model = g
            .model
            .as_ref()
            .map(|m| format!(":{m}"))
            .unwrap_or_default();
        tres.push(format!("gres/{}{model}={}", g.kind, g.count));
    }
    if !tres.is_empty() {
        set("SLURM_TRES_PER_TASK", tres.join(","));
    }
    for g in res
        .gres
        .iter()
        .filter(|g| g.kind == "gpu" && g.per == Per::Job)
    {
        let model = g
            .model
            .as_ref()
            .map(|m| format!("{m}:"))
            .unwrap_or_default();
        set("SLURM_GPUS", format!("{model}{}", g.count));
    }
    let here = nodes.get(rank.unwrap_or(0)).map_or(0, |n| n.mem_mb);
    match info.mem {
        Some(MemReq::PerCpu(mb)) => set("SLURM_MEM_PER_CPU", mb.to_string()),
        Some(MemReq::PerGpu(mb)) => set("SLURM_MEM_PER_GPU", mb.to_string()),
        Some(MemReq::PerNode(mb)) if mb > 0 => set("SLURM_MEM_PER_NODE", mb.to_string()),
        // All of the node, or whatever the job was given.
        _ if here > 0 => set("SLURM_MEM_PER_NODE", here.to_string()),
        _ => {}
    }
    if res.one_thread_per_core {
        set("SLURM_THREADS_PER_CORE", "1".to_owned());
    }
    if spec.tasks.overcommit {
        set("SLURM_OVERCOMMIT", "1".to_owned());
    }
    if let Some(append) = spec.stdio.append {
        set("SLURM_OPEN_MODE", if append { "a" } else { "t" }.to_owned());
    }
    if let Some(d) = &spec.dependency {
        set("SLURM_JOB_DEPENDENCY", dependency(d));
    }
    if let Some(a) = &info.array {
        for (name, value) in [
            ("SLURM_ARRAY_JOB_ID", a.base.0),
            ("SLURM_ARRAY_TASK_ID", a.task),
            ("SLURM_ARRAY_TASK_COUNT", a.count),
            ("SLURM_ARRAY_TASK_MIN", a.min),
            ("SLURM_ARRAY_TASK_MAX", a.max),
            ("SLURM_ARRAY_TASK_STEP", a.step),
        ] {
            set(name, value.to_string());
        }
    }
    if info.run.attempt > 0 {
        set("SLURM_RESTART_COUNT", info.run.attempt.to_string());
    }

    let Some((alloc, peer)) = rank.and_then(|r| Some((nodes.get(r)?, info.peers.get(r)?))) else {
        return env;
    };
    set("SLURM_CPUS_ON_NODE", alloc.cpus.to_string());
    set("SLURM_JOB_UID", spec.cred.uid.to_string());
    set("SLURM_JOB_GID", spec.cred.gid.to_string());
    let start = info.started.secs();
    set("SLURM_JOB_START_TIME", start.to_string());
    let length = if info.limit.is_unlimited() {
        UNLIMITED_END
    } else {
        info.limit.secs()
    };
    set(
        "SLURM_JOB_END_TIME",
        start.saturating_add(length).to_string(),
    );
    set("SLURMD_NODENAME", peer.name.clone());
    set("SLURM_TOPOLOGY_ADDR", peer.name.clone());
    set("SLURM_TOPOLOGY_ADDR_PATTERN", "node".to_owned());
    env
}

#[cfg(test)]
mod tests;
