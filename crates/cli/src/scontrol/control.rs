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
        hostlist::patterns(item, 131_072, false)?
            .iter()
            .map(|n| one(n))
            .collect()
    } else {
        one(item).map(|sel| vec![sel])
    }
}

/// Parses leading options for `requeue` and `requeuehold`.
pub(super) fn requeue_options<'a>(
    verb: &str,
    mut words: &'a [String],
) -> Result<(bool, &'a [String]), String> {
    let mut incomplete = false;
    while let (true, [first, rest @ ..]) = (verb.starts_with("requeue"), words) {
        let option = first.to_ascii_lowercase();
        if option == "incomplete" {
            incomplete = true;
        } else if let Some(state) = option.strip_prefix("state=") {
            if state == "incomplete" {
                incomplete = true;
            } else {
                return Err(format!(
                    "scontrol: error: {first}: unsupported state filter (only state=Incomplete is supported)"
                ));
            }
        } else {
            break;
        }
        words = rest;
    }
    Ok((incomplete, words))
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
    pub(super) fn control(&mut self, verb: &str, words: &[String]) {
        let (incomplete, words) = match requeue_options(verb, words) {
            Ok(parsed) => parsed,
            Err(why) => return self.fail(why),
        };
        if words.is_empty() {
            return self.fail(format_args!("too few arguments for keyword:{verb}"));
        }
        if verb == "top" && (words.len() != 1 || words[0].contains('=')) {
            return self.fail("top requires one ordered comma-separated list of job IDs");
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
            "top" => Request::Top(jobs),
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
                    let Ok(items) = grammar::job_items(value) else {
                        self.fail(format_args!("Invalid job list: {value}"));
                        return None;
                    };
                    for item in items {
                        let Some(found) = selections(item) else {
                            self.fail(format_args!("Invalid job id specified for job {item}"));
                            return None;
                        };
                        jobs.extend(found);
                        if jobs.len() > 131_072 {
                            self.fail("too many job selections");
                            return None;
                        }
                    }
                }
                _ => {
                    self.fail(format_args!("invalid keyword: {word}"));
                    return None;
                }
            }
        }
        if jobs.len() > 131_072 {
            self.fail("too many job selections");
            return None;
        }
        Some(jobs)
    }

    /// Resolve the task IDs precisely. An array task can have been renamed
    /// independently of siblings that keep their original job name.
    pub(super) fn called(&mut self, name: &str) -> Option<Vec<JobSel>> {
        if let Err(why) = crate::glob::consent(name, self.options.glob) {
            self.fail(why);
            return None;
        }
        let names = if self.options.glob {
            match crate::glob::list(Some(name)) {
                Ok(names) => names,
                Err(why) => {
                    self.fail(why);
                    return None;
                }
            }
        } else {
            vec![name.to_owned()]
        };
        let filter = JobFilter {
            names: if self.options.glob {
                Vec::new()
            } else {
                names.clone()
            },
            brief: true,
            ..JobFilter::default()
        };
        let view = self.ask("slurm_load_jobs", |c| c.jobs(filter))?;
        let live = view.jobs.iter().filter(|j| !j.state.is_final());
        let inventory: Vec<_> = live.clone().map(|j| j.spec.name.as_str()).collect();
        let names = match hostlist::resolve("job name", &names, &inventory) {
            Ok(names) => names.into_iter().collect::<std::collections::HashSet<_>>(),
            Err(why) => {
                self.fail(why);
                return None;
            }
        };
        let found: Vec<_> = live
            .filter(|job| names.contains(&job.spec.name))
            .map(|job| crate::scancel::only(job))
            .collect();
        if found.len() > 131_072 {
            self.fail("too many job selections");
            return None;
        }
        Some(found)
    }

    /// Makes a request about jobs and reports what could not be done.
    pub(super) fn send(&mut self, asked: &[JobSel], request: Request) {
        self.acted = true;
        // What plugins of the site say about an update comes with the answer.
        let mut said = Vec::new();
        let answer = self.target.connect().and_then(|mut c| {
            let answer = c.request(request);
            said = c.take_notes();
            answer
        });
        let refused = !matches!(&answer, Ok(Reply::Failed(failed)) if failed.is_empty());
        for line in said {
            if self.answers_programs() {
                agent::note(&line);
            } else if refused {
                eprintln!("scontrol: error: {line}");
            } else {
                eprintln!("scontrol: {line}");
            }
        }
        let failed = match answer {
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
