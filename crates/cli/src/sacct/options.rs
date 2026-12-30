//! The options of `sacct`, and which jobs and steps they select.

use purr_conf::grammar;
use purr_core::job::{Job, JobState, StepId};
use purr_core::msg::JobSel;
use purr_core::time::{Span, Time};
use purr_core::view::ME;
use purr_sys::localtime::{self, Local};

use super::OPTIONS;
use super::fields::{Field, all_fields, field};
use crate::agent;
use crate::args::{self, Args, items};
use crate::facts::{self, Facts};
use crate::text::{self, TimeStyle};
use crate::{Stop, help, multi};

const DEFAULT: &str = "JobID,JobName,Partition,Account,AllocCPUS,State,ExitCode";
const BRIEF: &str = "JobID,State,ExitCode";
const LONG: &str = "JobID,JobIDRaw,JobName,Partition,MaxVMSize,MaxVMSizeNode,MaxVMSizeTask,\
AveVMSize,MaxRSS,MaxRSSNode,MaxRSSTask,AveRSS,MaxPages,MaxPagesNode,MaxPagesTask,AvePages,\
MinCPU,MinCPUNode,MinCPUTask,AveCPU,NTasks,AllocCPUS,Elapsed,State,ExitCode,AveCPUFreq,\
ReqCPUFreqMin,ReqCPUFreqMax,ReqCPUFreqGov,ReqMem,ConsumedEnergy,MaxDiskRead,MaxDiskReadNode,\
MaxDiskReadTask,AveDiskRead,MaxDiskWrite,MaxDiskWriteNode,MaxDiskWriteTask,AveDiskWrite,\
ReqTRES,AllocTRES,TRESUsageInAve,TRESUsageInMax,TRESUsageInMaxNode,TRESUsageInMaxTask,\
TRESUsageInMin,TRESUsageInMinNode,TRESUsageInMinTask,TRESUsageInTot,TRESUsageOutMax,\
TRESUsageOutMaxNode,TRESUsageOutMaxTask,TRESUsageOutAve,TRESUsageOutTot";

/// Which steps of a job a `-j` entry names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Part {
    Whole,
    Step(StepId),
    /// A step no job here has, such as `.extern`.
    Nothing,
}

// GUARDRAIL-ALLOW(DESIGN-BOOL-STATE-MATRIX): owner=API-DESIGN reason=orthogonal CLI flags (header, allocations, nothing, duplicates, array, truncate, no_convert, expand, json, scripts, agent)
#[derive(Debug)]
pub(crate) struct Options {
    pub(super) fields: Vec<Field>,
    /// Delimiter, and whether it also ends each line.
    pub(super) parsable: Option<(String, bool)>,
    pub(super) header: bool,
    pub(super) allocations: bool,
    pub(super) jobs: Vec<(JobSel, Part)>,
    /// `None` for every user.
    pub(super) uids: Option<Vec<u32>>,
    pub(super) user_masks: Vec<String>,
    states: Vec<JobState>,
    pub(super) since: Time,
    pub(super) until: Time,
    names: Vec<String>,
    partitions: Vec<String>,
    accounts: Vec<String>,
    qos: Vec<String>,
    wckeys: Vec<String>,
    nodes: Vec<String>,
    gids: Vec<u32>,
    group_masks: Vec<String>,
    node_count: Option<(u64, u64)>,
    cpu_count: Option<(u64, u64)>,
    limit: (Option<Span>, Option<Span>),
    reason: Option<String>,
    constraint: Option<String>,
    /// A filter on something that does not exist here.
    nothing: bool,
    pub(super) duplicates: bool,
    pub(super) array: bool,
    pub(super) truncate: bool,
    pub(super) unit: Option<usize>,
    pub(super) no_convert: bool,
    pub(super) expand: bool,
    pub(super) json: bool,
    pub(super) scripts: bool,
    pub(super) clusters: Option<String>,
    /// `--scope`: jobs of this scope and those below it.
    pub(super) scope: Option<String>,
    /// Agent mode, and no format was asked for.
    pub(super) agent: bool,
    pub(super) warnings: Vec<String>,
}

fn fail(what: impl std::fmt::Display) -> Stop {
    Stop::error("sacct", what)
}

fn fatal(what: impl std::fmt::Display) -> Stop {
    Stop::Fail(format!("sacct: fatal: {what}\n"))
}

/// `-j`: `123`, `123_4`, `123.batch`, `123.0`.
fn job_entry(text: &str) -> Result<(JobSel, Part), Stop> {
    let bad = || fatal(format_args!("Bad job/step specified: {text}"));
    let (job, step) = text
        .split_once('.')
        .map_or((text, None), |(j, s)| (j, Some(s)));
    let part = match step {
        None => Part::Whole,
        Some("batch") => Part::Step(StepId::Batch),
        Some("extern" | "interactive") => Part::Nothing,
        Some(n) => Part::Step(StepId::Num(n.parse().map_err(|_| bad())?)),
    };
    Ok((grammar::job_sel(job).map_err(|_| bad())?, part))
}

/// A `--state` name; `None` for a state no job here is ever in.
fn state_entry(name: &str) -> Result<Option<JobState>, Stop> {
    let upper = name.to_ascii_uppercase();
    let base = JobState::ALL
        .into_iter()
        .find(|s| s.name() == upper || s.code() == upper);
    match (base, upper.as_str()) {
        (Some(state), _) => Ok(Some(state)),
        (None, "RQ" | "REQUEUED" | "RS" | "RESIZING" | "RV" | "REVOKED") => Ok(None),
        (None, "CF" | "CG" | "COMPLETING" | "SE" | "SO" | "ST" | "RD" | "RF" | "RH" | "SI") => {
            Err(fatal(format_args!(
                "job state {name} is not supported / accounted"
            )))
        }
        _ => Err(fatal(format_args!("unrecognized job state value '{name}'"))),
    }
}

/// `min[-max]`.
fn range(value: &str) -> Option<(u64, u64)> {
    let (low, high) = value.split_once('-').unwrap_or((value, value));
    Some((low.parse().ok()?, high.parse().ok()?))
}

/// Midnight at the start of the day.
fn midnight(now: Time) -> Time {
    let today = localtime::local(now.secs());
    let midnight = Local {
        hour: 0,
        minute: 0,
        second: 0,
        ..today
    };
    localtime::unix(&midnight).map_or(Time(0), Time::from_secs)
}

fn users(args: &Args, jobs: bool, patterns: &mut Vec<String>) -> Result<Option<Vec<u32>>, Stop> {
    let Some(names) = args.get("uid").or_else(|| args.get("user")) else {
        let root = rustix::process::getuid().is_root();
        let everyone = args.has("allusers") || root || jobs || args.has("nodelist");
        return Ok((!everyone).then(|| vec![ME]));
    };
    if items(Some(names)).any(|n| n == "-1") {
        return Ok(None);
    }
    let uid =
        |name: &str| args::whose(name).ok_or_else(|| fail(format_args!("Invalid user id: {name}")));
    let mut uids = Vec::new();
    for name in crate::glob::list(Some(names)).map_err(fail)? {
        if crate::glob::magic(&name) {
            patterns.push(name);
        } else {
            uids.push(uid(&name)?);
        }
    }
    Ok(Some(uids))
}
pub(super) fn parse(
    args: Vec<String>,
    env: &dyn Fn(&str) -> Option<String>,
    now: Time,
) -> Result<Options, Stop> {
    let var = |name: &str| env(name).filter(|v| !v.is_empty());
    let args = Args::command("sacct", OPTIONS, help::SACCT, args, &[])?;
    if args.has("helpformat") {
        let names: Vec<String> = all_fields().map(|f| format!("{:<19}", f.name)).collect();
        let lines = names.chunks(4).map(|c| c.join(" ") + "\n").collect();
        return Err(Stop::Print(lines));
    }
    for (name, why) in [
        ("completion", "there is no job completion log"),
        ("file", "there is no job completion log"),
        ("yaml", "YAML output is not supported, use --json"),
        ("env-vars", "job environments cannot be shown"),
    ] {
        if args.has(name) {
            return Err(fail(format_args!("--{name}: {why}")));
        }
    }
    let opt = |name: &str| args.get(name).map(str::to_owned);
    let warnings = ["federation", "associations"]
        .iter()
        .filter(|n| args.has(n))
        .map(|n| format!("sacct: error: --{n}: there is nothing of this kind here\n"))
        .collect::<Vec<_>>();

    let explicit = opt("format");
    if args.has("long") && explicit.is_some() {
        return Err(fatal(
            "Options -o(--format) and -l(--long) are mutually exclusive. Please remove one and \
             retry.",
        ));
    }
    let format = explicit.unwrap_or_else(|| match () {
        () if args.has("long") => LONG.to_owned(),
        () if args.has("brief") => BRIEF.to_owned(),
        () => var("SACCT_FORMAT").unwrap_or_else(|| DEFAULT.to_owned()),
    });
    let mut fields = Vec::new();
    for spec in items(Some(&format)) {
        if spec.eq_ignore_ascii_case("all") {
            fields.extend(all_fields());
        } else {
            let bad = || fail(format_args!("Invalid field requested: \"{spec}\""));
            fields.push(field(spec).ok_or_else(bad)?);
        }
    }

    let delimiter = opt("delimiter").unwrap_or_else(|| "|".to_owned());
    let parsable = if args.has("parsable2") {
        Some((delimiter, false))
    } else {
        args.has("parsable").then_some((delimiter, true))
    };
    let jobs: Vec<(JobSel, Part)> = args
        .get("jobs")
        .map(grammar::job_items)
        .transpose()
        .map_err(fail)?
        .unwrap_or_default()
        .into_iter()
        .map(job_entry)
        .collect::<Result<_, _>>()?;
    let mut states = Vec::new();
    let mut absent_state = false;
    for name in items(args.get("state")) {
        match state_entry(name)? {
            Some(state) => states.push(state),
            None => absent_state = true,
        }
    }

    let instant = |name: &str| {
        let value = args.get(name);
        let value = value.map(|v| grammar::instant(v, now, true));
        value
            .transpose()
            .map_err(|bad| Stop::Fail(format!("{bad}\n")))
    };
    let (from, to) = (instant("starttime")?, instant("endtime")?);
    let by_state = !states.is_empty() || absent_state;
    let since = from.unwrap_or(match () {
        () if !jobs.is_empty() => Time(0),
        () if by_state => now,
        () => midnight(now),
    });
    let until = to.unwrap_or_else(|| match () {
        () if by_state && jobs.is_empty() => since,
        () if by_state => from.unwrap_or(now),
        () => now,
    });
    if since > until {
        let style = TimeStyle::Standard;
        let (a, b) = (style.show(since, now), style.show(until, now));
        let what = format_args!("Start time ({a}) requested is after end time ({b}).");
        return Err(fail(what));
    }

    let unit = match args.get("units") {
        Some(letter) => Some(text::unit(letter).ok_or_else(|| {
            Stop::Fail(format!(
                "sacct: error: Invalid unit type '{letter}'. Use K, M, G, T or P, optionally followed by B or iB\n\
                 sacct: fatal: Invalid unit type\n"
            ))
        })?),
        None => None,
    };
    let ranged = |name: &str| {
        let value = args.get(name);
        let bad = |v| fail(format_args!("Invalid --{name}: {v}"));
        value.map(|v| range(v).ok_or_else(|| bad(v))).transpose()
    };
    let span = |name: &str| {
        let value = args.get(name);
        value
            .map(|v| grammar::duration(v).map_err(fail))
            .transpose()
    };
    let owned = |value: Option<&str>| crate::glob::list(value).map_err(fail);
    let mut user_masks = Vec::new();
    let mut group_masks = Vec::new();
    let mut gids = Vec::new();
    for name in owned(args.get("gid").or_else(|| args.get("group")))? {
        if crate::glob::magic(&name) {
            group_masks.push(name);
            continue;
        }
        let found = name
            .parse()
            .ok()
            .or_else(|| purr_sys::user::group_id(&name));
        gids.push(found.ok_or_else(|| fail(format_args!("Invalid group id: {name}")))?);
    }
    let nodes = match args.get("nodelist") {
        Some(hosts) => purr_core::hostlist::patterns(hosts, 10_000, false)
            .ok_or_else(|| fail(format_args!("Invalid node name {hosts}")))?,
        None => Vec::new(),
    };
    let scripts = args.has("batch-script");
    if scripts && jobs.is_empty() {
        return Err(fatal(
            "When requesting job scripts you must also request specific jobs with the '-j' \
             option.",
        ));
    }
    if scripts && jobs.iter().any(|(_, part)| *part != Part::Whole) {
        return Err(fail("--batch-script needs jobs or array tasks, not steps"));
    }
    let clusters = args.get("clusters").or_else(|| args.get("cluster"));
    let clusters = clusters.or_else(|| args.has("allclusters").then_some("all"));
    // Naming a format on the command line asks for Slurm's answer.
    let shaped = ["format", "parsable", "parsable2", "json", "batch-script"];
    let agent =
        agent::formatted(env("PURR_AGENT")) && !shaped.iter().any(|option| args.has(option));
    Ok(Options {
        fields,
        parsable,
        header: !args.has("noheader"),
        allocations: args.has("allocations"),
        uids: users(&args, !jobs.is_empty(), &mut user_masks)?,
        user_masks,
        group_masks,
        jobs,
        states,
        since,
        until,
        names: owned(args.get("name"))?,
        partitions: owned(args.get("partition"))?,
        accounts: owned(args.get("accounts"))?,
        nodes,
        gids,
        node_count: ranged("nnodes")?,
        cpu_count: ranged("ncpus")?,
        limit: (span("timelimit-min")?, span("timelimit-max")?),
        reason: opt("reason"),
        constraint: opt("constraints"),
        qos: owned(args.get("qos"))?,
        wckeys: owned(args.get("wckeys"))?,
        nothing: args.has("flags") || absent_state,
        duplicates: args.has("duplicates"),
        array: agent || args.has("array"),
        truncate: args.has("truncate"),
        unit,
        no_convert: args.has("noconvert"),
        expand: args.has("expand-patterns"),
        json: args.has("json"),
        scripts,
        clusters: multi::list(clusters.map(str::to_owned), env),
        scope: args.get("scope").map(agent::within),
        agent,
        warnings,
    })
}

/// Whether a `-j` entry is about this job.
pub(super) fn names(sel: &JobSel, job: &Job) -> bool {
    let task = job.array.filter(|a| a.base == sel.job);
    sel.job == job.id && sel.tasks.is_none() || task.is_some_and(|a| sel.includes(Some(a.task)))
}

/// Whether a job belongs in the listing: the time window, the states and the other filters.
pub(super) fn selected(job: &Job, facts: &Facts<'_>, options: &Options) -> bool {
    let (from, to) = (options.since, options.until);
    let started = job.start.filter(|_| job.alloc.is_some());
    let eligible = facts.eligible(job);
    let in_window = if options.states.is_empty() {
        let there = if options.jobs.is_empty() {
            eligible.is_some_and(|t| t <= to)
        } else {
            job.submit <= to
        };
        there && job.end.is_none_or(|t| t >= from)
    } else {
        options.states.iter().any(|state| match state {
            JobState::Pending => {
                job.state == JobState::Pending
                    && eligible.is_some_and(|t| t <= to)
                    && started.is_none_or(|t| t >= from)
            }
            // Any job that was running at some time in the window.
            JobState::Running => {
                started.is_some_and(|t| t <= to) && job.end.is_none_or(|t| t > from)
            }
            JobState::Suspended => job.state == JobState::Suspended,
            state => job.state == *state && job.end.is_some_and(|t| t >= from && t <= to),
        })
    };
    let spec = &job.spec;
    let same = |wanted: &[String], found: &str| {
        wanted.is_empty() || wanted.iter().any(|w| crate::glob::matches(w, found, true))
    };
    let within = |range: Option<(u64, u64)>, n: u32| {
        range.is_none_or(|(low, high)| (low..=high).contains(&u64::from(n)))
    };
    let partitions = facts.partitions(job);
    let on_node = |w: &String| {
        facts
            .node_names(job)
            .iter()
            .any(|n| crate::glob::matches(w, n, false))
    };
    in_window
        && !options.nothing
        && (options.jobs.is_empty() || options.jobs.iter().any(|(sel, _)| names(sel, job)))
        && options.uids.as_ref().is_none_or(|u| {
            facts.view.asked_for(u, spec.cred.uid)
                || !options.user_masks.is_empty()
                    && crate::glob::any(
                        &options.user_masks,
                        &facts.people.user_in(facts.view, spec.cred.uid),
                    )
        })
        && (options.gids.is_empty() && options.group_masks.is_empty()
            || options.gids.contains(&spec.cred.gid)
            || !options.group_masks.is_empty()
                && crate::glob::any(&options.group_masks, &facts.people.group(spec.cred.gid)))
        && same(&options.names, &spec.name)
        && same(&options.qos, facts::qos(job))
        && same(
            &options.accounts,
            spec.account.as_deref().unwrap_or_default(),
        )
        && same(&options.wckeys, spec.wckey.as_deref().unwrap_or_default())
        && (options.partitions.is_empty()
            || partitions
                .split(',')
                .any(|p| crate::glob::any(&options.partitions, p)))
        && (options.nodes.is_empty() || options.nodes.iter().any(on_node))
        && within(options.node_count, facts.nodes(job))
        && within(options.cpu_count, facts.cpus(job))
        && options.limit.0.is_none_or(|l| job.limit >= l)
        && options.limit.1.is_none_or(|l| job.limit <= l)
        && options
            .reason
            .as_ref()
            .is_none_or(|r| job.reason.name().eq_ignore_ascii_case(r))
        && options.constraint.as_ref().is_none_or(|c| {
            let have = spec.res.constraint.as_ref();
            have.is_some_and(|have| have.to_string() == *c)
        })
}
