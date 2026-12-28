//! The jobs: listing, cancelling and changing them.

use purr_conf::grammar;
use purr_core::msg::{ApiError, ErrorCode, JobSel, Reply, Request, SignalScope};
use purr_core::time::Span;
use purr_core::view::{JobFilter, JobsView};
use purr_net::json::Value;

use super::reply::{Failure, during};
use super::route::Call;
use super::values::{self, Number};
use crate::ctl::{Controller, CtlError};
use crate::facts::{self, Facts, People};
use crate::json::{Json, Num};
use crate::scancel::{self, Filters, Named};
use crate::scontrol::update::{self, Pair};
use crate::{args, jobjson, text};

const LOAD: &str = "slurm_load_jobs";
const KILL: &str = "slurm_kill_job";
const UPDATE: &str = "slurm_update";

/// The job the path names, perhaps a step of it.
fn named(call: &Call) -> Result<Named, Failure> {
    let word = call.args.first().map_or("", String::as_str);
    scancel::named(word).map_err(|_| {
        let why = ErrorCode::InvalidJobId.text();
        Failure::new(400, why, format!("{word} is no job id"), LOAD)
    })
}

/// The job objects, as `scontrol show job --json` has them.
fn document(call: &mut Call, j: &mut Json, view: &JobsView, fold: bool) -> Result<(), Failure> {
    let config = call.way.ctl().and_then(Controller::config);
    let config = config.map_err(during(LOAD))?;
    let people = People::default();
    let facts = Facts {
        view,
        config: Some(&config),
        people: &people,
    };
    jobjson::members(j, &[(facts::rows(&view.jobs, fold), facts)]);
    call.cluster.clone_from(&view.names.cluster);
    Ok(())
}

pub(super) fn list(call: &mut Call, j: &mut Json) -> Result<(), Failure> {
    let view = call.way.ctl().and_then(|c| c.jobs(JobFilter::default()));
    let view = view.map_err(during(LOAD))?;
    document(call, j, &view, true)
}

pub(super) fn one(call: &mut Call, j: &mut Json) -> Result<(), Failure> {
    let sel = named(call)?.sel;
    let filter = JobFilter {
        jobs: vec![sel.clone()],
        ..JobFilter::default()
    };
    let view = call.way.ctl().and_then(|c| c.jobs(filter));
    let view = view.map_err(during(LOAD))?;
    if view.jobs.is_empty() {
        let why = format!("there is no job {sel}");
        return Err(Failure::missing(ErrorCode::InvalidJobId, why, LOAD));
    }
    // A task asked for by its own id is shown under it, not folded into the array.
    let mut jobs = view.jobs.iter();
    let fold = jobs.any(|job| job.array.is_some_and(|a| a.base == sel.job));
    document(call, j, &view, fold)
}

/// Makes a request whose answer is what failed of it.
pub(super) fn changed(
    call: &mut Call,
    request: Request,
    source: &'static str,
) -> Result<Vec<(JobSel, ApiError)>, Failure> {
    let reply = call.way.ctl().and_then(|c| c.request(request));
    match reply.map_err(during(source))? {
        Reply::Failed(failed) => Ok(failed),
        Reply::Refused(why) => Err(Failure::refused(&why, source)),
        Reply::Submitted { .. }
        | Reply::Estimate { .. }
        | Reply::Reserved(_)
        | Reply::Event(_)
        | Reply::Accounted(_)
        | Reply::Undone { .. }
        | Reply::Service(_)
        | Reply::Sweep(_)
        | Reply::Dispatch(_)
        | Reply::Federation(_)
        | Reply::Artifact(_, _) => Err(Failure::lost(&CtlError::Unexpected, source)),
    }
}

fn signal(name: Option<&str>) -> Result<Option<i32>, Failure> {
    let number = name.map(grammar::signal).transpose();
    number.map_err(|e| Failure::bad(e.to_string()))
}

/// Who receives a signal, from Slurm's flags.
fn receivers<'a>(flags: impl IntoIterator<Item = &'a str>) -> Result<SignalScope, Failure> {
    let mut scope = SignalScope::default();
    for flag in flags.into_iter().filter(|f| !f.is_empty()) {
        scope = match flag {
            "BATCH_JOB" => SignalScope::Batch,
            "FULL_JOB" => SignalScope::Full,
            other => {
                let why = format!("the flag {other} is not supported");
                return Err(Failure::bad(why));
            }
        };
    }
    Ok(scope)
}

pub(super) fn cancel(call: &mut Call, j: &mut Json) -> Result<(), Failure> {
    let named = named(call)?;
    let flags = call.param("flags").unwrap_or_default().split(',');
    let request = Request::Cancel {
        jobs: vec![named.sel],
        signal: signal(call.param("signal"))?,
        scope: match named.step {
            Some(step) => step,
            None => receivers(flags)?,
        },
    };
    if let Some((_, why)) = changed(call, request, KILL)?.into_iter().next() {
        return Err(Failure::refused(&why, KILL));
    }
    j.arr("status", |_| {});
    Ok(())
}

/// What a `kill_jobs_msg` asks for.
#[derive(Default)]
struct Wanted {
    ids: Vec<Named>,
    filters: Filters,
    signal: Option<i32>,
    scope: SignalScope,
}

impl Wanted {
    fn read(call: &mut Call) -> Result<Self, Failure> {
        let mut wanted = Self::default();
        let mut ignored = Vec::new();
        for (name, value) in &call.object()? {
            wanted.take(name, value, &mut ignored)?;
        }
        for why in ignored {
            call.warn(why, KILL);
        }
        if wanted.ids.is_empty() && wanted.filters.said.is_empty() {
            return Err(Failure::bad("No job identification provided"));
        }
        Ok(wanted)
    }

    fn take(
        &mut self,
        name: &str,
        value: &Value,
        ignored: &mut Vec<String>,
    ) -> Result<(), Failure> {
        let one = || values::text(value, name);
        let filters = &mut self.filters;
        let filtered = match name {
            "jobs" => {
                for word in values::list(value, name)? {
                    let named = scancel::named(word);
                    let bad = |_| Failure::bad(format!("{word} is no job id"));
                    self.ids.push(named.map_err(bad)?);
                }
                false
            }
            "signal" => {
                self.signal = signal(one()?)?;
                false
            }
            "flags" => {
                self.scope = receivers(values::list(value, name)?)?;
                false
            }
            "account" => {
                filters.account = one()?.into_iter().map(str::to_owned).collect();
                !filters.account.is_empty()
            }
            "job_name" => {
                filters.name = one()?.into_iter().map(str::to_owned).collect();
                !filters.name.is_empty()
            }
            "reservation" => {
                filters.reservation = one()?.into_iter().map(str::to_owned).collect();
                !filters.reservation.is_empty()
            }
            "partition" => {
                filters.partitions = crate::glob::list(one()?).map_err(Failure::bad)?;
                !filters.partitions.is_empty()
            }
            "user_name" | "user_id" => match one()? {
                Some(user) => {
                    let unknown = || Failure::bad(format!("Invalid user id: {user}"));
                    filters.uid = Some(args::uid(user).ok_or_else(unknown)?);
                    true
                }
                None => false,
            },
            "job_state" => {
                for state in values::list(value, name)? {
                    let bad = |_| Failure::bad(format!("Invalid job state specified: {state}"));
                    filters.states.push(scancel::state(state).map_err(bad)?);
                }
                !filters.states.is_empty()
            }
            "nodes" => {
                filters.nodes = values::hosts(&values::list(value, name)?)?;
                !filters.nodes.is_empty()
            }
            "qos" => {
                filters.qos = one()?.into_iter().map(str::to_owned).collect();
                !filters.qos.is_empty()
            }
            "wckey" => match one()? {
                Some(asked) => {
                    // As scancel does: what nothing has matches nothing.
                    filters.nothing = true;
                    ignored.push(format!("there is no {name} {asked} here"));
                    true
                }
                None => false,
            },
            _ => {
                ignored.push(format!("{name} is not known and has no effect"));
                false
            }
        };
        if filtered {
            // The HTTP action has no wildcard opt-in. Never silently
            // broaden one of its filters through a client-side match.
            if matches!(
                name,
                "account" | "job_name" | "reservation" | "partition" | "nodes" | "qos"
            ) && values::list(value, name)?
                .iter()
                .any(|n| crate::glob::magic(n))
            {
                return Err(Failure::bad(
                    "wildcards are unavailable for HTTP cancellation",
                ));
            }
            filters.said.push(name.to_owned());
        }
        Ok(())
    }
}

pub(super) fn cancel_many(call: &mut Call, j: &mut Json) -> Result<(), Failure> {
    let wanted = Wanted::read(call)?;
    let mut jobs: Vec<JobSel> = wanted.ids.iter().map(|id| id.sel.clone()).collect();
    if !wanted.filters.said.is_empty() {
        let filter = JobFilter {
            jobs,
            brief: true,
            ..JobFilter::default()
        };
        let view = call.way.ctl().and_then(|c| c.jobs(filter));
        let view = view.map_err(during(LOAD))?;
        let named =
            |job| wanted.ids.is_empty() || wanted.ids.iter().any(|i| facts::covers(&i.sel, job));
        jobs = view
            .jobs
            .iter()
            .filter(|job| wanted.filters.matches(job, &view) && named(job))
            .map(|job| scancel::only(job))
            .collect();
    }
    let failed = if jobs.is_empty() {
        Vec::new()
    } else {
        let request = Request::Cancel {
            jobs,
            signal: wanted.signal,
            scope: wanted.scope,
        };
        changed(call, request, KILL)?
    };
    j.arr("status", |j| {
        for (sel, why) in &failed {
            j.obj("", |j| {
                j.str("step_id", &sel.to_string());
                j.num("job_id", Num::from(Some(sel.job.0)));
                j.obj("error", |j| {
                    j.str("string", why.code.text());
                    j.raw("code", -1);
                    j.str("message", &why.to_string());
                });
            });
        }
    });
    Ok(())
}

/// Words of `scontrol update`, and whether to hold the job or release it.
type Words = (Vec<(&'static str, String)>, Option<bool>);

/// What a `job_desc_msg` says in the words of `scontrol update`.
fn words(members: &[(String, Value)]) -> Result<Words, Failure> {
    let (mut words, mut hold) = (Vec::new(), None);
    for (name, value) in members {
        let count = || match values::number(value, name)? {
            Number::Is(n) if n >= 0 => Ok(Some(n.to_string())),
            Number::Is(_) => Err(Failure::bad(format!("{name} is negative"))),
            Number::Infinite => Ok(Some("UNLIMITED".to_owned())),
            Number::Unset => Ok(None),
        };
        let text = || values::text(value, name).map(|t| t.map(str::to_owned));
        let (key, word) = match name.as_str() {
            "hold" => {
                hold = values::flag(value, name)?;
                continue;
            }
            "time_limit" if value.as_str().is_some() => {
                let word = value.as_str().unwrap_or_default();
                grammar::duration(word).map_err(|why| Failure::bad(why.0))?;
                ("timelimit", Some(word.to_owned()))
            }
            "time_limit" => ("timelimit", count()?),
            "priority" => ("priority", count()?),
            "nice" => ("nice", values::set(value, name)?.map(|n| n.to_string())),
            "name" => ("name", text()?),
            "account" => ("account", text()?),
            "qos" => ("qos", text()?),
            // An empty one takes it away.
            "comment" => ("comment", value.as_str().map(str::to_owned)),
            "reservation" => ("reservationname", value.as_str().map(str::to_owned)),
            "begin_time" => ("starttime", values::instant(value, name)?),
            "dependency" => ("dependency", value.as_str().map(str::to_owned)),
            "partition" => {
                if value.as_str().is_some_and(crate::glob::magic) {
                    return Err(Failure::bad("HTTP changes require explicit partitions"));
                }
                ("partition", text()?)
            }
            "requeue" => (
                "requeue",
                values::flag(value, name)?.map(|on| u8::from(on).to_string()),
            ),
            other => {
                let why = format!("Update of this parameter is not supported: {other}");
                return Err(Failure::bad(why));
            }
        };
        words.extend(word.map(|w| (key, w)));
    }
    Ok((words, hold))
}

pub(super) fn update(call: &mut Call, j: &mut Json) -> Result<(), Failure> {
    let sel = named(call)?.sel;
    let (words, hold) = words(&call.object()?)?;
    if words.is_empty() && hold.is_none() {
        return Err(Failure::bad("No changes specified"));
    }
    let now = text::now();
    let changes: Result<Vec<_>, _> = words
        .iter()
        .map(|(key, value)| {
            let pair = Pair {
                key: (*key).to_owned(),
                value,
                word: key,
            };
            update::change(&pair, Span(0), now)
        })
        .collect();
    let changes = changes.map_err(Failure::bad)?;
    let mut failed = Vec::new();
    match hold {
        Some(true) => {
            let request = Request::Hold {
                jobs: vec![sel.clone()],
                as_user: false,
            };
            failed = changed(call, request, UPDATE)?;
        }
        Some(false) => {
            failed = changed(call, Request::Release(vec![sel.clone()]), UPDATE)?;
        }
        None => {}
    }
    if !changes.is_empty() {
        let request = Request::Update {
            jobs: sel.clone(),
            changes,
        };
        failed.extend(changed(call, request, UPDATE)?);
    }
    if let Some((_, why)) = failed.into_iter().next() {
        return Err(Failure::refused(&why, UPDATE));
    }
    j.arr("results", |j| {
        j.obj("", |j| {
            j.raw("job_id", sel.job);
            j.str("step_id", "");
            j.str("error", "");
            j.raw("error_code", 0);
            j.str("why", "");
        });
    });
    Ok(())
}
