//! The job object of `squeue --json` and `scontrol show job --json`, key for key in the
//! order Slurm writes them. Keys for things that do not exist here hold their neutral value.

use purr_core::cluster::SelectBy;
use purr_core::job::{Alloc, DeviceAlloc, Job, JobState, NodeAlloc};
use purr_core::spec::{JobKind, Per};
use purr_core::time::Time;

use crate::facts::{self, Facts, Row, Stream};
use crate::json::{Json, Num};
use crate::text;

/// The whole document for the rows of each cluster. `command` is what was run.
#[must_use]
pub fn document(clusters: &[(Vec<Row<'_>>, Facts<'_>)], command: &[&str]) -> String {
    Json::document(|j| {
        members(j, clusters);
        let first = clusters.first().map(|c| c.1.view);
        j.trailer(command, first.map_or("", |v| &v.names.cluster));
    })
}

/// What the document says before it is closed.
pub(crate) fn members(j: &mut Json, clusters: &[(Vec<Row<'_>>, Facts<'_>)]) {
    j.arr("jobs", |j| {
        for (rows, facts) in clusters {
            for row in rows {
                j.obj("", |j| job(j, row, facts));
            }
        }
    });
    let now = clusters.first().map(|c| c.1.view.now.secs());
    j.num("last_backfill", now);
    j.num("last_update", now);
}

/// Seconds since the epoch; zero for an instant that is not known.
fn secs(t: Option<Time>) -> Num {
    Num::Is(t.map_or(0, Time::secs))
}

/// The flags of a job's options and history.
fn flags(job: &Job, dependent: bool) -> Vec<&'static str> {
    let spec = &job.spec;
    let mut flags = Vec::new();
    let mut set = |when: bool, name| {
        if when {
            flags.push(name);
        }
    };
    set(
        spec.kill_on_invalid_dep == Some(true),
        "KILL_INVALID_DEPENDENCY",
    );
    set(
        spec.kill_on_invalid_dep == Some(false),
        "NO_KILL_INVALID_DEPENDENCY",
    );
    set(spec.res.ntasks.is_some(), "EXACT_TASK_COUNT_REQUESTED");
    set(
        spec.res.cpus_per_task.is_some(),
        "EXACT_CPU_COUNT_REQUESTED",
    );
    set(
        job.alloc.is_some() && !job.state.is_final(),
        "JOB_WAS_RUNNING",
    );
    set(spec.res.mem.is_some(), "EXACT_MEMORY_REQUESTED");
    set(spec.account.is_none(), "USING_DEFAULT_ACCOUNT");
    set(true, "USING_DEFAULT_QOS");
    set(true, "USING_DEFAULT_WCKEY");
    set(dependent, "DEPENDENT");
    flags
}

fn job(j: &mut Json, row: &Row<'_>, facts: &Facts<'_>) {
    let job = row.job;
    crate::work::fields(j, job);
    let spec = &job.spec;
    let asked = facts.asked(job);
    let user = facts.user(spec.cred.uid);
    let batch = spec.kind == JobKind::Batch;
    let folded = row.folded.as_ref().map(|(tasks, _)| tasks);
    let task = job.array.map(|a| a.task).filter(|_| folded.is_none());
    // The waiting tasks of an array are one record under the id of the array.
    let array = job.array.filter(|_| folded.is_some());
    let id = array.map_or(job.id, |a| a.base);
    let (per_cpu, memory) = facts.min_memory(job);
    let held = job.alloc.as_ref().map(|a| facts.held(a));
    let command = facts::command(job).unwrap_or_default();
    let nodes = facts.nodes(job);
    let requeue = spec
        .requeue
        .unwrap_or_else(|| facts.config.is_none_or(|c| c.params.requeue));

    j.str("account", spec.account.as_deref().unwrap_or(""));
    j.num("accrue_time", secs(job.accrue_time()));
    j.raw("accrued_seconds", job.accrued(facts.view.now).secs());
    j.str("admin_comment", "");
    j.str("allocating_node", &spec.submit_host);
    j.num("array_job_id", Some(job.array.map_or(0, |a| a.base.0)));
    j.num("array_task_id", task);
    j.num("array_max_tasks", Some(facts.throttle(job).unwrap_or(0)));
    let set = folded.map(|t| text::task_set(t, facts.throttle(job), 0));
    j.str("array_task_string", &set.unwrap_or_default());
    j.raw("association_id", facts::association(job));
    j.str("batch_features", "");
    j.raw("batch_flag", batch);
    j.str("batch_host", facts.batch_host(job).unwrap_or(""));
    let dependency = facts.dependency(job);
    j.strs("flags", flags(job, !dependency.is_empty()));
    j.str("burst_buffer", "");
    j.str("burst_buffer_state", "");
    j.str("cluster", &facts.view.names.cluster);
    j.str("cluster_features", "");
    j.str("command", &command);
    j.str("comment", spec.comment.as_deref().unwrap_or(""));
    j.str(
        "container",
        spec.oci.as_ref().map_or("", |b| b.path.as_str()),
    );
    j.str(
        "container_id",
        spec.oci
            .as_ref()
            .and_then(|b| b.id.as_deref())
            .unwrap_or_default(),
    );
    j.raw("contiguous", false);
    let specialized = spec.res.specialization();
    if let Some(r) = specialized {
        let field = match r {
            purr_core::specialization::Request::Cores(_) => "core_specification",
            purr_core::specialization::Request::Threads(_) => "thread_specification",
        };
        j.raw(field, r.count());
    }
    j.raw(
        "core_spec",
        match specialized {
            Some(purr_core::specialization::Request::Cores(n)) => n,
            _ => 0,
        },
    );
    j.raw(
        "thread_spec",
        match specialized {
            Some(purr_core::specialization::Request::Threads(n)) => n,
            _ => 32766,
        },
    );
    let minimum = spec.res.node_minimum();
    j.num(
        "cores_per_socket",
        (minimum.cores > 0).then_some(minimum.cores),
    );
    j.obj("billable_tres", |j| {
        j.raw("set", held.is_some());
        j.raw("infinite", false);
        let billable = held.as_ref().map_or(0, |t| t.cpu);
        j.raw("number", format_args!("{billable}.0"));
    });
    j.num("cpus_per_task", Some(asked.cpus_per_task));
    j.num("cpu_frequency_minimum", Num::Unset);
    j.num("cpu_frequency_maximum", Num::Unset);
    j.num("cpu_frequency_governor", Num::Unset);
    j.str("cpus_per_tres", "");
    j.str("cron", "");
    j.num("deadline", secs(spec.deadline));
    j.num("delay_boot", Some(0));
    j.str("dependency", &dependency);
    j.exit("derived_exit_code", facts::derived_exit(job));
    j.num("eligible_time", secs(facts.eligible(job)));
    j.num("end_time", secs(facts.end(job)));
    j.str("excluded_nodes", &text::node_list(&spec.res.exclude));
    j.exit("exit_code", job.exit);
    j.str("extra", "");
    j.str("failed_node", "");
    let features = spec.res.constraint.as_ref().map(ToString::to_string);
    j.str("features", &features.unwrap_or_default());
    j.str("federation_origin", "");
    j.str("federation_siblings_active", "");
    j.str("federation_siblings_viable", "");
    // A job that is over no longer holds devices.
    let holding = job.alloc.as_ref().filter(|_| !job.state.is_final());
    let held_on = holding.iter().flat_map(|a| a.nodes.iter());
    let detail = held_on.filter(|n| !n.devices.is_empty());
    j.strs("gres_detail", detail.map(|n| gres_detail(n, facts)));
    j.raw("group_id", spec.cred.gid);
    j.str("group_name", &facts.people.group(spec.cred.gid));
    let group = spec.group;
    let members = group
        .into_iter()
        .flat_map(purr_core::spec::Group::jobs)
        .map(|id| id.to_string())
        .collect::<Vec<_>>()
        .join(",");
    j.num("het_job_id", Some(group.map_or(0, |g| g.first.0)));
    j.str("het_job_id_set", &members);
    j.num(
        "het_job_offset",
        Some(group.map_or(0, |g| job.id.0.saturating_sub(g.first.0))),
    );
    j.raw("job_id", id);
    match &job.alloc {
        // What an srun job was given is in use by its step; a batch script's steps are
        // not known before they end.
        Some(alloc) => {
            let used = spec.kind == JobKind::Run && job.state == JobState::Running;
            j.obj("job_resources", |j| resources(j, alloc, facts, used));
        }
        None => j.raw("job_resources", "null"),
    }
    j.arr("job_size_str", |_| {});
    j.strs("job_state", facts::state_list(job));
    j.num(
        "last_sched_evaluation",
        secs(job.start.or(Some(facts.view.now))),
    );
    j.str("licenses", spec.res.licenses().unwrap_or_default());
    facts::credits(j, job);
    let licensed = facts::licenses_held(job);
    j.str("licenses_allocated", &licensed.unwrap_or_default());
    j.strs(
        "mail_type",
        spec.mail
            .iter()
            .flat_map(|m| m.events.iter().map(|k| k.name())),
    );
    j.str(
        "mail_user",
        spec.mail
            .as_ref()
            .and_then(|m| m.recipient.as_deref())
            .unwrap_or(&user),
    );
    j.num("max_cpus", Some(0));
    j.num("max_nodes", Some(spec.res.max_nodes.unwrap_or(0)));
    j.str("mcs_label", "");
    j.str("memory_per_tres", "");
    j.str("name", &spec.name);
    j.str("network", "");
    j.str("nodes", &facts.node_list(job));
    j.raw("nice", spec.nice);
    j.num("tasks_per_core", Num::Infinite);
    j.num("tasks_per_tres", Some(0));
    j.num(
        "tasks_per_node",
        Some(spec.res.ntasks_per_node.unwrap_or(0)),
    );
    j.num(
        "tasks_per_socket",
        spec.res
            .socket_placement()
            .filter(|s| s.tasks > 0)
            .map_or(Num::Infinite, |s| Num::Is(i64::from(s.tasks))),
    );
    j.num("tasks_per_board", Some(0));
    j.num("cpus", Some(facts.cpus(job)));
    j.num("node_count", Some(nodes));
    j.num("tasks", Some(facts.tasks(job)));
    j.str("partition", &facts.partitions(job));
    j.str("prefer", "");
    let memory = i64::try_from(memory).unwrap_or(i64::MAX);
    j.num("memory_per_cpu", per_cpu.then_some(memory));
    j.num("memory_per_node", (!per_cpu).then_some(memory));
    j.num("minimum_cpus_per_node", Some(asked.node_cpus));
    j.num(
        "minimum_tmp_disk_per_node",
        Some(i64::try_from(minimum.tmp_mb).unwrap_or(i64::MAX)),
    );
    j.obj("power", |j| j.arr("flags", |_| {}));
    j.num("preempt_time", Some(0));
    j.num("preemptable_time", Some(0));
    j.num("pre_sus_time", Some(0));
    j.raw("hold", job.hold.is_some());
    j.num("priority", Some(facts::priority(job)));
    j.arr("priority_by_partition", |_| {});
    j.strs("profile", ["NOT_SET"]);
    j.str("qos", facts::qos(job));
    j.raw("reboot", false);
    j.str("required_nodes", &text::node_list(&spec.res.nodelist));
    j.raw("required_switches", 0);
    j.raw("requeue", requeue);
    j.num("resize_time", Some(0));
    j.raw("restart_cnt", job.attempt);
    j.str(
        "resv_name",
        spec.res.reservation.as_deref().unwrap_or_default(),
    );
    j.str("scheduled_nodes", facts.planned_node(job).unwrap_or(""));
    j.raw("segment_size", 0);
    j.str("selinux_context", "");
    j.arr("shared", |_| {});
    j.obj("step_id", |j| {
        j.str("sluid", "");
        j.num("job_id", Some(id.0));
        j.num("step_het_component", Num::Unset);
        j.str("step_id", "entire");
    });
    j.raw("sockets_per_board", 0);
    j.num(
        "sockets_per_node",
        (minimum.sockets > 0).then_some(minimum.sockets),
    );
    j.num("start_time", secs(facts.start(job)));
    j.str("state_description", job.note.as_deref().unwrap_or(""));
    j.str("state_reason", job.reason.name());
    let patterns = [Stream::In, Stream::Out, Stream::Err].map(|s| facts::stream_pattern(job, s));
    let [input, output, error] = &patterns;
    j.str("standard_input", input);
    j.str("standard_output", output);
    j.str("standard_error", error);
    j.str("stdin_expanded", &facts.expand(job, input));
    j.str("stdout_expanded", &facts.expand(job, output));
    j.str("stderr_expanded", &facts.expand(job, error));
    j.num("submit_time", secs(Some(job.submit)));
    j.str("submit_line", &spec.submit_line);
    j.num("suspend_time", secs(job.suspended));
    j.str("system_comment", "");
    if job.limit.is_unlimited() {
        j.num("time_limit", Num::Infinite);
    } else {
        j.num("time_limit", Some(job.limit.secs() / 60));
    }
    j.num(
        "time_minimum",
        Some(spec.res.time_min().map_or(0, |m| m.secs() / 60)),
    );
    j.num(
        "threads_per_core",
        (minimum.threads > 0)
            .then_some(minimum.threads)
            .or_else(|| spec.res.one_thread_per_core.then_some(1)),
    );
    j.str("tres_bind", "");
    j.str("tres_freq", "");
    j.str("tres_per_job", &facts::gres_per(job, Per::Job));
    j.str("tres_per_node", &facts::gres_per(job, Per::Node));
    j.str("tres_per_socket", &facts::tres_per_socket(job));
    j.str("tres_per_task", &facts::tres_per_task(job));
    j.str("tres_req_str", &facts.requested(job).listing(true, true));
    let held = held.map(|t| t.listing(true, true));
    j.str("tres_alloc_str", &held.unwrap_or_default());
    j.raw("user_id", spec.cred.uid);
    j.str("user_name", &user);
    j.raw("maximum_switch_wait_time", 0);
    j.str("wckey", "");
    j.str("current_working_directory", &spec.cwd);
    if let Some(profile) = job.spec.res.hardware_profile() {
        j.str("hardware_profile", profile);
    }
    if let Some(name) = &spec.tenant {
        j.str("tenant", name);
    }
    crate::phases::json(j, job, &facts.view.names.cluster);
    if let Some(c) = spec.res.gpu_consent() {
        j.str("gpu_sharing", c.class.name());
    }
    for (_, key, n) in facts::declared_capacity(job) {
        j.raw(key, n);
    }
}

/// `gpu:1(IDX:0)`, or `shard:8(8/96)` for shares: the devices held on one node. Empty when
/// there are none.
pub(crate) fn gres_detail(held: &NodeAlloc, facts: &Facts<'_>) -> String {
    let name = facts.view.names.nodes.get(held.node.idx());
    let nodes = facts.config.map(|c| &c.nodes[..]).unwrap_or_default();
    let config = nodes.iter().find(|n| Some(&n.name) == name);
    let mut kinds: Vec<_> = held.devices.iter().map(|d| d.kind).collect();
    kinds.dedup();
    let each = kinds.into_iter().map(|kind| {
        let mine = held.devices.iter().filter(|d| d.kind == kind);
        let name = facts.view.names.gres.get(usize::from(kind.0));
        let name = name.map_or("", String::as_str);
        if matches!(name, "shard" | "mps") {
            let units: u32 = mine.clone().map(|d| d.units).sum();
            let whole = |d: &DeviceAlloc| {
                let device = config.and_then(|c| c.devices.get(usize::from(d.device)));
                format!("{}/{}", d.units, device.map_or(0, |c| c.units))
            };
            let each: Vec<String> = mine.map(whole).collect();
            return format!("{name}:{units}({})", each.join(","));
        }
        let index: Vec<u32> = mine.map(|d| u32::from(d.device)).collect();
        format!("{name}:{}(IDX:{})", index.len(), text::number_set(&index))
    });
    each.collect::<Vec<_>>().join(",")
}

fn resources(j: &mut Json, alloc: &Alloc, facts: &Facts<'_>, used: bool) {
    let select = facts.config.map(|c| c.params.select).unwrap_or_default();
    let unit = match select {
        SelectBy::Core => "CORE",
        SelectBy::Cpu => "CPU",
    };
    j.strs("select_type", [unit]);
    let names: Vec<&str> = alloc
        .nodes
        .iter()
        .filter_map(|n| facts.view.names.nodes.get(n.node.idx()))
        .map(String::as_str)
        .collect();
    j.obj("nodes", |j| {
        j.raw("count", alloc.nodes.len());
        j.strs("select_type", ["ONE_ROW"]);
        j.str("list", &text::node_list(&names));
        j.raw("whole", false);
        j.arr("allocation", |j| {
            for (index, node) in alloc.nodes.iter().enumerate() {
                let name = names.get(index).copied().unwrap_or("");
                let config = facts
                    .config
                    .and_then(|c| c.nodes.iter().find(|n| n.name == name));
                j.obj("", |j| {
                    j.raw("index", index);
                    j.str("name", name);
                    j.obj("cpus", |j| {
                        j.raw("count", node.cpus);
                        if let Some(app) = &node.application {
                            j.raw("usable", node.usable_cpus());
                            j.str(
                                "application_ids",
                                &text::number_set(
                                    &app.iter().map(|c| c as u32).collect::<Vec<_>>(),
                                ),
                            );
                        }
                        j.raw("used", if used { node.cpus } else { 0 });
                    });
                    j.obj("memory", |j| {
                        j.raw("used", if used { node.mem_mb } else { 0 });
                        j.raw("allocated", node.mem_mb);
                    });
                    j.arr("sockets", |j| {
                        let (sockets, cores) = config.map_or((0, 0), |c| {
                            (usize::from(c.sockets), usize::from(c.cores_per_socket))
                        });
                        for socket in 0..sockets {
                            j.obj("", |j| {
                                j.raw("index", socket);
                                j.arr("cores", |j| {
                                    for core in 0..cores {
                                        j.obj("", |j| {
                                            j.raw("index", core);
                                            let held = node.cores.contains(socket * cores + core);
                                            let status =
                                                if held { "ALLOCATED" } else { "UNALLOCATED" };
                                            j.strs("status", [status]);
                                        });
                                    }
                                });
                            });
                        }
                    });
                });
            }
        });
    });
    j.raw("cpus", alloc.cpus());
    j.num("threads_per_core", Num::Unset);
}
