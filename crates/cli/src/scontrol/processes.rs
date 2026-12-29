//! The owner can ask an exact live allocation for a process snapshot.
//! A reused numeric job ID must never redirect the node request.

use super::Scontrol;
use crate::json::Json;
use crate::{facts, reach, text};
use purr_core::ids::Run;
use purr_core::job::StepId;
use purr_core::step::{FromStep, Knock};
use purr_core::view::JobFilter;
use std::fmt::Write as _;

struct Row {
    run: Run,
    step: StepId,
    pid: u32,
    local: usize,
    global: u32,
    end: String,
}

impl Scontrol {
    pub(super) fn processes(&mut self, verb: &str, words: &[String]) {
        self.acted = true;
        if let Err(why) = self.list(verb, words) {
            self.fail(format_args!("scontrol: {verb}: {}", text::safe(&why)));
        }
    }

    fn list(&self, verb: &str, words: &[String]) -> Result<(), String> {
        let (selector, node, pid) = match (verb, words) {
            ("pidinfo", [value]) => {
                let pid = value
                    .parse::<u32>()
                    .ok()
                    .filter(|p| *p > 0)
                    .ok_or("expected a positive process ID")?;
                (None, None, Some(pid))
            }
            ("listpids", []) => (None, None, None),
            ("listpids", [id, rest @ ..]) if rest.len() < 2 => (
                Some(id.as_str()).filter(|s| *s != "*"),
                rest.first().cloned(),
                None,
            ),
            _ => return Err("expected listpids [job[.step]] [node] or pidinfo PID".into()),
        };
        let node = node
            .or_else(|| {
                self.target
                    .is_own()
                    .then(|| purr_net::paths::local_node(&purr_net::paths::find_run_dir()))
                    .flatten()
            })
            .ok_or("no local node, name one with listpids JOB NODE")?;
        let (job, step) = match selector {
            Some(name) => match name.split_once('.') {
                Some((j, "batch")) => (Some(j), Some(StepId::Batch)),
                Some((j, s)) => (
                    Some(j),
                    Some(StepId::Num(
                        s.parse::<u32>().map_err(|_| "invalid step number")?,
                    )),
                ),
                None => (Some(name), None),
            },
            None => (None, None),
        };
        let selection = job
            .map(purr_conf::grammar::job_sel)
            .transpose()
            .map_err(|e| e.to_string())?;
        let mut ctl = self.target.connect().map_err(|e| e.to_string())?;
        let view = ctl
            .jobs(JobFilter {
                jobs: selection.iter().cloned().collect(),
                brief: true,
                ..JobFilter::default()
            })
            .map_err(|e| e.to_string())?;
        let facts = facts::Facts {
            view: &view,
            config: None,
            people: &facts::People::default(),
        };
        if !view.names.nodes.contains(&node) {
            return Err("unknown node".into());
        }
        let mut rows = Vec::new();
        let mut found = false;
        for job in &view.jobs {
            if job.ending.is_some()
                || job.end.is_some()
                || !job.holds_resources()
                || (view.me != 0 && view.me != job.spec.cred.uid)
                || job.spec.tenant.is_some()
                || selection
                    .as_ref()
                    .is_some_and(|sel| !facts::covers(sel, job))
            {
                continue;
            }
            let Some(alloc) = &job.alloc else { continue };
            if !alloc.nodes.iter().enumerate().any(|(i, n)| {
                job.active.contains(i) && view.names.nodes.get(n.node.idx()) == Some(&node)
            }) {
                continue;
            }
            let run = job.run();
            let usage = match reach::ask(&self.target, &node, &Knock::Processes(run)) {
                Ok(FromStep::StepUsage(info)) => info,
                Ok(FromStep::Refused(why)) => return Err(why),
                _ => {
                    return Err(
                        "cannot read a current process snapshot from that supervisor".into(),
                    );
                }
            };
            let end = facts
                .end(job)
                .map_or_else(|| "UNLIMITED".into(), text::timestamp);
            for record in usage.steps {
                if step.is_some_and(|s| s != record.id) {
                    continue;
                }
                found = true;
                for (local, task) in record.tasks.into_iter().enumerate() {
                    for id in task.pids {
                        if pid.is_none_or(|requested| id == requested) {
                            rows.push(Row {
                                run,
                                step: record.id,
                                pid: id,
                                local,
                                global: task.task,
                                end: end.clone(),
                            });
                        }
                    }
                }
            }
        }
        if pid.is_some() && rows.len() != 1 {
            return Err("no unique process in an accessible live step".into());
        }
        if selection.is_some() && !found {
            return Err("no accessible live step on this node".into());
        }
        let mut output = String::new();
        if self.answers_programs() || self.options.json {
            output = Json::compact(|j| {
                j.str("node", &node);
                j.arr("processes", |j| {
                    for r in &rows {
                        j.obj("", |j| {
                            j.raw("pid", r.pid);
                            j.raw("job", r.run.job.0);
                            j.raw("attempt", r.run.attempt);
                            j.str("step", &crate::phases::step(r.step));
                            j.raw("local_id", r.local);
                            j.raw("global_id", r.global);
                            j.str("end_time", &r.end);
                        });
                    }
                });
            });
        } else if pid.is_some() {
            let r = &rows[0];
            let _ = writeln!(output, "JobId={} EndTime={}", r.run.job, r.end);
        } else {
            output.push_str("PID JOBID STEPID LOCALID GLOBALID\n");
            for r in &rows {
                let _ = writeln!(
                    output,
                    "{} {} {} {} {}",
                    r.pid,
                    r.run.job,
                    crate::phases::step(r.step),
                    r.local,
                    r.global
                );
            }
        }
        crate::emit(&output);
        Ok(())
    }
}
