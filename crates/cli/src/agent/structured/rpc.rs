//! Stable, selective projections of existing binary controller replies. Do
//! not serialize whole messages: some contain environments, scripts or tokens.
use purr_core::msg::{ApiError, JobEvent, JobSel, PROTOCOL, Remedy, Reply};
use purr_core::sched::Change;
use purr_core::spec::MemReq;
use purr_core::sweep;
use purr_core::view::Answer;
use purr_net::ServerMsg;

use super::{Error, Json, RpcFailure, SESSION, Sink};

#[cfg(test)]
mod tests;

fn remedy(j: &mut Json, item: &Remedy) {
    match item {
        Remedy::Later(span) => j.raw("retry_after_s", (span.0.max(0) as u64).div_ceil(1000)),
        Remedy::Partitions(names) => j.strs("valid_partitions", names),
        Remedy::Change(change) => match change {
            Change::Limit(limit) => j.raw("suggested_time_s", limit.secs()),
            Change::Memory(memory) => {
                let (basis, n) = match memory {
                    MemReq::PerNode(n) => ("node", *n),
                    MemReq::PerCpu(n) => ("cpu", *n),
                    MemReq::PerGpu(n) => ("gpu", *n),
                    MemReq::WholeNode => ("whole_node", 0),
                };
                j.str("memory_basis", basis);
                j.raw("suggested_mem_mib", n);
            }
            Change::CpusPerTask(n) => j.raw("suggested_cpus_per_task", n),
            Change::Tasks(n) => j.raw("suggested_tasks", n),
            Change::Nodes(n) => j.raw("suggested_nodes", n),
            Change::Gres(i, n) => {
                j.raw("gres_index", i);
                j.raw("suggested_count", n);
            }
            Change::Shared => j.raw("exclusive", false),
        },
    }
}

pub(super) fn error(j: &mut Json, e: &Error, refusal: Option<&ApiError>) {
    j.obj("error", |j| {
        let name = match e.code {
            "MEMORY" => "MEM_EXCEEDED",
            "FEATURE" | "PREFER_FEATURE" => "BAD_CONSTRAINT",
            other => other,
        };
        j.str("code", &format!("ERR_{name}"));
        j.str("reason", e.code);
        j.str("message", &e.message);
        if let Some(detail) = &e.detail {
            j.str("detail", detail);
        }
        if let Some(limit) = refusal.and_then(|why| why.limit) {
            j.str("limit", limit.name());
        }
        j.arr("remediation", |j| {
            if let Some(why) = refusal {
                for item in &why.remedies {
                    j.obj("", |j| remedy(j, item));
                }
            }
            let action = match e.code {
                "ACCESS_DENIED" => "check_scope_and_role",
                "AUTHENTICATION" => "check_credentials",
                "INVALID_CONFIG" => "validate_configuration",
                "OUTCOME_UNKNOWN" => "verify_controller_state",
                "STALE_LEASE" => "discard_stale_result",
                "POOL_FAILED" => "inspect_call_results",
                "SWEEP_FAILED" => "inspect_sweep_status",
                "ACCOUNTING" => "review_account_changes",
                _ => return,
            };
            j.obj("", |j| j.str("action", action));
        });
        if !e.options.is_empty() {
            j.arr("options", |j| {
                for (option, value) in &e.options {
                    j.obj("", |j| {
                        j.str("option", option);
                        match value {
                            Some(value) => j.str("value", value),
                            None => j.raw("value", "null"),
                        }
                    });
                }
            });
        }
    });
}

fn answer(j: &mut Json, a: &Answer) -> &'static str {
    match a {
        Answer::Jobs(v) | Answer::History(v) => {
            j.str("cluster", &v.names.cluster);
            j.raw("count", v.jobs.len());
            j.raw("missing", v.missing.len());
            if matches!(a, Answer::Jobs(_)) {
                "jobs"
            } else {
                "history"
            }
        }
        Answer::Queue(v) => {
            j.str("cluster", &v.names.cluster);
            j.raw("count", v.rows.len());
            j.raw("missing", v.missing.len());
            "queue"
        }
        Answer::Cluster(v) => {
            j.str("cluster", &v.name);
            j.raw("nodes", v.nodes.len());
            j.raw("partitions", v.partitions.len());
            "cluster"
        }
        Answer::ConfigFile(_, unified, _) => {
            j.str("syntax", if *unified { "toml" } else { "slurm.conf" });
            "export_config"
        }
        Answer::Crontab(raw) => {
            j.raw("present", raw.is_some());
            "crontab"
        }
        Answer::Triggers(items) => {
            j.raw("count", items.len());
            "triggers"
        }
        Answer::Config(c) => {
            j.str("cluster", &c.name);
            j.raw("nodes", c.nodes.len());
            j.raw("partitions", c.partitions.len());
            "config"
        }
        Answer::Stats(stats) => {
            j.raw("now_ms", stats.now.0);
            j.raw("started_ms", stats.started.0);
            j.raw("submitted", stats.submitted);
            j.raw("started_jobs", stats.started_jobs);
            j.raw("finished", stats.finished);
            j.raw("pending", stats.pending);
            j.raw("running", stats.running);
            "stats"
        }
        Answer::Script(script) => {
            j.raw("has_script", script.is_some());
            "script"
        }
        Answer::Pong {
            cluster,
            version,
            host,
            started,
        } => {
            j.str("cluster", cluster);
            j.str("version", version);
            j.str("host", host);
            j.raw("started_ms", started.0);
            "pong"
        }
        Answer::Explained(items) => {
            j.raw("count", items.len());
            "explained"
        }
        Answer::News(v) => {
            j.raw("position", v.position);
            j.raw("count", v.news.len());
            "news"
        }
        Answer::Scopes(now, v) => {
            j.raw("now_ms", now.0);
            j.raw("count", v.len());
            "scopes"
        }
        Answer::Accounts(view) => {
            j.str("cluster", &view.cluster);
            j.raw("accounts", view.accounts.accounts().count());
            j.raw("associations", view.accounts.assocs().count());
            j.raw("users", view.accounts.users().count());
            j.raw("qos", view.accounts.all_qos().count());
            "accounts"
        }
        Answer::Priorities(view) => {
            j.raw("count", view.jobs.len());
            "priorities"
        }
        Answer::Report(view) => {
            j.str("cluster", &view.cluster);
            j.raw("start_ms", view.start.0);
            j.raw("end_ms", view.end.0);
            j.raw("reservations", view.reservations.len());
            j.raw("resource_types", view.tres.len());
            "report"
        }
        Answer::Accounting(enabled) => {
            j.raw("enabled", enabled);
            "accounting"
        }
        Answer::Bundle(bundle) => {
            j.raw("has_script", bundle.script.is_some());
            "bundle"
        }
        Answer::Ecosystem(eco) => {
            j.raw("wckeys", eco.wckeys.len());
            "ecosystem"
        }
    }
}

fn event(j: &mut Json, e: &JobEvent) -> &'static str {
    match e {
        JobEvent::Waiting(reason) => {
            j.str("reason", reason.name());
            "waiting"
        }
        JobEvent::Started(info) => {
            j.raw("job", info.run.job);
            j.raw("attempt", info.run.attempt);
            j.str("partition", &info.partition);
            "started"
        }
        JobEvent::Requeued => "requeued",
        JobEvent::Finished(job) => {
            j.raw("job", job.id);
            j.raw("attempt", job.attempt);
            j.str("state", job.state.name());
            j.raw("exit_code", job.exit.code);
            j.raw("signal", job.exit.signal);
            j.str("reason", job.reason.name());
            "finished"
        }
    }
}

fn failures(j: &mut Json, items: &[(JobSel, ApiError)]) -> Option<ApiError> {
    j.arr("failures", |j| {
        for (job, why) in items {
            j.obj("", |j| {
                j.str("job", &job.to_string());
                error(j, &Error::refused(why, None), Some(why));
            });
        }
    });
    items.first().map(|(_, why)| why.clone())
}

fn sweep(j: &mut Json, response: &sweep::Answer) -> Option<Error> {
    match response {
        sweep::Answer::Status(s) => {
            j.str("outcome", "status");
            j.raw("total", s.total);
            j.raw("ready", s.ready);
            j.raw("active", s.active);
            j.raw("succeeded", s.succeeded);
            j.raw("failed", s.failed);
            j.raw("exhausted", s.exhausted);
            j.raw("expired", s.expired);
            j.raw("issued", s.issued);
            j.raw("unfinished", s.unfinished);
            j.raw("closed", s.closed);
        }
        sweep::Answer::Granted(ticket, left) => {
            j.str("outcome", "granted");
            j.raw("task", ticket.task);
            j.raw("generation", ticket.generation);
            j.raw("sequence", ticket.sequence);
            j.raw("remaining_ms", left.0.max(0));
        }
        sweep::Answer::Wait(delay) => {
            j.str("outcome", "wait");
            j.raw("retry_after_ms", delay.0.max(0));
        }
        sweep::Answer::Accepted => j.str("outcome", "accepted"),
        sweep::Answer::Stale => {
            j.str("outcome", "stale");
            return Some(Error::new("STALE_LEASE", "task lease no longer valid"));
        }
    }
    None
}

fn record(j: &mut Json, sink: &mut Sink, method: &'static str, message: &ServerMsg) {
    sink.rpc_count += 1;
    j.str("method", method);
    let mut problem = None;
    let mut refusal = None;
    let kind = match message {
        ServerMsg::WrongVersion { version, protocol } => {
            j.raw("peer_protocol", protocol);
            problem = Some(Error::new(
                "VERSION",
                format!("incompatible controller {version}"),
            ));
            "wrong_version"
        }
        ServerMsg::Answer(a) => answer(j, a),
        ServerMsg::Token(_) => "token",
        ServerMsg::SiteDirectory(directory) => {
            j.str("cluster", &directory.source);
            j.raw("members", directory.policy.sites.len());
            j.raw(
                "summaries",
                directory
                    .sites
                    .iter()
                    .filter(|site| site.sample.is_some())
                    .count(),
            );
            "site_directory"
        }
        ServerMsg::Note(_) => "note",
        ServerMsg::Done(done) => {
            if let Err(why) = done {
                problem = Some(if method == "reconfigure" {
                    Error::new("INVALID_CONFIG", "controller rejected the configuration")
                } else {
                    Error::new("CONTROLLER", why)
                });
            }
            "done"
        }
        ServerMsg::Reply(reply) => match reply {
            Reply::Submitted { job, tasks, known } => {
                sink.submitted = true;
                // A retried admission has now succeeded. A previous refusal
                // cannot describe an eventual nonzero application exit.
                sink.last_failure = None;
                j.raw("job", job);
                j.raw("tasks", tasks);
                j.raw("known", known);
                "submitted"
            }
            Reply::Refused(why) => {
                refusal = Some(why.clone());
                "refused"
            }
            Reply::Estimate {
                start,
                partition,
                nodes,
                cpus,
                cost,
                left,
                credits,
            } => {
                j.raw("start_ms", start.0);
                j.str("partition", partition);
                j.strs("nodes", nodes);
                j.raw("cpus", cpus);
                j.raw("cpu_ms", cost.cpu.0);
                j.raw("gpu_ms", cost.gpu.0);
                if let Some(gpu) = left.0 {
                    j.raw("remaining_gpu_ms", gpu.0);
                }
                if let Some(cpu) = left.1 {
                    j.raw("remaining_cpu_ms", cpu.0);
                }
                if let Some(quote) = credits {
                    j.raw("credits_required", quote.required);
                    if let Some(amount) = quote.available {
                        j.raw("credits_available", amount);
                    }
                }
                "estimate"
            }
            Reply::Reserved(name) => {
                j.str("reservation", name);
                "reserved"
            }
            Reply::Failed(items) => {
                refusal = failures(j, items);
                "updated"
            }
            Reply::Undone { back, failed } => {
                j.raw("restored", back.len());
                refusal = failures(j, failed);
                "undone"
            }
            Reply::Event(e) => event(j, e),
            Reply::Service(view) => {
                j.raw("service", view.members.base.0);
                j.raw("generation", view.members.generation);
                j.raw("replicas", view.members.desired);
                j.raw("formed", view.members.formed());
                j.raw("enabled", view.members.enabled.len());
                j.raw("ready", view.members.ready.len());
                j.raw("joined", view.members.joined.len());
                j.raw("proposed", view.proposed.is_some());
                "service"
            }
            Reply::Sweep(response) => {
                problem = sweep(j, response);
                "sweep"
            }
            Reply::Federation(records) => {
                j.raw("count", records.len());
                j.raw("bound", records.iter().filter(|r| r.job.is_some()).count());
                j.raw("cancelled", records.iter().filter(|r| r.cancelled).count());
                "federation"
            }
            Reply::Dispatch(dispatch) => {
                j.raw("cancel", dispatch.cancel);
                j.raw("until_ms", dispatch.until.0);
                "dispatch"
            }
            Reply::Artifact(info, _) => {
                j.raw("job", info.run.job.0);
                j.raw("attempt", info.run.attempt);
                j.raw("bytes", info.bytes);
                j.raw("rows", info.rows);
                j.str("sha256", &info.sha256);
                "artifact"
            }
            Reply::TriggerSet(id) => {
                j.raw("trigger_id", id.0);
                "trigger_set"
            }
            Reply::Accounted(result) => {
                match result {
                    Ok(outcome) => {
                        j.raw("names", outcome.names.len());
                        j.raw("associations", outcome.assocs.len());
                        j.raw("orphans", outcome.orphans.len());
                        j.raw("notes", outcome.notes.len());
                    }
                    Err(why) => problem = Some(Error::new("ACCOUNTING", why)),
                }
                "accounted"
            }
        },
    };
    j.raw("protocol", PROTOCOL);
    j.str("kind", kind);
    if let Some(why) = &refusal {
        problem = Some(Error::refused(why, None));
    }
    j.raw("ok", problem.is_none());
    if let Some(e) = problem {
        error(j, &e, refusal.as_ref());
        sink.failed_rpcs += 1;
        sink.last_failure = Some(RpcFailure {
            seq: sink.next,
            error: e,
            refusal,
        });
    }
}

pub(crate) fn rpc(method: &'static str, message: &ServerMsg) {
    if let Some(s) = SESSION.get().filter(|_| super::client()) {
        if let ServerMsg::Reply(Reply::Event(JobEvent::Finished(job))) = message {
            super::ended(job);
        }
        s.event("rpc", |j, sink| record(j, sink, method, message));
    }
}
