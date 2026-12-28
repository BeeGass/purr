//! The records of `scontrol show`. Each is a list of lines; the caller indents them or joins
//! them into one.

use std::fmt::Write as _;

use purr_core::acct::Enforce;
use purr_core::cluster::{ClusterConfig, EnforceLimits, PartitionConfig, PartitionState, SelectBy};
use purr_core::job::{Job, NodeAlloc, Step, StepId};
use purr_core::msg::GpuUse;
use purr_core::outcome;
use purr_core::spec::{JobKind, MemReq, Per};
use purr_core::time::{Span, Time};
use purr_core::view::{ClusterView, NodeView};

use crate::facts::{self, Facts, People, Row, Stream};
use crate::json::{Json, Num};
use crate::nodes::{self, State};
use crate::{jobjson, limits, sinfo, text};

fn or_null(value: impl Into<String>) -> String {
    let value = value.into();
    if value.is_empty() {
        "(null)".to_owned()
    } else {
        value
    }
}

fn at(t: Option<Time>, none: &str) -> String {
    t.map_or_else(|| none.to_owned(), text::timestamp)
}

fn yes(b: bool) -> &'static str {
    if b { "YES" } else { "NO" }
}

/// `scontrol show job`; `details` is `-d`.
pub(super) fn job(row: &Row<'_>, facts: &Facts<'_>, details: bool) -> Vec<String> {
    let job = row.job;
    let spec = &*job.spec;
    let now = facts.view.now;
    let batch = spec.kind == JobKind::Batch;
    let asked = facts.asked(job);
    let mut out = Vec::new();

    let id = match (job.array, &row.folded) {
        (None, _) => format!("JobId={}", job.id),
        (Some(a), folded) => {
            let limit = facts.throttle(job);
            let (id, tasks) = match folded {
                Some((tasks, _)) => (a.base, text::task_set(tasks, limit, 0)),
                None => (job.id, a.task.to_string()),
            };
            let limit = limit.map_or(String::new(), |k| format!(" ArrayTaskThrottle={k}"));
            format!(
                "JobId={id} ArrayJobId={} ArrayTaskId={tasks}{limit}",
                a.base
            )
        }
    };
    out.push(format!("{id} JobName={}", spec.name));
    let (uid, gid) = (spec.cred.uid, spec.cred.gid);
    let (user, group) = (facts.user(uid), facts.people.group(gid));
    out.push(format!(
        "UserId={user}({uid}) GroupId={group}({gid}) MCS_label=N/A"
    ));
    out.push(format!(
        "Priority={} Nice={} Account={} QOS={}",
        facts::priority(job),
        spec.nice,
        or_null(spec.account.as_deref().unwrap_or_default()),
        facts::qos(job),
    ));
    out.push(format!(
        "JobState={} Reason={} Dependency={}",
        facts::state(job).0,
        facts::reason(job).replace(' ', "_"),
        or_null(facts.dependency(job)),
    ));
    let requeue = spec
        .requeue
        .unwrap_or_else(|| facts.config.is_none_or(|c| c.params.requeue));
    out.push(format!(
        "Requeue={} Restarts={} BatchFlag={} Reboot=0 ExitCode={}",
        u8::from(requeue),
        job.attempt,
        u8::from(batch),
        text::exit_pair(job.exit),
    ));
    if details {
        let derived = text::exit_pair(facts::derived_exit(job));
        out.push(format!("DerivedExitCode={derived}"));
    }
    let ran = job.elapsed(now).secs();
    out.push(format!(
        "RunTime={} TimeLimit={} TimeMin={}",
        text::long_duration(ran),
        text::long_limit(job.limit),
        spec.res
            .time_min()
            .map_or_else(|| "N/A".to_owned(), text::long_limit),
    ));
    let eligible = at(facts.eligible(job), "Unknown");
    let submit = text::timestamp(job.submit);
    out.push(format!("SubmitTime={submit} EligibleTime={eligible}"));
    let accrue = at(job.accrue_time(), "Unknown");
    out.push(format!("AccrueTime={accrue}"));
    if job.accrual.is_some() {
        out.push(format!("AccruedSeconds={}", job.accrued(now).secs()));
    }
    out.push(format!(
        "StartTime={} EndTime={} Deadline={}",
        at(facts.start(job), "Unknown"),
        at(facts.end(job), "Unknown"),
        at(spec.deadline, "N/A"),
    ));
    out.push(format!(
        "SuspendTime={} SecsPreSuspend={} LastSchedEval={} Scheduler=Main",
        at(job.suspended, "None"),
        job.suspended.map_or(0, |_| ran),
        text::timestamp(job.start.unwrap_or(now)),
    ));
    let host = or_null(spec.submit_host.as_str());
    out.push(format!(
        "Partition={} AllocNode:Sid={host}:0",
        facts.partitions(job)
    ));
    out.push(format!(
        "ReqNodeList={} ExcNodeList={}",
        or_null(text::node_list(&spec.res.nodelist)),
        or_null(text::node_list(&spec.res.exclude)),
    ));
    let planned = facts.planned_node(job);
    let planned = planned.map_or(String::new(), |n| format!(" SchedNodeList={n}"));
    out.push(format!("NodeList={}{planned}", facts.node_list(job)));
    if let Some(host) = facts.batch_host(job) {
        out.push(format!("BatchHost={host}"));
    }
    let mut count = facts.nodes(job).to_string();
    let most = spec.res.max_nodes.filter(|n| *n > asked.nodes);
    if let Some(most) = most.filter(|_| job.alloc.is_none()) {
        count = format!("{count}-{most}");
    }
    let minimum = spec.res.node_minimum();
    let topology = if minimum.sockets == 0 && minimum.cores == 0 && minimum.threads == 0 {
        "0:*:*".to_owned()
    } else {
        facts::topology(job)
    };
    out.push(format!(
        "NumNodes={count} NumCPUs={} NumTasks={} CPUs/Task={} ReqB:S:C:T=0:{topology}",
        facts.cpus(job),
        facts.tasks(job),
        asked.cpus_per_task,
    ));
    out.push(format!(
        "ReqTRES={}",
        facts.requested(job).listing(true, true)
    ));
    let held = job.alloc.as_ref().map(|a| facts.held(a));
    let alloc = held.as_ref().map(|t| t.listing(true, true));
    out.push(format!("AllocTRES={}", or_null(alloc.unwrap_or_default())));
    let core = if spec.res.one_thread_per_core {
        "1"
    } else {
        "*"
    };
    let socket = spec
        .res
        .socket_placement()
        .filter(|s| s.tasks > 0)
        .map_or_else(|| "*".to_owned(), |s| s.tasks.to_string());
    let special = spec.res.specialization().map_or_else(
        || "CoreSpec=*".to_owned(),
        |r| format!("{}={}", r.name(), r.count()),
    );
    out.push(format!(
        "Socks/Node=* NtasksPerN:B:S:C={}:0:{socket}:{core} {special}",
        spec.res.ntasks_per_node.unwrap_or(0),
    ));
    if let (true, Some(held), Some(alloc)) = (details, held, &job.alloc) {
        let gres = held.gres.iter().map(|(kind, n)| {
            let kind = kind.strip_prefix("gres/").unwrap_or(kind);
            format!("{kind}:{n}")
        });
        let gres = gres.collect::<Vec<_>>().join(",");
        out.push(format!("JOB_GRES={}", or_null(gres)));
        // Nodes that were given the same share a line.
        let mut alike: Vec<(String, Vec<&str>)> = Vec::new();
        for node in &alloc.nodes {
            let threads = facts.view.threads.get(node.node.idx());
            let threads = u32::from(threads.copied().unwrap_or(1).max(1));
            let cpus = node
                .cores
                .iter()
                .flat_map(|core| (0..threads).map(move |t| core as u32 * threads + t));
            let cpus: Vec<u32> = node.application.as_ref().map_or_else(
                || cpus.take(node.cpus as usize).collect(),
                |m| m.iter().map(|i| i as u32).collect(),
            );
            // A job that is over no longer holds devices.
            let devices = if job.state.is_final() {
                String::new()
            } else {
                jobjson::gres_detail(node, facts)
            };
            let cpus = text::number_set(&cpus);
            let what = format!("CPU_IDs={cpus} Mem={} GRES={devices}", node.mem_mb);
            let name = facts.view.names.nodes.get(node.node.idx());
            let name = name.map_or("", String::as_str);
            match alike.iter_mut().find(|a| a.0 == what) {
                Some(a) => a.1.push(name),
                None => alike.push((what, vec![name])),
            }
        }
        for (what, names) in alike {
            out.push(format!("  Nodes={} {what}", text::node_list(&names)));
        }
    }
    let (per_cpu, memory) = facts.min_memory(job);
    let per = if per_cpu { "CPU" } else { "Node" };
    let memory = if memory == 0 {
        "0".to_owned()
    } else {
        text::mem(memory)
    };
    out.push(format!(
        "MinCPUsNode={} MinMemory{per}={memory} MinTmpDiskNode={}",
        asked.node_cpus,
        if minimum.tmp_mb == 0 {
            "0".to_owned()
        } else {
            text::mem(minimum.tmp_mb)
        }
    ));
    let features = spec.res.constraint.as_ref().map(ToString::to_string);
    out.push(format!(
        "Features={} DelayBoot=00:00:00",
        or_null(features.unwrap_or_default())
    ));
    if let Some(prefer) = spec.res.prefer() {
        out.push(format!("Prefer={prefer}"));
    }
    if let Some(reservation) = &spec.res.reservation {
        out.push(format!("Reservation={reservation}"));
    }
    let shares = if spec.res.exclusive { "NO" } else { "OK" };
    out.push(format!(
        "OverSubscribe={shares} Contiguous={} Licenses={} LicensesAlloc={} Network=(null)",
        u8::from(spec.res.contiguous()),
        or_null(spec.res.licenses().unwrap_or_default().to_owned()),
        or_null(facts::licenses_held(job).unwrap_or_default()),
    ));
    out.push(format!(
        "Command={}",
        or_null(facts::command(job).unwrap_or_default())
    ));
    if !spec.submit_line.is_empty() {
        out.push(format!("SubmitLine={}", spec.submit_line));
    }
    if let Some((most, wait)) = facts.switches(job) {
        let wait = text::long_duration(wait.secs());
        out.push(format!("Switches={most}@{wait}"));
    }
    if spec.res.spread() {
        out.push("SpreadJob=Yes".to_owned());
    }
    if let Some(segment) = spec.res.segment() {
        out.push(format!("SegmentSize={segment}"));
    }
    if let Some(profile) = spec.res.hardware_profile() {
        out.push(format!("HardwareProfile={profile}"));
    }
    if let Some(policy) = &spec.tenant {
        out.push(format!("Tenant={policy}"));
    }
    let capacity = facts::declared_capacity(job)
        .map(|(key, _, n)| format!("{key}={n}"))
        .collect::<Vec<_>>();
    if !capacity.is_empty() {
        out.push(capacity.join(" "));
    }
    if let Some(price) = job.spec.price() {
        let mut line = format!(
            "CreditRate={} CreditReservation={}",
            price.rate, price.reserve
        );
        if let Some(end) = job.end {
            let cost = price.debit(job.elapsed(end));
            let _ = write!(
                line,
                " CreditsSpent={cost} CreditsRefunded={}",
                price.reserve - cost
            );
        }
        out.push(line);
    }
    if let Some(c) = spec.res.gpu_consent() {
        out.push(format!("GpuSharing={}", c.class.name()));
    }
    out.push(format!("WorkDir={}", spec.cwd));
    if let Some(plan) = &spec.mail {
        let events = plan
            .events
            .iter()
            .map(|k| k.name())
            .collect::<Vec<_>>()
            .join(",");
        out.push(format!(
            "MailUser={} MailType={events}",
            plan.recipient.as_deref().unwrap_or("(private)")
        ));
    }
    if let Some(bundle) = &spec.oci {
        out.push(format!(
            "Container={} ContainerId={}",
            bundle.path,
            bundle.id.as_deref().unwrap_or("(generated)")
        ));
    }
    if let Some(comment) = &spec.comment {
        out.push(format!("Comment={comment}"));
    }
    if let Some(scope) = &spec.scope {
        out.push(format!("Scope={scope}"));
    }
    if let Some(key) = &spec.key {
        out.push(format!("Key={key}"));
    }
    let labels = spec.labels.iter();
    let labels = labels.filter(|l| !l.0.starts_with(outcome::PREFIX));
    let labels: Vec<String> = labels
        .map(|(name, value)| format!("{name}={value}"))
        .collect();
    if !labels.is_empty() {
        out.push(format!("Labels={}", labels.join(",")));
    }
    let found: Vec<String> = outcome::of(&spec.labels)
        .map(|(name, value)| format!("{name}={value}"))
        .collect();
    if !found.is_empty() {
        out.push(format!("Outcome={}", found.join(",")));
    }
    if batch {
        for (name, stream) in [
            ("StdErr", Stream::Err),
            ("StdIn", Stream::In),
            ("StdOut", Stream::Out),
        ] {
            let pattern = facts::stream_pattern(job, stream);
            out.push(format!("{name}={}", facts.expand(job, &pattern)));
        }
        // Like Slurm, say nothing about a job that left it at "keep waiting".
        let default = facts.config.is_some_and(|c| c.params.kill_invalid_dep);
        if let Some(kill) = spec.kill_on_invalid_dep.or(default.then_some(true)) {
            let kill = if kill { "Yes" } else { "No" };
            out.push(format!("KillOnInvalidDependent={kill}"));
        }
    }
    for (name, value) in [
        ("TresPerJob", facts::gres_per(job, Per::Job)),
        ("TresPerNode", facts::gres_per(job, Per::Node)),
        ("TresPerSocket", facts::tres_per_socket(job)),
        ("TresPerTask", facts::tres_per_task(job)),
    ] {
        if !value.is_empty() {
            out.push(format!("{name}={value}"));
        }
    }
    out
}

/// `scontrol show step`.
pub(super) fn step(job: &Job, step: &Step, facts: &Facts<'_>) -> Vec<String> {
    let of = job
        .array
        .map_or_else(|| job.id.to_string(), |a| format!("{}_{}", a.base, a.task));
    let (id, nodes) = match step.id {
        StepId::Batch => (
            "batch".to_owned(),
            facts.batch_host(job).unwrap_or_default().to_owned(),
        ),
        StepId::Num(n) => (n.to_string(), facts.node_list(job)),
    };
    let tres = job.alloc.as_ref().map(|a| {
        let mut tres = facts.held(a);
        tres.cpu = step.cpus.into();
        tres.node = step.nodes.into();
        tres.listing(true, true)
    });
    vec![
        format!(
            "StepId={of}.{id} UserId={} StartTime={} TimeLimit=UNLIMITED",
            job.spec.cred.uid,
            text::timestamp(step.start),
        ),
        format!(
            "State={} Partition={} NodeList={nodes}",
            step.state.name(),
            facts.partitions(job)
        ),
        format!(
            "Nodes={} CPUs={} Tasks={} Name={} Network=(null)",
            step.nodes, step.cpus, step.tasks, step.name
        ),
        format!("TRES={}", tres.unwrap_or_default()),
        "ResvPorts=(null)".to_owned(),
        "CPUFreqReq=Default".to_owned(),
        format!("SrunHost:Pid={}:0", or_null(job.spec.submit_host.as_str())),
    ]
}

/// `GpuBusy=..`: what the GPUs of a running job are measured to do, over all its nodes.
pub(super) fn gpu_line(job: &Job, cluster: &ClusterView) -> Option<String> {
    let run = job.run();
    let nodes = job.alloc.iter().flat_map(|a| &a.nodes);
    let measured = |held: &NodeAlloc| {
        let node = cluster.nodes.iter().find(|n| n.node == held.node)?;
        let used = node.gpus.as_ref()?.runs.iter().find(|u| u.run == run)?;
        Some((used, held.devices.len()))
    };
    let uses: Vec<(&GpuUse, usize)> = nodes.filter_map(measured).collect();
    let idle = uses.iter().map(|u| u.0.idle).min()?;
    let cards: usize = uses.iter().map(|u| u.1).sum();
    let busy: usize = uses.iter().map(|(u, n)| usize::from(u.busy) * n).sum();
    let memory = uses.iter().flat_map(|u| &u.0.memory);
    let (used, peak) = memory.fold((0, 0), |sum, m| (sum.0 + m.used_mb, sum.1 + m.peak_mb));
    let stopped = if uses.iter().any(|u| u.0.frozen) {
        " GpuStopped=Yes"
    } else {
        ""
    };
    Some(format!(
        "GpuBusy={}% GpuMem={} GpuMemPeak={} GpuIdle={}{stopped}",
        busy / cards.max(1),
        text::mem(used),
        text::mem(peak),
        text::long_duration(idle.secs())
    ))
}

/// What a node cannot hold jobs to, though its configuration may ask for it.
fn not_enforced(node: &NodeView) -> Vec<&'static str> {
    let Some(hardware) = &node.hardware else {
        return Vec::new();
    };
    let can = hardware.enforcement;
    let all = [
        (can.memory, "memory"),
        (can.cores, "cores"),
        (can.cpu_time, "cpu_time"),
        (can.devices, "devices"),
    ];
    all.into_iter().filter(|c| !c.0).map(|c| c.1).collect()
}

fn specialized_cpus(cfg: &purr_core::cluster::NodeConfig) -> String {
    let width = u32::from(cfg.threads_per_core);
    let mut ids = cfg
        .specialized
        .iter()
        .flat_map(|i| *i * width..(*i + 1) * width)
        .collect::<Vec<_>>();
    ids.sort_unstable();
    text::number_set(&ids)
}

/// `scontrol show node`; `details` is `-d`.
pub(super) fn node(
    node: &NodeView,
    view: &ClusterView,
    partitions: &[&str],
    details: bool,
    people: &People,
) -> Vec<String> {
    let config = &*node.config;
    let hardware = node.hardware.as_deref();
    let arch = hardware.map_or(String::new(), |h| format!(" Arch={}", h.arch));
    let cpus = config.cpus();
    let mut out = vec![
        format!(
            "NodeName={}{arch} CoresPerSocket={} ",
            config.name, config.cores_per_socket
        ),
        format!(
            "CPUAlloc={} CPUEfctv={} CPUTot={cpus} CPULoad={:.2}",
            node.alloc_cpus,
            config.usable_cpus(),
            f64::from(node.load) / 100.0
        ),
    ];
    if !config.specialized.is_empty() {
        out.push(format!(
            "CoreSpecCount={} CPUSpecList={}",
            config.specialized.len(),
            specialized_cpus(config)
        ));
    }
    let features = or_null(config.features.join(","));
    out.push(format!("AvailableFeatures={features}"));
    out.push(format!("ActiveFeatures={features}"));
    let gres = nodes::gres(config);
    let has_gres = !gres.is_empty();
    out.push(format!("Gres={}", or_null(gres)));
    if details && has_gres {
        out.push("GresDrain=N/A".to_owned());
        out.push(format!("GresUsed={}", nodes::gres_used(node)));
    }
    // Daemons of one cluster run one version.
    let version = hardware.map_or("", |_| concat!(" Version=", env!("CARGO_PKG_VERSION")));
    out.push(format!(
        "NodeAddr={} NodeHostName={}{version}",
        config.addr, config.hostname
    ));
    if let Some(h) = hardware {
        out.push(format!("OS=Linux {} ", h.os));
    }
    let free = hardware.map_or_else(|| "N/A".to_owned(), |_| node.free_mem_mb.to_string());
    out.push(format!(
        "RealMemory={} AllocMem={} FreeMem={free} Sockets={} Boards=1",
        config.mem_mb, node.alloc_mem_mb, config.sockets
    ));
    out.push(format!(
        "State={} ThreadsPerCore={} TmpDisk={} Weight={} Owner=N/A MCS_label=N/A",
        State::in_view(node, view).list().join("+"),
        config.threads_per_core,
        config.tmp_mb,
        config.weight
    ));
    if let Some((after, issued)) = node.reboot {
        use purr_core::reboot::After;
        let next = match after {
            After::Down => "DOWN",
            After::Resume => "RESUME",
            After::Preserve => "PRESERVE",
        };
        out.push(format!(
            "Reboot={} NextState={next}",
            if issued { "ISSUED" } else { "REQUESTED" }
        ));
    }
    if !partitions.is_empty() {
        out.push(format!("Partitions={} ", partitions.join(",")));
    }
    out.push(format!(
        "BootTime={} SlurmdStartTime={}",
        at(hardware.map(|h| h.booted), "None"),
        at(node.seen, "None")
    ));
    out.push("LastBusyTime=Unknown ResumeAfterTime=None".to_owned());
    let configured = nodes::configured(config).listing(false, true);
    out.push(format!("CfgTRES={configured}"));
    let allocated = nodes::allocated(node).listing(false, false);
    out.push(format!("AllocTRES={allocated}"));
    out.push("CurrentWatts=0 AveWatts=0".to_owned());
    if let Some(health) = node.health {
        let result = match health.result {
            Ok(v) => format!(
                "OK TempMilliC={} AvailableMiB={} Carrier={}",
                v.milli_c, v.free_mib, v.carrier
            ),
            Err(fault) => format!("{fault:?}"),
        };
        out.push(format!(
            "HealthAt={} Check={:?} Health={result}",
            text::timestamp(health.at),
            health.occasion
        ));
    }
    let gpus = config.devices.iter().enumerate();
    for (index, (at, _)) in gpus.filter(|(_, d)| d.kind == "gpu").enumerate() {
        let report = node.gpus.as_ref();
        let Some(s) = report.and_then(|r| r.devices.get(at).copied().flatten()) else {
            continue;
        };
        let slowed = if s.slowed { " GpuSlowed=Yes" } else { "" };
        out.push(format!(
            "GpuIndex={index} GpuBusy={}% GpuGuestBusy={}% GpuMem={}/{} GpuTemp={}C{slowed}",
            u16::from(s.owners) + u16::from(s.guests),
            s.guests,
            text::mem(s.used_mb),
            text::mem(s.mem_mb),
            s.temp
        ));
    }
    if let Some(reason) = &node.status.reason {
        let user = people.user(reason.uid);
        let when = text::timestamp(reason.at);
        out.push(format!("Reason={} [{user}@{when}]", reason.text));
    }
    if let Some(reservation) = nodes::kept(view, node) {
        out.push(format!("ReservationName={}", reservation.name));
    }
    let missing = not_enforced(node);
    if !missing.is_empty() {
        out.push(format!("NotEnforced={}", missing.join(",")));
    }
    out
}

/// An element of `nodes` in `scontrol show node --json`.
pub(crate) fn node_json(
    j: &mut Json,
    node: &NodeView,
    view: &ClusterView,
    partitions: &[&str],
    people: &People,
) {
    let config = &*node.config;
    let hardware = node.hardware.as_deref();
    let reason = node.status.reason.as_ref();
    let secs = |t: Option<Time>| Num::from(Some(t.map_or(0, Time::secs)));
    let zero = || Num::from(Some(0));
    let features = || config.features.iter().map(String::as_str);
    j.str("architecture", hardware.map_or("", |h| &h.arch));
    j.str("burstbuffer_network_address", "");
    j.raw("boards", 1);
    j.num("boot_time", secs(hardware.map(|h| h.booted)));
    j.num("tls_cert_last_renewal", zero());
    j.arr("cert_flags", |_| {});
    j.str("cluster_name", "");
    j.raw("cores", config.cores_per_socket);
    j.raw("specialized_cores", config.specialized.len());
    j.raw("cpu_binding", 0);
    j.raw("cpu_load", node.load);
    j.num("free_mem", hardware.map(|_| node.free_mem_mb as i64));
    if let Some(health) = node.health {
        j.obj("health", |j| {
            j.raw("observed_at_ms", health.at.0);
            j.str("check", &format!("{:?}", health.occasion));
            j.raw("ok", health.result.is_ok());
            match health.result {
                Ok(v) => {
                    j.raw("temperature_millicelsius", v.milli_c);
                    j.raw("free_mib", v.free_mib);
                    j.raw("carrier", v.carrier);
                }
                Err(fault) => j.str("fault", &format!("{fault:?}")),
            }
        });
    }
    j.raw("cpus", config.cpus());
    j.raw("effective_cpus", config.usable_cpus());
    j.str("specialized_cpus", &specialized_cpus(config));
    j.obj("energy", |j| {
        j.raw("average_watts", 0);
        j.raw("base_consumed_energy", 0);
        j.raw("consumed_energy", 0);
        j.num("current_watts", zero());
        j.raw("previous_consumed_energy", 0);
        j.raw("last_collected", 0);
    });
    j.obj("external_sensors", |_| {});
    j.str("extra", "");
    j.obj("power", |_| {});
    j.strs("features", features());
    j.strs("active_features", features());
    j.str("gpu_spec", "");
    j.str("gres", &nodes::gres(config));
    j.str("gres_drained", "N/A");
    j.str("gres_used", &nodes::gres_used(node));
    j.str("instance_id", "");
    j.str("instance_type", "");
    j.num("last_busy", zero());
    j.str("mcs_label", "");
    j.raw("specialized_memory", 0);
    j.str("name", &config.name);
    let next = match node.reboot {
        Some((purr_core::reboot::After::Down, _)) => "DOWN",
        Some((purr_core::reboot::After::Resume, _)) => "RESUME",
        Some(_) => "PRESERVE",
        None => "INVALID",
    };
    j.strs("next_state_after_reboot", [next]);
    j.str("address", &config.addr);
    j.str("hostname", &config.hostname);
    j.strs("state", State::in_view(node, view).list());
    let os = hardware.map_or(String::new(), |h| format!("Linux {}", h.os));
    j.str("operating_system", &os);
    j.str("owner", "");
    j.strs("partitions", partitions.iter().copied());
    j.raw("port", config.port);
    j.raw("real_memory", config.mem_mb);
    j.raw("res_cores_per_gpu", 0);
    j.str("comment", "");
    j.str("reason", reason.map_or("", |r| &r.text));
    j.num("reason_changed_at", secs(reason.map(|r| r.at)));
    let by = reason.map(|r| people.user(r.uid));
    j.str("reason_set_by_user", by.as_deref().unwrap_or(""));
    j.num("resume_after", zero());
    let kept = nodes::kept(view, node);
    j.str("reservation", kept.map_or("", |r| &r.name));
    j.raw("alloc_memory", node.alloc_mem_mb);
    j.raw("alloc_cpus", node.alloc_cpus);
    j.raw(
        "alloc_idle_cpus",
        config.usable_cpus().saturating_sub(node.alloc_cpus),
    );
    j.str("tres_used", &nodes::allocated(node).listing(false, false));
    j.raw("tres_weighted", "0.0");
    j.num("slurmd_start_time", secs(node.seen));
    j.raw("sockets", config.sockets);
    j.raw("threads", config.threads_per_core);
    j.raw("temporary_disk", config.tmp_mb);
    j.raw("weight", config.weight);
    j.str("topology", "");
    j.str("tres", &nodes::configured(config).listing(false, true));
    let version = hardware.map_or("", |_| env!("CARGO_PKG_VERSION"));
    j.str("version", version);
}

pub(super) fn state_name(state: PartitionState) -> &'static str {
    match state {
        PartitionState::Up => "UP",
        PartitionState::Down => "DOWN",
        PartitionState::Drain => "DRAIN",
        PartitionState::Inactive => "INACTIVE",
    }
}

/// `DefMemPerCPU=..` and its relatives, as a key and a value.
fn memory(which: &str, mem: Option<MemReq>) -> (String, String) {
    let (per, value) = match mem {
        Some(MemReq::PerCpu(m)) => ("CPU", m.to_string()),
        Some(MemReq::PerNode(m)) => ("Node", m.to_string()),
        Some(MemReq::PerGpu(m)) => ("GPU", m.to_string()),
        Some(MemReq::WholeNode) | None => ("Node", "UNLIMITED".to_owned()),
    };
    (format!("{which}MemPer{per}"), value)
}

/// `AllowX=a,b`, or `DenyX=c` where only that says who is kept out.
fn allowed(what: &str, allow: &[String], deny: &[String]) -> String {
    if allow.is_empty() && !deny.is_empty() {
        return format!("Deny{what}={}", deny.join(","));
    }
    let listed = Some(allow.join(",")).filter(|a| !a.is_empty());
    format!("Allow{what}={}", listed.unwrap_or_else(|| "ALL".to_owned()))
}

/// `scontrol show partition`.
pub(super) fn partition(p: &PartitionConfig, view: &ClusterView, people: &People) -> Vec<String> {
    let groups = if p.allow_gids.is_empty() {
        "ALL".to_owned()
    } else {
        let names = p.allow_gids.iter().map(|g| people.group(*g).to_string());
        names.collect::<Vec<_>>().join(",")
    };
    let tres = sinfo::partition_tres(p, view);
    let default_time = p
        .default_time
        .map_or_else(|| "NONE".to_owned(), text::long_limit);
    let most = p
        .max_nodes
        .map_or_else(|| "UNLIMITED".to_owned(), |n| n.to_string());
    let (def_key, def_value) = memory("Def", p.def_mem);
    let (max_key, max_value) = memory("Max", p.max_mem);
    let grace = if p.sharing.spare {
        p.sharing.grace.secs()
    } else {
        p.preempt_grace.secs()
    };
    let mut out = vec![
        format!("PartitionName={}", p.name),
        format!(
            "AllowGroups={groups} {} {}",
            allowed("Accounts", &p.allow_accounts, &p.deny_accounts),
            allowed("Qos", &p.allow_qos, &p.deny_qos)
        ),
        format!(
            "AllocNodes=ALL Default={} QoS={}",
            yes(p.default),
            p.qos.as_deref().unwrap_or("N/A")
        ),
        format!(
            "DefaultTime={default_time} DisableRootJobs=NO ExclusiveUser=NO ExclusiveTopo=NO GraceTime={grace} Hidden={}",
            yes(p.hidden)
        ),
        format!(
            "MaxNodes={most} MaxTime={} MinNodes={} LLN={} MaxCPUsPerNode=UNLIMITED MaxCPUsPerSocket=UNLIMITED",
            text::long_limit(p.max_time),
            p.min_nodes,
            yes(p.lln)
        ),
        format!("Nodes={}", or_null(text::node_list(&p.nodes))),
        format!(
            "PriorityJobFactor={} PriorityTier={} RootOnly={} ReqResv={} OverSubscribe={}",
            p.priority_factor,
            p.priority_tier,
            yes(p.root_only),
            yes(p.require_reservation),
            if p.exclusive { "EXCLUSIVE" } else { "NO" }
        ),
        format!(
            "OverTimeLimit={} PreemptMode={}{}",
            p.over_time.map_or_else(
                || "NONE".to_owned(),
                |s| {
                    if s.is_unlimited() {
                        "UNLIMITED".to_owned()
                    } else {
                        (s.secs() / 60).to_string()
                    }
                }
            ),
            p.preempt.name(),
            if p.preempt_gang { ",GANG" } else { "" },
        ),
        format!(
            "State={} TotalCPUs={} TotalNodes={} SelectTypeParameters=NONE",
            state_name(p.state),
            tres.cpu,
            tres.node
        ),
        "JobDefaults=(null)".to_owned(),
        format!("{def_key}={def_value} {max_key}={max_value}"),
        format!(
            "TRES={},billing={}",
            tres.listing(true, false),
            limits::billing(&p.billing_weights, &tres)
        ),
    ];
    if !p.billing_weights.is_empty() {
        let weights = limits::billing_weights(&p.billing_weights);
        out.push(format!("TRESBillingWeights={weights}"));
    }
    // What `purr.conf` adds, where it differs from the default.
    let sharing = &p.sharing;
    if let purr_core::gpu_mode::Rule::Packed(pool) = &p.gpu_mode {
        out.push(format!(
            "GpuPacking={} GpuWorkload={}",
            pool.backend.name(),
            pool.class.name()
        ));
    }
    let lasts =
        |key: &str, span: Option<Span>| span.map(|s| format!("{key}={}", text::long_limit(s)));
    let own = [
        sharing.spare.then(|| "Spare=YES".to_owned()),
        sharing.lend.then(|| "Lend=YES".to_owned()),
        lasts("IdleGpuWarn", sharing.idle_warn),
        lasts("IdleGpuEnd", sharing.idle_end),
        p.require_scope.then(|| "RequireScope=YES".to_owned()),
        p.gpu_pairing.then(|| "GpuPairing=YES".to_owned()),
    ];
    let own: Vec<String> = own.into_iter().flatten().collect();
    if !own.is_empty() {
        out.push(own.join(" "));
    }
    out
}

/// Adds what the configuration says about accounts and fair share, if it says anything.
fn add_accounting(main: &mut Vec<(&str, String)>, config: &ClusterConfig) {
    let p = &config.params;
    let (acct, w) = (&p.accounting, &p.weights);
    let weighed = w.fairshare > 0 || w.qos > 0 || w.assoc > 0 || !acct.tres_weights.is_empty();
    if acct.enforce == Enforce::default() && !weighed {
        return;
    }
    for (name, value) in purr_conf::accounting_settings(config) {
        let before = match name {
            "AccountingStorageEnforce" => "AccountingStorageType",
            "FairShareDampeningFactor" => "FirstJobId",
            "PriorityDecayHalfLife" | "PriorityCalcPeriod" => "PriorityFavorSmall",
            "PriorityFlags" => "PriorityMaxAge",
            "PriorityUsageResetPeriod" => "PriorityWeightAge",
            "PriorityWeightAssoc" | "PriorityWeightFairShare" => "PriorityWeightJobSize",
            _ => "PrologSlurmctld[0]",
        };
        let at = main.iter().position(|(k, _)| *k == before);
        main.insert(at.unwrap_or(main.len()), (name, value));
    }
}

/// `scontrol show config`: the settings purr has, under Slurm's names.
pub(super) fn config(config: &ClusterConfig, host: &str, started: Time, now: Time) -> String {
    let p = &config.params;
    let node = &p.node;
    let secs = |s: Span| format!("{} sec", s.secs());
    let list = |v: &[String]| or_null(v.join(" "));
    let flag = |b: bool| if b { "yes" } else { "no" }.to_owned();
    let path = |p: &Option<String>| or_null(p.as_deref().unwrap_or_default());
    let fixed = |s: &str| s.to_owned();
    let select = match (p.select, p.select_memory) {
        (SelectBy::Core, true) => "CR_CORE_MEMORY",
        (SelectBy::Core, false) => "CR_CORE",
        (SelectBy::Cpu, true) => "CR_CPU_MEMORY",
        (SelectBy::Cpu, false) => "CR_CPU",
    };
    let enforce = match p.enforce {
        EnforceLimits::No => "NO",
        EnforceLimits::Any => "ANY",
        EnforceLimits::All => "ALL",
    };
    let priority = if p.weights.is_fifo() {
        "priority/basic"
    } else {
        "priority/multifactor"
    };
    let file = purr_conf::find().map(|f| f.display().to_string());
    let (def_key, def_value) = memory("Def", p.def_mem);
    let (max_key, max_value) = memory("Max", p.max_mem);
    let main = [
        ("AccountingStorageType", fixed("accounting_storage/purr")),
        ("BOOT_TIME", text::timestamp(started)),
        ("ClusterName", config.name.clone()),
        (def_key.as_str(), def_value),
        ("EnforcePartLimits", fixed(enforce)),
        ("EpilogSlurmctld[0]", list(&p.ctld_epilog)),
        ("FirstJobId", p.first_job.to_string()),
        ("GresTypes", or_null(config.gres_types.join(","))),
        (
            "JobAcctGatherFrequency",
            node.sample_every.secs().to_string(),
        ),
        ("JobAcctGatherType", fixed("jobacct_gather/linux")),
        ("JobRequeue", u8::from(p.requeue).to_string()),
        ("KillWait", secs(p.kill_wait)),
        ("MaxArraySize", p.max_array.to_string()),
        ("MaxBatchRequeue", p.max_requeue.to_string()),
        ("MaxJobCount", p.max_jobs.to_string()),
        (max_key.as_str(), max_value),
        ("MinJobAge", secs(p.min_job_age)),
        ("OverTimeLimit", format!("{} min", p.over_time.secs() / 60)),
        ("PreemptType", fixed(p.preempt_type.name())),
        (
            "PreemptMode",
            format!(
                "{}{}",
                p.preempt_mode.name(),
                if p.preempt_gang { ",GANG" } else { "" }
            ),
        ),
        (
            "PreemptExemptTime",
            text::long_duration(p.preempt_exempt.secs()),
        ),
        ("PriorityFavorSmall", flag(p.weights.favor_small)),
        (
            "PriorityMaxAge",
            text::long_duration(p.weights.max_age.secs()),
        ),
        ("PriorityType", fixed(priority)),
        ("PriorityWeightAge", p.weights.age.to_string()),
        ("PriorityWeightJobSize", p.weights.job_size.to_string()),
        ("PriorityWeightPartition", p.weights.partition.to_string()),
        ("PrologSlurmctld[0]", list(&p.ctld_prolog)),
        ("RequeueExit", purr_conf::exit_codes(&p.requeue_exit)),
        (
            "RequeueExitHold",
            purr_conf::exit_codes(&p.requeue_exit_hold),
        ),
        ("ReturnToService", p.return_to_service.to_string()),
        ("SchedulerParameters", purr_conf::scheduler_parameters(p)),
        (
            "AllowSpecResourcesUsage",
            flag(p.allow_spec_resources_usage),
        ),
        ("SchedulerType", fixed("sched/backfill")),
        ("SelectType", fixed("select/cons_tres")),
        ("SelectTypeParameters", fixed(select)),
        ("SlurmctldHost[0]", host.to_owned()),
        ("SlurmdTimeout", purr_conf::or_never(p.node_timeout)),
        ("SLURM_CONF", or_null(file.unwrap_or_default())),
        ("SLURM_VERSION", fixed(env!("CARGO_PKG_VERSION"))),
        ("TaskEpilog", path(&node.task_epilog)),
        ("TaskProlog", path(&node.task_prolog)),
        ("TmpFS", fixed("/tmp")),
        ("UnkillableStepTimeout", secs(node.unkillable_after)),
    ];
    let cgroup = [
        (
            "AllowedRAMSpace",
            format!("{:.1}%", node.allowed_ram_percent),
        ),
        (
            "AllowedSwapSpace",
            format!("{:.1}%", node.allowed_swap_percent),
        ),
        ("ConstrainCores", flag(node.constrain_cores)),
        ("ConstrainDevices", flag(node.constrain_devices)),
        ("ConstrainRAMSpace", flag(node.constrain_ram)),
        ("ConstrainSwapSpace", flag(node.constrain_swap)),
    ];
    let lines = |entries: &[(&str, String)]| {
        let each = entries.iter().map(|(k, v)| format!("{k:<23} = {v}\n"));
        each.collect::<String>()
    };
    let mut main = main.to_vec();
    if node.placement_meter.is_some() {
        main.push(("PlacementMeter", "enabled".into()));
    }
    if node.balance_fabric {
        main.push(("BalanceFabric", "YES".into()));
    }
    if node.learn_power {
        main.push(("LearnPower", "YES".into()));
    }
    if p.launch_tree > 0 {
        main.push(("LaunchTree", p.launch_tree.to_string()));
    }
    if let Some(policy) = &node.soak {
        main.push(("Soak", purr_conf::soak_settings(policy)));
    }
    if !node.hardware.is_empty() {
        let names = node
            .hardware
            .iter()
            .map(|p| format!("{}:{}", p.partition, p.name));
        main.push(("HardwareProfiles", names.collect::<Vec<_>>().join(",")));
    }
    if node.require_tenant {
        main.push(("RequireTenant", "yes".to_owned()));
    }
    for (name, scrub) in &node.gpu_scrub {
        main.push((
            "GpuScrub",
            format!(
                "{} Node={name} TimeoutSeconds={}",
                scrub.partition, scrub.seconds
            ),
        ));
    }
    if !node.tenants.is_empty() {
        let names = node
            .tenants
            .iter()
            .map(|p| format!("{}:{}", p.partition, p.name));
        main.push(("TenantPartitions", names.collect::<Vec<_>>().join(",")));
    }
    if let Some(path) = &node.oci_runtime {
        main.push(("OciRuntime", path.clone()));
    }
    if node.trace_phases {
        main.push(("TracePhases", "yes".into()));
    }
    for (key, value) in [
        ("SlowLaunchMs", node.slow.launch_ms),
        ("SlowFenceMs", node.slow.fence_ms),
        ("SlowClockMHz", node.slow.clock_mhz),
    ] {
        if value > 0 {
            main.push((key, value.to_string()));
        }
    }
    if let Some(cpus) = p.def_cpu_per_gpu {
        main.push(("DefCpuPerGPU", cpus.to_string()));
    }
    if p.reclaim_licenses {
        main.push(("PreemptParameters", "reclaim_licenses".into()));
    }
    if p.preempt_gang || p.scheduler_time_slice != purr_core::time::Span(0) {
        main.push(("SchedulerTimeSlice", secs(p.scheduler_time_slice)));
    }
    if p.scron_enabled {
        main.push(("ScronParameters", "enable".into()));
    }
    if let Some(path) = &p.mail_program {
        main.push(("MailProg", path.clone()));
    }
    if let Some(domain) = &p.mail_domain {
        main.push(("MailDomain", domain.clone()));
    }
    if let Some(window) = p.undo_window {
        main.push(("UndoWindow", secs(window)));
    }
    add_accounting(&mut main, config);
    main.extend(p.budgets.iter().map(|d| ("Budget", d.describe())));
    main.extend(
        p.node
            .memory_pools
            .iter()
            .map(|d| ("CxlPool", d.describe())),
    );
    main.extend(p.market.map(|m| ("Credits", m.describe())));
    format!(
        "Configuration data as of {}\n{}\nCgroup Support Configuration:\n{}\nSlurmctld(primary) at {host} is UP\n",
        text::timestamp(now),
        lines(&main),
        lines(&cgroup),
    )
}
