//! `scontrol update` and `scontrol create`: what changes about a job, a node or a
//! partition. Reservations have a file of their own.

use purr_conf::grammar;
use purr_core::cluster::PartitionState;
use purr_core::hostlist;
use purr_core::msg::{JobChange, NodeTarget, Reply, Request};
use purr_core::time::{Span, Time};
use purr_core::view::JobFilter;

use super::{Scontrol, reservations};
use crate::agent;
use crate::ctl::{self, Controller, CtlError};
use crate::text;

/// `+30` for a time limit, or a key ending in `+`: the sign and the amount.
fn relative<'a>(key: &str, value: &'a str) -> Option<(i64, &'a str)> {
    if !key.starts_with("time") || value == "-1" {
        None
    } else if key.ends_with('+') {
        Some((1, value))
    } else if key.ends_with('-') {
        Some((-1, value))
    } else if let Some(more) = value.strip_prefix('+') {
        Some((1, more))
    } else {
        value.strip_prefix('-').map(|less| (-1, less))
    }
}

/// One `key=value` of `scontrol update` on a job; `limit` is what relative times count from.
pub(super) fn change(pair: &Pair<'_>, limit: Span, now: Time) -> Result<JobChange, String> {
    let value = pair.value;
    let bad = |e: grammar::Bad| e.to_string();
    let number = |what: &str| {
        let n = value.parse::<u32>();
        n.map_err(|_| format!("Invalid {what} value: {value}"))
    };
    Ok(match pair.key.trim_end_matches(['+', '-']) {
        "timelimit" | "time" => JobChange::Limit(match relative(&pair.key, value) {
            Some((sign, amount)) if !limit.is_unlimited() => {
                let by = grammar::duration(amount).map_err(bad)?;
                Span(limit.0.saturating_add(sign * by.0).max(0))
            }
            Some(_) => limit,
            None => grammar::duration(value).map_err(bad)?,
        }),
        "priority" => JobChange::Priority(number("priority")?),
        "nice" => {
            let nice = value.parse();
            JobChange::Nice(nice.map_err(|_| format!("Invalid nice value: {value}"))?)
        }
        "name" | "jobname" => JobChange::Name(value.to_owned()),
        "comment" => JobChange::Comment((!value.is_empty()).then(|| value.to_owned())),
        "account" => JobChange::Account {
            name: value.to_owned(),
            assoc: 0,
        },
        "qos" => JobChange::Qos(value.to_owned()),
        "reservationname" | "reservation" => {
            JobChange::Reservation((!value.is_empty()).then(|| value.to_owned()))
        }
        "starttime" => JobChange::Begin(grammar::instant(value, now, false).map_err(bad)?),
        "dependency" => JobChange::Dependency(grammar::dependency(value).map_err(bad)?),
        "partition" => JobChange::Partitions(value.split(',').map(str::to_owned).collect()),
        "requeue" => JobChange::Requeue(number("requeue")? != 0),
        "arraytaskthrottle" => JobChange::Throttle(number("array task throttle")?),
        _ => return Err(unsupported(pair.word)),
    })
}

fn unsupported(word: &str) -> String {
    format!("Update of this parameter is not supported: {word}\nRequest aborted")
}

/// A word of `scontrol update`.
pub(super) struct Pair<'a> {
    /// In lower case.
    pub(super) key: String,
    pub(super) value: &'a str,
    pub(super) word: &'a str,
}

impl Scontrol {
    pub(super) fn update(&mut self, words: &[String]) {
        let mut pairs = Vec::new();
        for word in words {
            let Some((key, value)) = word.split_once('=') else {
                return self.fail(unsupported(word));
            };
            let key = key.to_ascii_lowercase();
            pairs.push(Pair { key, value, word });
        }
        let has = |key: &str| pairs.iter().any(|p| p.key == key);
        let job = ["jobid", "job", "jobname", "name"].into_iter().any(has);
        let reservation = pairs.iter().any(|p| reservations::names_one(&p.key));
        if has("nodename") {
            self.update_node(&pairs);
        } else if reservation && !job {
            self.make_reservation(words, true);
        } else if has("partitionname") {
            self.update_partition(&pairs);
        } else if job {
            self.update_job(&pairs);
        } else if pairs.is_empty() {
            self.fail("too few arguments for keyword:update");
        } else {
            self.fail(
                "No valid entity in update command\nInput line must include \"NodeName\", \
                 \"PartitionName\", \"Reservation\", \"JobId\", or \"SlurmctldDebug\"",
            );
        }
    }

    /// `create reservation ...`, also with `reservationname=NAME` in place of the word.
    pub(super) fn create(&mut self, words: &[String]) {
        let Some((first, rest)) = words.split_first() else {
            return self.fail("too few arguments for keyword:create");
        };
        let entity = first
            .split('=')
            .next()
            .unwrap_or_default()
            .to_ascii_lowercase();
        if entity.len() < 3 || !"reservationname".starts_with(&entity) {
            let others = ["partitionname", "nodename"];
            if others.iter().any(|other| other.starts_with(&entity)) {
                let why = "only reservations can be created";
                return self.fail(format_args!("scontrol: error: create {first}: {why}"));
            }
            let what = format_args!("scontrol: error: Invalid creation entity: {first}");
            return self.fail(what);
        }
        // `reservationname=NAME` is one of the keys.
        let keys = if first.contains('=') { words } else { rest };
        self.make_reservation(keys, false);
    }

    fn update_job(&mut self, pairs: &[Pair<'_>]) {
        let by_id = pairs.iter().find(|p| p.key == "jobid" || p.key == "job");
        let named = |p: &&Pair<'_>| p.key == "jobname" || p.key == "name";
        let by_name = pairs.iter().find(named).filter(|_| by_id.is_none());
        let Some(selector) = by_id.or(by_name) else {
            return self.fail("No job ID specified");
        };
        let jobs = if by_id.is_some() {
            self.job_list(&[selector.value.to_owned()])
        } else {
            self.called(selector.value)
        };
        let Some(jobs) = jobs else { return };
        let changes: Vec<_> = pairs.iter().filter(|p| p.word != selector.word).collect();
        if changes.is_empty() {
            return self.fail("No changes specified");
        }
        for sel in jobs {
            // A relative time limit counts from the one the job has.
            let mut limit = Span(0);
            if changes.iter().any(|p| relative(&p.key, p.value).is_some()) {
                let filter = JobFilter {
                    jobs: vec![sel.clone()],
                    ..JobFilter::default()
                };
                let Some(view) = self.ask("slurm_load_jobs", |c| c.jobs(filter)) else {
                    return;
                };
                limit = view.jobs.first().map_or(limit, |j| j.limit);
            }
            let now = text::now();
            let changes: Result<Vec<_>, _> =
                changes.iter().map(|p| change(p, limit, now)).collect();
            match changes {
                Ok(changes) => {
                    let request = Request::Update {
                        jobs: sel.clone(),
                        changes,
                    };
                    self.send(&[sel], request);
                }
                Err(why) => return self.fail(why),
            }
        }
    }

    fn update_node(&mut self, pairs: &[Pair<'_>]) {
        let (mut list, mut state, mut reason) = ("", None, None);
        for pair in pairs {
            match pair.key.as_str() {
                "nodename" => list = pair.value,
                "reason" => reason = Some(pair.value.to_owned()),
                "state" => {
                    state = Some(match pair.value.to_ascii_lowercase().as_str() {
                        "resume" | "idle" | "undrain" => NodeTarget::Resume,
                        "drain" => NodeTarget::Drain,
                        "down" => NodeTarget::Down,
                        _ => return self.fail("slurm_update error: Invalid node state specified"),
                    });
                }
                _ => return self.fail(unsupported(pair.word)),
            }
        }
        if matches!(state, Some(NodeTarget::Drain | NodeTarget::Down)) && reason.is_none() {
            return self
                .fail("You must specify a reason when DOWNING or DRAINING a node. Request denied");
        }
        if state.is_none() && reason.is_none() {
            return self.fail("No changes specified");
        }
        let nodes = if list.eq_ignore_ascii_case("all") {
            let Some(view) = self.ask("slurm_load_node", Controller::cluster) else {
                return;
            };
            view.nodes.iter().map(|n| n.config.name.clone()).collect()
        } else {
            hostlist::expand(list).unwrap_or_default()
        };
        if nodes.is_empty() {
            return self.fail("slurm_update error: Invalid node name specified");
        }
        self.apply(Request::UpdateNode {
            nodes,
            state,
            reason,
        });
    }

    fn update_partition(&mut self, pairs: &[Pair<'_>]) {
        let (mut name, mut state) = (None, None);
        for pair in pairs {
            match pair.key.as_str() {
                "partitionname" => name = Some(pair.value.to_owned()),
                "state" => {
                    state = Some(match pair.value.to_ascii_lowercase().as_str() {
                        "up" => PartitionState::Up,
                        "down" => PartitionState::Down,
                        "drain" => PartitionState::Drain,
                        "inactive" => PartitionState::Inactive,
                        _ => return self.fail("slurm_update error: Invalid partition state"),
                    });
                }
                _ => return self.fail(unsupported(pair.word)),
            }
        }
        match (name, state) {
            (Some(name), Some(state)) => {
                self.apply(Request::UpdatePartition { name, state });
            }
            _ => self.fail("No changes specified"),
        }
    }

    /// Makes a request about a node or partition.
    fn apply(&mut self, request: Request) {
        self.acted = true;
        let why = match self.target.connect().and_then(|mut c| c.request(request)) {
            Ok(Reply::Failed(failed)) => match failed.into_iter().next() {
                Some((_, why)) => why,
                None => return,
            },
            Ok(Reply::Refused(why)) => why,
            Ok(_) => return self.lost("slurm_update", &CtlError::Unexpected),
            Err(why) => return self.lost("slurm_update", &why),
        };
        if self.answers_programs() {
            self.status = 1;
            return agent::Error::refused(&why, None).report(None);
        }
        self.fail(format_args!("slurm_update error: {why}"));
        if let Some(detail) = ctl::detail(&why).filter(|_| !self.options.quiet) {
            eprintln!("{detail}");
        }
    }
}
