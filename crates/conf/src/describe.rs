//! `scontrol show config`.

use purr_core::cluster::{ClusterConfig, EnforceLimits, SelectBy};
use purr_core::spec::MemReq;
use purr_core::time::Span;
use purr_sys::user;

use crate::DaemonConfig;

fn seconds(span: Span) -> String {
    if span.is_unlimited() {
        "UNLIMITED".into()
    } else {
        format!("{} sec", span.secs())
    }
}

/// For settings in which zero stands for never.
pub fn or_never(span: Span) -> String {
    let never = span.is_unlimited();
    seconds(if never { Span::default() } else { span })
}

fn yes(flag: bool) -> String {
    if flag { "yes" } else { "no" }.into()
}

/// `(null)` is what Slurm writes for a setting without a value.
fn or_null(text: Option<String>) -> String {
    text.filter(|t| !t.is_empty()).unwrap_or("(null)".into())
}

fn memory(limit: &str, value: Option<MemReq>) -> (String, String) {
    let (unit, mb) = match value {
        Some(MemReq::PerCpu(mb)) => ("CPU", mb.to_string()),
        Some(MemReq::PerGpu(mb)) => ("GPU", mb.to_string()),
        Some(MemReq::PerNode(mb)) => ("Node", mb.to_string()),
        Some(MemReq::WholeNode) | None => ("Node", "UNLIMITED".into()),
    };
    (format!("{limit}MemPer{unit}"), mb)
}

/// Every setting in effect as (name, value) in Slurm's names and spelling. Those of the
/// daemons are included if `daemon` is given. The settings of `cgroup.conf` come last,
/// starting with `AllowedRAMSpace`.
pub fn describe(cluster: &ClusterConfig, daemon: Option<&DaemonConfig>) -> Vec<(String, String)> {
    let p = &cluster.params;
    let w = &p.weights;
    let n = &p.node;
    let mut out: Vec<(String, String)> = Vec::new();
    let mut set = |name: &str, value: String| out.push((name.to_owned(), value));

    set(
        "AccountingStorageType",
        "accounting_storage/slurmdbd".into(),
    );
    let tres = cluster.gres_types.iter().map(|g| format!(",gres/{g}"));
    let tres = format!("cpu,mem,node,billing{}", tres.collect::<String>());
    set("AccountingStorageTRES", tres);
    set("ClusterName", cluster.name.clone());
    let kill = p.kill_invalid_dep.then(|| "kill_invalid_depend".into());
    set("DependencyParameters", or_null(kill));
    let enforce = match p.enforce {
        EnforceLimits::No => "NO",
        EnforceLimits::Any => "ANY",
        EnforceLimits::All => "ALL",
    };
    set("EnforcePartLimits", enforce.into());
    for (name, programs) in [
        ("Epilog", &n.epilog),
        ("EpilogSlurmctld", &p.ctld_epilog),
        ("Prolog", &n.prolog),
        ("PrologSlurmctld", &p.ctld_prolog),
    ] {
        for (i, program) in programs.iter().enumerate() {
            set(&format!("{name}[{i}]"), program.clone());
        }
    }
    set("FirstJobId", p.first_job.to_string());
    set("GresTypes", or_null(Some(cluster.gres_types.join(","))));
    set("HealthCheckInterval", seconds(n.health_every));
    set("HealthCheckNodeState", "ANY".into());
    set("HealthCheckProgram", or_null(n.health_check.clone()));
    set("JobAcctGatherFrequency", n.sample_every.secs().to_string());
    set("JobAcctGatherType", "jobacct_gather/linux".into());
    set("JobRequeue", u8::from(p.requeue).to_string());
    set("KillWait", seconds(p.kill_wait));
    set("MaxArraySize", p.max_array.to_string());
    set("MaxBatchRequeue", p.max_requeue.to_string());
    set("MaxJobCount", p.max_jobs.to_string());
    set("MaxNodeCount", cluster.nodes.len().to_string());
    set("MinJobAge", seconds(p.min_job_age));
    let over = if p.over_time.is_unlimited() {
        "UNLIMITED".into()
    } else {
        format!("{} min", p.over_time.secs() / 60)
    };
    set("OverTimeLimit", over);
    set("PreemptMode", "OFF".into());
    set("PriorityFavorSmall", yes(w.favor_small));
    let age = w.max_age.secs();
    let (days, hours, mins) = (age / 86_400, age / 3600 % 24, age / 60 % 60);
    let max_age = format!("{days}-{hours:02}:{mins:02}:{:02}", age % 60);
    set("PriorityMaxAge", max_age);
    set("PriorityType", "priority/multifactor".into());
    set("PriorityWeightAge", w.age.to_string());
    set("PriorityWeightJobSize", w.job_size.to_string());
    set("PriorityWeightPartition", w.partition.to_string());
    set("ProctrackType", "proctrack/cgroup".into());
    set("ReturnToService", p.return_to_service.to_string());
    let kill = if p.kill_invalid_dep {
        ",kill_invalid_depend"
    } else {
        ""
    };
    let scheduler = format!("bf_max_job_test={}{kill}", p.reserve_depth);
    set("SchedulerParameters", scheduler);
    set("SchedulerType", "sched/backfill".into());
    set("SelectType", "select/cons_tres".into());
    let unit = match p.select {
        SelectBy::Core => "CR_CORE",
        SelectBy::Cpu => "CR_CPU",
    };
    let with_memory = if p.select_memory { "_MEMORY" } else { "" };
    set("SelectTypeParameters", format!("{unit}{with_memory}"));
    set("SlurmdTimeout", or_never(p.node_timeout));
    set("TaskEpilog", or_null(n.task_epilog.clone()));
    set("TaskPlugin", "task/cgroup,task/affinity".into());
    set("TaskProlog", or_null(n.task_prolog.clone()));
    set("UnkillableStepTimeout", seconds(n.unkillable_after));
    for (name, value) in [memory("Def", p.def_mem), memory("Max", p.max_mem)] {
        set(&name, value);
    }
    if let Some(node) = cluster.nodes.first() {
        set("SlurmdPort", node.port.to_string());
    }
    if let Some(d) = daemon {
        let path = |p: &std::path::PathBuf| p.display().to_string();
        let addr = d.controller_addr.as_ref().map(|a| format!("({a})"));
        let host = format!("{}{}", d.controller_host, addr.unwrap_or_default());
        set("SlurmctldHost[0]", host);
        set("SlurmctldPort", d.controller_port.to_string());
        set("SlurmctldLogFile", or_null(d.ctld_log.as_ref().map(path)));
        set("SlurmdLogFile", or_null(d.node_log.as_ref().map(path)));
        set("SlurmdSpoolDir", path(&d.spool_dir));
        set("StateSaveLocation", path(&d.state_dir));
        let name = d.slurm_user.as_deref().unwrap_or("root");
        let uid = user::by_name(name).map(|u| format!("({})", u.uid));
        set("SlurmUser", format!("{name}{}", uid.unwrap_or_default()));
    }
    out.sort_by_cached_key(|(name, _)| name.to_ascii_lowercase());

    let percent = |value: f32| format!("{value:.1}%");
    for (name, value) in [
        ("AllowedRAMSpace", percent(n.allowed_ram_percent)),
        ("AllowedSwapSpace", percent(n.allowed_swap_percent)),
        ("ConstrainCores", yes(n.constrain_cores)),
        ("ConstrainDevices", yes(n.constrain_devices)),
        ("ConstrainRAMSpace", yes(n.constrain_ram)),
        ("ConstrainSwapSpace", yes(n.constrain_swap)),
    ] {
        out.push((name.to_owned(), value));
    }
    out
}
