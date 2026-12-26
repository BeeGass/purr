//! The commands of `scontrol` that act: `hold` and its relatives, `reconfigure` and
//! `shutdown`.

use purr_conf::grammar;
use purr_core::hostlist;
use purr_core::msg::{JobSel, Reply, Request};
use purr_core::view::JobFilter;
use purr_net::ClientMsg;

use super::Scontrol;
use crate::agent;
use crate::ctl::{self, CtlError};

/// The jobs named by one item of a list: `123`, `123_4`, `123_[1-3]` or `[10-12]`.
pub(super) fn selections(item: &str) -> Option<Vec<JobSel>> {
    let one = |id: &str| grammar::job_sel(id).ok();
    if item.starts_with('[') {
        hostlist::expand(item)?.iter().map(|n| one(n)).collect()
    } else {
        one(item).map(|sel| vec![sel])
    }
}

impl Scontrol {
    /// `reconfigure` and `shutdown`.
    pub(super) fn order(&mut self, call: &str, message: &ClientMsg) {
        self.acted = true;
        match self.target.connect().and_then(|mut c| c.command(message)) {
            Ok(Ok(())) => {}
            Ok(Err(why)) => self.fail(format_args!("{call} error: {why}")),
            Err(why) => self.lost(call, &why),
        }
    }

    /// `hold` and its relatives.
    pub(super) fn control(&mut self, verb: &str, mut words: &[String]) {
        let mut incomplete = false;
        while let (true, [first, rest @ ..]) = (verb.starts_with("requeue"), words) {
            let option = first.to_ascii_lowercase();
            if option == "incomplete" {
                incomplete = true;
            } else if option.starts_with("state=") {
                return self.fail(format_args!("scontrol: error: {first}: not supported"));
            } else {
                break;
            }
            words = rest;
        }
        if words.is_empty() {
            return self.fail(format_args!("too few arguments for keyword:{verb}"));
        }
        let Some(jobs) = self.job_list(words) else {
            return;
        };
        let all = jobs.clone();
        let request = match verb {
            "hold" => Request::Hold {
                jobs,
                as_user: false,
            },
            "uhold" | "holdu" => Request::Hold {
                jobs,
                as_user: true,
            },
            "release" => Request::Release(jobs),
            "suspend" | "resume" => Request::Suspend {
                jobs,
                on: verb == "suspend",
            },
            _ => Request::Requeue {
                jobs,
                hold: verb == "requeuehold",
                incomplete,
            },
        };
        self.send(&all, request);
    }

    /// The jobs of the words after `hold` and the like.
    pub(super) fn job_list(&mut self, words: &[String]) -> Option<Vec<JobSel>> {
        let mut jobs = Vec::new();
        for word in words {
            let (key, value) = word.split_once('=').unwrap_or(("", word));
            match key.to_ascii_lowercase().as_str() {
                "name" | "jobname" => jobs.extend(self.called(value)?),
                "" | "jobid" | "job" => {
                    for item in hostlist::split(value) {
                        let Some(found) = selections(item) else {
                            self.fail(format_args!("Invalid job id specified for job {item}"));
                            return None;
                        };
                        jobs.extend(found);
                    }
                }
                _ => {
                    self.fail(format_args!("invalid keyword: {word}"));
                    return None;
                }
            }
        }
        Some(jobs)
    }

    /// The jobs of a name that are not over; an array counts once.
    pub(super) fn called(&mut self, name: &str) -> Option<Vec<JobSel>> {
        let filter = JobFilter {
            names: vec![name.to_owned()],
            ..JobFilter::default()
        };
        let view = self.ask("slurm_load_jobs", |c| c.jobs(filter))?;
        let mut found = Vec::new();
        for job in &view.jobs {
            let sel = JobSel::job(job.array.map_or(job.id, |a| a.base));
            if job.spec.name == name && !job.state.is_final() && !found.contains(&sel) {
                found.push(sel);
            }
        }
        if found.is_empty() {
            self.fail(format_args!("Invalid job id specified for job {name}"));
            return None;
        }
        Some(found)
    }

    /// Makes a request about jobs and reports what could not be done.
    pub(super) fn send(&mut self, asked: &[JobSel], request: Request) {
        self.acted = true;
        let failed = match self.target.connect().and_then(|mut c| c.request(request)) {
            Ok(Reply::Failed(failed)) => failed,
            Ok(Reply::Refused(why)) => asked.iter().map(|s| (s.clone(), why.clone())).collect(),
            Ok(_) => return self.lost("scontrol", &CtlError::Unexpected),
            Err(why) if self.named => return self.lost("scontrol", &why),
            Err(why) => {
                for sel in asked {
                    self.fail(format_args!("{why} for job {sel}"));
                }
                return;
            }
        };
        for (sel, why) in failed {
            if self.answers_programs() {
                self.status = 1;
                agent::Error::refused(&why, None).report(Some(&sel.to_string()));
                continue;
            }
            if sel.tasks.is_some() && !asked.contains(&sel) {
                self.fail(format_args!("{sel}: {why}"));
            } else {
                self.fail(format_args!("{why} for job {sel}"));
            }
            if let Some(detail) = ctl::detail(&why).filter(|_| !self.options.quiet) {
                eprintln!("{detail}");
            }
        }
    }
}
