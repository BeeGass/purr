//! What a program reads of `sacct`: the document of `--json` and the lines of agent mode.

use purr_core::ids::JobId;
use purr_core::job::Step;
use purr_core::outcome;
use purr_core::spec::MemReq;
use purr_core::time::{Span, Time};

use super::Cluster;
use super::fields::Line;
use super::options::Options;
use super::print::chosen;
use crate::agent;
use crate::facts::{self, People, Stream, Tres};
use crate::json::{Json, Num};
use crate::text::{self, TimeStyle};

/// The jobs for a program, those of one cluster after those of another.
pub(super) fn lines(clusters: &[Cluster], options: &Options) -> String {
    let people = People::default();
    let mut out = String::new();
    for cluster in clusters {
        for (facts, row) in chosen(std::slice::from_ref(cluster), &people, options) {
            out.push_str(&Json::compact(|j| {
                agent::job(j, row.job, &facts, cluster.nodes.as_ref());
                if options.clusters.is_some() {
                    j.str("cluster", &facts.view.names.cluster);
                }
            }));
        }
    }
    out
}

/// The accounting objects of `--json`.
pub(super) fn json(clusters: &[Cluster], options: &Options, command: &[&str]) -> String {
    let cluster = clusters
        .first()
        .map_or("", |c| c.view.names.cluster.as_str());
    Json::document(|j| {
        members(j, clusters, options);
        j.trailer(command, cluster);
    })
}

/// The `jobs` member of the document.
pub(super) fn members(j: &mut Json, clusters: &[Cluster], options: &Options) {
    let people = People::default();
    let style = TimeStyle::Standard;
    j.arr("jobs", |j| {
        for (facts, row) in &chosen(clusters, &people, options) {
            let line = Line {
                facts: *facts,
                row,
                step: None,
                options,
                style: &style,
                qos_ids: None,
            };
            j.obj("", |j| json_job(j, &line));
        }
    });
}

/// `[{"type", "name", "id", "count"}]`; memory is in MB.
fn tres_list(j: &mut Json, key: &str, tres: &Tres, billing: bool) {
    j.arr(key, |j| {
        // Slurm numbers the generic resources in the order its database met them; these are
        // the numbers of a cluster that counts GPUs.
        let mut other = 1003;
        for (name, count) in tres.entries(true, billing) {
            let (kind, sub) = name.split_once('/').unwrap_or((name, ""));
            let id = match (kind, sub) {
                ("cpu", _) => 1,
                ("mem", _) => 2,
                ("node", _) => 4,
                ("billing", _) => 5,
                ("gres", "gpu") => 1001,
                ("gres", "gpumem") => 1002,
                ("gres", "gpuutil") => 1003,
                _ => {
                    other += 1;
                    other
                }
            };
            j.obj("", |j| {
                j.str("type", kind);
                j.str("name", sub);
                j.raw("id", id);
                j.raw("count", count);
            });
        }
    });
}

fn seconds(j: &mut Json, key: &str, us: u64) {
    j.obj(key, |j| {
        j.raw("seconds", us / 1_000_000);
        j.raw("microseconds", us % 1_000_000);
    });
}

fn json_job(j: &mut Json, line: &Line<'_>) {
    let (facts, row) = (line.facts, line.row);
    let job = row.job;
    let spec = &job.spec;
    let secs = |t: Option<Time>| t.map_or(0, Time::secs);
    let asked = facts.asked(job);
    let usage = line.usage();
    let cluster = facts.view.names.cluster.as_str();
    let patterns = [Stream::In, Stream::Out, Stream::Err].map(|s| facts::stream_pattern(job, s));
    let [input, output, error] = &patterns;
    let minutes = |span: Span| {
        if span.is_unlimited() {
            Num::Infinite
        } else {
            Num::Is(span.secs() / 60)
        }
    };

    j.str("account", spec.account.as_deref().unwrap_or(""));
    super::measurements::json(j, &job.usage, &job.steps);
    j.obj("comment", |j| {
        j.str("administrator", "");
        j.str("job", spec.comment.as_deref().unwrap_or(""));
        j.str("system", "");
    });
    // Only where a job recorded one, as Slurm knows nothing of it.
    let mut found = outcome::of(&spec.labels).peekable();
    if found.peek().is_some() {
        j.obj("outcome", |j| {
            for (name, value) in found {
                j.str(name, value);
            }
        });
    }
    j.raw(
        "allocation_nodes",
        job.alloc.as_ref().map_or(0, |a| a.nodes.len()),
    );
    j.obj("array", |j| {
        j.raw("job_id", job.array.map_or(JobId(0), |a| a.base));
        j.obj("limits", |j| {
            j.obj("max", |j| {
                j.obj("running", |j| {
                    j.raw("tasks", facts.throttle(job).unwrap_or(0));
                });
            });
        });
        let task = job.array.map(|a| a.task).filter(|_| row.folded.is_none());
        j.num("task_id", task);
        let folded = row.folded.as_ref();
        let set = folded.map(|(t, _)| text::task_set(t, facts.throttle(job), 0));
        j.str("task", &set.unwrap_or_default());
    });
    j.obj("association", |j| {
        j.str("account", spec.account.as_deref().unwrap_or(""));
        j.str("cluster", cluster);
        j.str("partition", "");
        j.str("user", "");
        j.raw("id", facts::association(job));
    });
    j.str("block", "");
    j.str("cluster", cluster);
    j.str("constraints", &line.job_field("Constraints"));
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
    j.exit("derived_exit_code", facts::derived_exit(job));
    j.obj("time", |j| {
        j.raw("elapsed", line.elapsed());
        j.raw("eligible", secs(facts.eligible(job)));
        j.raw("end", secs(job.end));
        j.num("planned", line.planned());
        j.raw("start", secs(job.start.filter(|_| job.alloc.is_some())));
        j.raw("submission", job.submit.secs());
        j.raw("suspended", job.suspended_for.secs());
        seconds(j, "system", usage.sys_us);
        j.num("limit", minutes(job.limit));
        seconds(j, "total", usage.user_us + usage.sys_us);
        seconds(j, "user", usage.user_us);
    });
    j.exit("exit_code", job.exit);
    j.str("extra", "");
    j.str("failed_node", "");
    let flags = line.flags().split(',').filter_map(|f| match f {
        "SchedSubmit" => Some("STARTED_ON_SUBMIT"),
        "SchedMain" => Some("STARTED_ON_SCHEDULE"),
        "StartReceived" => Some("START_RECEIVED"),
        _ => None,
    });
    j.strs("flags", flags);
    j.str("group", &facts.people.group(spec.cred.gid));
    j.obj("het", |j| {
        if let Some(group) = spec.group {
            j.raw("job_id", group.first.0);
            j.num("job_offset", Some(job.id.0.saturating_sub(group.first.0)));
        } else {
            j.raw("job_id", 0);
            j.num("job_offset", Num::Unset);
        }
    });
    j.raw("job_id", job.id);
    j.str("name", &spec.name);
    j.str("licenses", spec.res.licenses().unwrap_or_default());
    facts::credits(j, job);
    if let Some(profile) = job.spec.res.hardware_profile() {
        j.str("hardware_profile", profile);
    }
    crate::phases::json(j, job, cluster);
    if let Some(work) = &job.work
        && !work.warnings.is_empty()
    {
        j.arr("warnings", |j| {
            for &item in &work.warnings {
                j.obj("", |j| crate::work::warning(j, item));
            }
        });
    }
    if let Some(c) = spec.res.gpu_consent() {
        j.str("gpu_sharing", c.class.name());
    }
    for (_, key, n) in facts::declared_capacity(job) {
        j.raw(key, n);
    }
    j.obj("mcs", |j| j.str("label", ""));
    j.str("nodes", &line.value("NodeList"));
    j.str("partition", &facts.partitions(job));
    j.raw("hold", job.hold.is_some());
    j.num("priority", Some(facts::priority(job)));
    j.str("qos", facts::qos(job));
    j.str("qosreq", "");
    j.obj("required", |j| {
        j.raw("CPUs", asked.cpus);
        let memory = |wanted: Option<u64>| wanted.map(|m| m as i64);
        let per_cpu = match asked.mem {
            Some(MemReq::PerCpu(m)) => Some(m),
            _ => None,
        };
        let per_node = match asked.mem {
            Some(MemReq::PerNode(m)) => Some(m),
            _ => None,
        };
        j.num("memory_per_cpu", memory(per_cpu));
        j.num("memory_per_node", memory(per_node));
    });
    let by = job.cancelled_by.map(|uid| facts.user(uid));
    j.str("kill_request_user", by.as_deref().unwrap_or(""));
    j.raw("restart_cnt", job.attempt);
    let reservation = spec.res.reservation.as_deref().unwrap_or_default();
    j.obj("reservation", |j| {
        j.raw("id", 0);
        j.str("name", reservation);
        j.str("requested", reservation);
    });
    j.str("script", "");
    j.raw("segment_size", 0);
    j.str("stdin_expanded", &facts.expand(job, input));
    j.str("stdout_expanded", &facts.expand(job, output));
    j.str("stderr_expanded", &facts.expand(job, error));
    j.str("stdout", output);
    j.str("stderr", error);
    j.str("stdin", input);
    j.obj("state", |j| {
        j.strs("current", [job.state.name()]);
        j.str("reason", &line.job_field("Reason"));
    });
    j.arr("steps", |j| {
        for step in facts::steps(job, facts.view.now) {
            let line = Line {
                step: Some(&*step),
                ..*line
            };
            j.obj("", |j| json_step(j, &line, &step));
        }
    });
    j.str("submit_line", &spec.submit_line);
    j.obj("tres", |j| {
        let held = job
            .alloc
            .as_ref()
            .map(|a| facts.held(a))
            .unwrap_or_default();
        tres_list(j, "allocated", &held, true);
        tres_list(j, "requested", &facts.requested(job), true);
    });
    j.str("used_gres", "");
    j.str("user", &facts.user(spec.cred.uid));
    j.obj("wckey", |j| {
        j.str("wckey", spec.wckey.as_deref().unwrap_or(""));
        j.arr("flags", |_| {});
    });
    j.str("working_directory", &spec.cwd);
}

fn json_step(j: &mut Json, line: &Line<'_>, step: &Step) {
    let usage = step.usage;
    super::measurements::json(j, &usage, &[]);
    j.obj("time", |j| {
        j.raw("elapsed", line.elapsed());
        j.num(
            "end",
            Some(if step.state.is_final() {
                step.end.secs()
            } else {
                0
            }),
        );
        j.num("start", Some(step.start.secs()));
        j.raw("suspended", 0);
        seconds(j, "system", usage.sys_us);
        j.num("limit", Num::Infinite);
        seconds(j, "total", usage.user_us + usage.sys_us);
        seconds(j, "user", usage.user_us);
    });
    j.exit("exit_code", step.exit);
    let names = line.facts.node_names(line.row.job);
    j.obj("nodes", |j| {
        j.raw("count", step.nodes);
        j.str("range", &text::node_list(&names));
        j.strs("list", names.iter().copied());
    });
    j.obj("tasks", |j| j.raw("count", step.tasks));
    j.str("pid", "");
    j.obj("CPU", |j| {
        j.obj("requested_frequency", |j| {
            j.num("min", Some(0));
            j.num("max", Some(0));
        });
        j.str("governor", "0");
    });
    j.str("kill_request_user", "");
    j.strs("state", [step.state.name()]);
    j.obj("statistics", |j| {
        j.obj("CPU", |j| j.raw("actual_frequency", 0));
        let joules = usage
            .measurements
            .and_then(|m| m.energy)
            .map(|e| (e.mj / 1000) as i64);
        j.obj("energy", |j| j.num("consumed", joules));
    });
    j.obj("step", |j| {
        j.str("id", &line.id(true));
        j.str("name", &step.name);
        for key in ["stderr", "stdin", "stdout"] {
            j.str(key, "");
        }
        for key in ["stderr_expanded", "stdin_expanded", "stdout_expanded"] {
            j.str(key, "");
        }
    });
    j.obj("task", |j| j.str("distribution", "Unknown"));
    j.obj("tres", |j| {
        // Slurm keeps the peak memory in bytes among the requested-usage figures.
        let peak = Tres {
            mem_mb: usage.max_rss_kb * 1024,
            ..Tres::default()
        };
        let mut gpu = Tres::default();
        if let Some((peak, busy)) = line.gpu_usage(step) {
            gpu.gres.insert("gres/gpumem".to_owned(), peak * 1_048_576);
            if let Some(busy) = busy {
                gpu.gres.insert("gres/gpuutil".to_owned(), busy);
            }
        }
        let peak = Tres {
            gres: gpu.gres.clone(),
            ..peak
        };
        j.obj("requested", |j| {
            tres_list(j, "max", &peak, false);
            j.arr("min", |_| {});
            tres_list(j, "average", &gpu, false);
            tres_list(j, "total", &gpu, false);
        });
        j.obj("consumed", |j| {
            for list in ["max", "min", "average", "total"] {
                j.arr(list, |_| {});
            }
        });
        let held = line.row.job.alloc.as_ref().map(|a| line.facts.held(a));
        let allocated = Tres {
            cpu: step.cpus.into(),
            node: step.nodes.into(),
            ..held.unwrap_or_default()
        };
        tres_list(j, "allocated", &allocated, false);
    });
}
