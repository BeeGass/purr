//! `scontrol show config`.

use purr_core::acct::ResetPeriod;
use purr_core::cluster::{ClusterConfig, EnforceLimits, SelectBy};
use purr_core::spec::MemReq;
use purr_core::time::Span;
use purr_core::topology::Plugin;
use purr_sys::user;

use crate::DaemonConfig;

/// Scheduler settings reported by the controller and the configuration checker.
#[must_use]
pub fn scheduler_parameters(p: &purr_core::cluster::Params) -> String {
    let mut values = format!(
        "bf_max_job_test={},max_switch_wait={}",
        p.reserve_depth,
        p.max_switch_wait.secs()
    );
    if p.kill_invalid_dep {
        values.push_str(",kill_invalid_depend");
    }
    if p.allow_zero_lic {
        values.push_str(",allow_zero_lic");
    }
    if p.spec_cores_first {
        values.push_str(",spec_cores_first");
    }
    if p.enable_user_top {
        values.push_str(",enable_user_top");
    }
    values
}

fn seconds(span: Span) -> String {
    if span.is_unlimited() {
        "UNLIMITED".into()
    } else {
        format!("{} sec", span.secs())
    }
}

/// For settings in which zero stands for never.
#[must_use]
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

/// A sorted set of exit codes in the same syntax as `RequeueExit`.
#[must_use]
pub fn exit_codes(codes: &[u8]) -> String {
    let mut ranges = Vec::new();
    let mut codes = codes.iter().copied().peekable();
    while let Some(first) = codes.next() {
        let mut last = first;
        while let Some(next) = codes.next_if(|n| last.checked_add(1) == Some(*n)) {
            last = next;
        }
        ranges.push(if first == last {
            first.to_string()
        } else {
            format!("{first}-{last}")
        });
    }
    or_null(Some(ranges.join(",")))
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

/// A span as `D-HH:MM:SS`.
fn days(span: Span) -> String {
    let secs = span.secs();
    let (days, hours, mins) = (secs / 86_400, secs / 3600 % 24, secs / 60 % 60);
    format!("{days}-{hours:02}:{mins:02}:{:02}", secs % 60)
}

/// What the configuration says about accounts and fair share, in Slurm's names and in the
/// order `scontrol show config` lists them.
#[must_use]
pub fn accounting_settings(cluster: &ClusterConfig) -> Vec<(&'static str, String)> {
    let mut out = Vec::new();
    let mut set = |name, value| out.push((name, value));
    let policy = &cluster.params.accounting;
    let w = &cluster.params.weights;
    let enforce = policy.enforce;
    let enforced = [
        (enforce.associations, "associations"),
        (enforce.limits, "limits"),
        (enforce.qos, "qos"),
        (enforce.safe, "safe"),
    ];
    let listed = |all: &[(bool, &str)]| {
        let on = all.iter().filter(|(on, _)| *on).map(|(_, name)| *name);
        on.collect::<Vec<_>>().join(",")
    };
    let enforced = listed(&enforced);
    let enforced = Some(enforced).filter(|e| !e.is_empty());
    set(
        "AccountingStorageEnforce",
        enforced.unwrap_or("none".into()),
    );
    set("FairShareDampeningFactor", policy.dampening.to_string());
    let calc = policy.calc_period.secs();
    let calc = format!("{:02}:{:02}:{:02}", calc / 3600, calc / 60 % 60, calc % 60);
    set("PriorityCalcPeriod", calc);
    set("PriorityDecayHalfLife", days(policy.half_life));
    let flags = policy.flags;
    let flags = [
        (flags.accrue_always, "ACCRUE_ALWAYS"),
        (flags.max_tres, "MAX_TRES"),
        (flags.classic_fair_share, "NO_FAIR_TREE"),
        (flags.raw_assoc, "NO_NORMAL_ASSOC"),
        (flags.raw_partition, "NO_NORMAL_PART"),
        (flags.raw_qos, "NO_NORMAL_QOS"),
        (flags.raw_tres, "NO_NORMAL_TRES"),
        (flags.small_relative_to_time, "SMALL_RELATIVE_TO_TIME"),
    ];
    set("PriorityFlags", listed(&flags));
    let reset = match policy.reset {
        ResetPeriod::None => "NONE",
        ResetPeriod::Now => "NOW",
        ResetPeriod::Daily => "DAILY",
        ResetPeriod::Weekly => "WEEKLY",
        ResetPeriod::Monthly => "MONTHLY",
        ResetPeriod::Quarterly => "QUARTERLY",
        ResetPeriod::Yearly => "YEARLY",
    };
    set("PriorityUsageResetPeriod", reset.into());
    set("PriorityWeightAssoc", w.assoc.to_string());
    set("PriorityWeightFairShare", w.fairshare.to_string());
    set("PriorityWeightQOS", w.qos.to_string());
    let tres = policy.tres_weights.iter();
    let tres = tres.map(|(name, weight)| format!("{name}={weight}"));
    let tres = tres.collect::<Vec<_>>().join(",");
    set("PriorityWeightTRES", or_null(Some(tres)));
    out
}

/// Every setting in effect as (name, value) in Slurm's names and spelling. Those of the
/// daemons are included if `daemon` is given. The settings of `cgroup.conf` come last,
/// starting with `AllowedRAMSpace`.
#[must_use]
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
    let licenses = p.licenses.iter().map(|l| format!(",license/{}", l.0));
    let tres = format!(
        "cpu,mem,node,billing{}",
        tres.chain(licenses).collect::<String>()
    );
    set("AccountingStorageTRES", tres);
    for domain in &p.budgets {
        set("Budget", domain.describe());
    }
    for pool in &p.node.memory_pools {
        set("CxlPool", pool.describe());
    }
    if let Some(market) = p.market {
        set("Credits", market.describe());
    }
    set("ClusterName", cluster.name.clone());
    // Those of slurm.conf, as Slurm names them; `Plugin=` lines of purr.conf are not its.
    for (name, kind) in [
        ("CliFilterPlugins", "cli_filter/"),
        ("JobSubmitPlugins", "job_submit/"),
    ] {
        let named = p.plugins.iter().filter_map(|x| x.name.strip_prefix(kind));
        set(name, or_null(Some(named.collect::<Vec<_>>().join(","))));
    }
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
    set(
        "RequireTenant",
        if n.require_tenant { "yes" } else { "no" }.into(),
    );
    set("RebootProgram", or_null(n.reboot_program.clone()));
    set("ResumeTimeout", n.resume_timeout.unwrap_or(60).to_string());
    if let Some(policy) = &n.soak {
        set("Soak", crate::soak_settings(policy));
    }
    set("JobAcctGatherFrequency", n.sample_every.secs().to_string());
    if let Some(path) = &n.oci_runtime {
        set("OciRuntime", path.clone());
    }
    set("JobAcctGatherType", "jobacct_gather/linux".into());
    set("JobRequeue", u8::from(p.requeue).to_string());
    if let Some(path) = &p.mail_program {
        set("MailProg", path.clone());
    }
    if let Some(domain) = &p.mail_domain {
        set("MailDomain", domain.clone());
    }
    set("KillWait", seconds(p.kill_wait));
    if let Some(floor) = n.shepherd_grace_floor {
        set("ShepherdGraceFloor", format!("{}ms", floor.0));
    }
    let licenses = p.licenses.iter().map(|(name, n)| format!("{name}:{n}"));
    set(
        "Licenses",
        or_null(Some(licenses.collect::<Vec<_>>().join(","))),
    );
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
    let preempt_mode = if p.preempt_gang {
        format!("{},GANG", p.preempt_mode.name())
    } else {
        p.preempt_mode.name().into()
    };
    set("PreemptMode", preempt_mode);
    if p.reclaim_licenses {
        set("PreemptParameters", "reclaim_licenses".into());
    }
    set("PreemptType", p.preempt_type.name().into());
    set("PreemptExemptTime", days(p.preempt_exempt));
    if p.preempt_gang || p.scheduler_time_slice != Span(0) {
        set("SchedulerTimeSlice", seconds(p.scheduler_time_slice));
    }
    if p.scron_enabled {
        set("ScronParameters", "enable".into());
    }
    set("PriorityFavorSmall", yes(w.favor_small));
    set("PriorityMaxAge", days(w.max_age));
    for (name, value) in accounting_settings(cluster) {
        set(name, value);
    }
    set("PriorityType", "priority/multifactor".into());
    set("PriorityWeightAge", w.age.to_string());
    set("PriorityWeightJobSize", w.job_size.to_string());
    set("PriorityWeightPartition", w.partition.to_string());
    set("ProctrackType", "proctrack/cgroup".into());
    set("RequeueExit", exit_codes(&p.requeue_exit));
    set("RequeueExitHold", exit_codes(&p.requeue_exit_hold));
    set("ReturnToService", p.return_to_service.to_string());
    set("SchedulerParameters", scheduler_parameters(p));
    set("AllowSpecResourcesUsage", yes(p.allow_spec_resources_usage));
    set("SchedulerType", "sched/backfill".into());
    set("SelectType", "select/cons_tres".into());
    let unit = match p.select {
        SelectBy::Core => "CR_CORE",
        SelectBy::Cpu => "CR_CPU",
    };
    let with_memory = if p.select_memory { "_MEMORY" } else { "" };
    let also = [
        (p.lln, ",CR_LLN"),
        (p.pack_nodes, ",CR_PACK_NODES"),
        (p.one_task_per_core, ",CR_ONE_TASK_PER_CORE"),
    ];
    let also: String = also.iter().filter(|a| a.0).map(|a| a.1).collect();
    set("SelectTypeParameters", format!("{unit}{with_memory}{also}"));
    let optional = cluster.topology.optional.then(|| "TopoOptional".into());
    set("TopologyParam", or_null(optional));
    let plugin = match cluster.topology.plugin {
        Plugin::Flat => "topology/flat",
        Plugin::Tree => "topology/tree",
        Plugin::Block => "topology/block",
    };
    set("TopologyPlugin", plugin.into());
    set("SlurmdTimeout", or_never(p.node_timeout));
    let namespace = if n.private_tmp.is_some() {
        "namespace/tmpfs"
    } else {
        "namespace/none"
    };
    set("NamespaceType", namespace.to_owned());
    set("TaskEpilog", or_null(n.task_epilog.clone()));
    set("TaskPlugin", "task/cgroup,task/affinity".into());
    set("TaskProlog", or_null(n.task_prolog.clone()));
    if n.trace_phases {
        set("TracePhases", yes(n.trace_phases));
    }
    if let Some(window) = p.undo_window {
        set("UndoWindow", seconds(window));
    }
    set("UnkillableStepTimeout", seconds(n.unkillable_after));
    if let Some(cpus) = p.def_cpu_per_gpu {
        set("DefCpuPerGPU", cpus.to_string());
    }
    for (name, value) in [memory("Def", p.def_mem), memory("Max", p.max_mem)] {
        set(&name, value);
    }
    if let Some(node) = cluster.nodes.first() {
        set("SlurmdPort", node.port.to_string());
    }
    if let Some(d) = daemon {
        set("CommitMode", d.commit_mode.name().into());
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
