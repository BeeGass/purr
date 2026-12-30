//! The options of `squeue`: which jobs are listed, in which columns and in what order.

use std::time::Duration;

use purr_conf::grammar;
use purr_core::job::{Job, JobState, StepId};
use purr_core::msg::JobSel;
use purr_core::queue_view::QueueRow;
use purr_core::time::Span;
use purr_core::view::ME;

use super::OPTIONS;
use super::columns::{COLUMNS, STEP_COLUMNS};
use crate::args::{self, Args, items};
use crate::facts;
use crate::table::{self, Heading, Layout};
use crate::{Stop, agent, help, multi};

const PLAIN: &str = "%.18i %.9P %.8j %.8u %.2t %.10M %.6D %R";
const LONG: &str = "%.18i %.9P %.8j %.8u %.8T %.10M %.9l %.6D %R";
const START: &str = "%.18i %.9P %.8j %.8u %.2t %.19S %.6D %20Y %R";
const STEPS: &str = "%.15i %.8j %.9P %.8u %.9M %N";
const STATE_ONLY: &str = "%.18i %.2t";

/// Letters `--sort` takes; those of `IGNORED_SORT` are accepted and do nothing.
const SORT_LETTERS: &str = "BCdDegGHiIjJlLmMNpPQStTuUvVz";
const IGNORED_SORT: &str = "bcfhnO";

const VALID_STATES: &str = "pending,running,suspended,completed,cancelled,failed,timeout,\
node_fail,preempted,boot_fail,deadline,out_of_memory,completing,configuring,expediting,\
resizing,resv_del_hold,requeued,requeue_fed,requeue_hold,revoked,signaling,special_exit,\
stage_out,stopped";

/// Flags that `--states` takes and no job here ever has.
const NEVER_SET: &str = "CONFIGURING CF EXPEDITING RESIZING RS RESV_DEL_HOLD RD REQUEUED RQ \
REQUEUE_FED RF REVOKED RV SIGNALING SI STAGE_OUT SO STOPPED ST";

/// A state `--states` can ask for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Wanted {
    Base(JobState),
    Completing,
    RequeueHold,
    SpecialExit,
    /// A flag no job here ever has.
    Never,
}

impl Wanted {
    fn parse(name: &str) -> Option<Self> {
        let name = name.to_ascii_uppercase();
        let base = JobState::ALL
            .into_iter()
            .find(|s| s.name() == name || s.code() == name);
        if let Some(state) = base {
            return Some(Self::Base(state));
        }
        match name.as_str() {
            "COMPLETING" | "CG" => Some(Self::Completing),
            "REQUEUE_HOLD" | "RH" => Some(Self::RequeueHold),
            "SPECIAL_EXIT" | "SE" => Some(Self::SpecialExit),
            other => table::among(NEVER_SET, other).then_some(Self::Never),
        }
    }

    pub(super) fn matches(self, job: &Job) -> bool {
        match self {
            Self::Base(state) => {
                job.state == state
                    && job.ending.is_none()
                    && !facts::requeue_held(job)
                    && !facts::special_exit(job)
            }
            Self::Completing => job.ending.is_some(),
            Self::RequeueHold => facts::requeue_held(job),
            Self::SpecialExit => facts::special_exit(job),
            Self::Never => false,
        }
    }

    pub(super) fn matches_row(self, row: &QueueRow) -> bool {
        match self {
            Self::Base(state) => {
                row.state == state
                    && !row.is_completing()
                    && !row.requeue_held()
                    && !row.special_exit()
            }
            Self::Completing => row.is_completing(),
            Self::RequeueHold => row.requeue_held(),
            Self::SpecialExit => row.special_exit(),
            Self::Never => false,
        }
    }
}

/// Options about things purr does not have, with what to say about them.
const WITHOUT: &[(&str, &str)] = &[
    ("array-unique", "every task is listed as it is"),
    ("cluster-constraint", "there are no federations"),
    ("federation", "there are no federations"),
    ("sibling", "there are no federations"),
    ("priority", "one line is shown for each job"),
];

// GUARDRAIL-ALLOW(DESIGN-BOOL-STATE-MATRIX): owner=API-DESIGN reason=orthogonal CLI flags (not_me, custom, all, array, steps, header, banner, json, no_convert, expand, agent)
#[derive(Debug)]
pub(super) struct Options {
    pub(super) layout: Layout<Heading>,
    pub(super) jobs: Vec<JobSel>,
    pub(super) uids: Option<Vec<u32>>,
    pub(super) user_masks: Vec<String>,
    pub(super) not_me: bool,
    pub(super) states: Option<Vec<Wanted>>,
    pub(super) partitions: Vec<String>,
    pub(super) names: Vec<String>,
    pub(super) accounts: Vec<String>,
    pub(super) qos: Vec<String>,
    pub(super) reservations: Vec<String>,
    /// `--licenses`: jobs that ask for one of these.
    pub(super) licenses: Vec<String>,
    pub(super) nodes: Vec<String>,
    /// Letter, column name and whether it sorts downwards.
    pub(super) sort: Vec<(char, &'static str, bool)>,
    pub(super) over: Option<Span>,
    pub(super) under: Option<Span>,
    /// The format is the user's own, so clusters are not named in front of its rows.
    pub(super) custom: bool,
    pub(super) all: bool,
    pub(super) array: bool,
    pub(super) steps: bool,
    pub(super) step_ids: Vec<(JobSel, StepId)>,
    pub(super) header: bool,
    pub(super) banner: bool,
    pub(super) json: bool,
    pub(super) no_convert: bool,
    pub(super) expand: bool,
    pub(super) iterate: Option<Duration>,
    pub(super) clusters: Option<String>,
    /// `--scope`: jobs of this scope and those below it.
    pub(super) scope: Option<String>,
    /// Agent mode, and no format was asked for.
    pub(super) agent: bool,
    /// Lines for standard error that do not stop the command.
    pub(super) warnings: Vec<String>,
}

fn fail(what: impl std::fmt::Display) -> Stop {
    Stop::error("squeue", what)
}

pub(super) fn parse(
    args: Vec<String>,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<Options, Stop> {
    let var = |name: &str| env(name).filter(|v| !v.is_empty());
    let args = Args::command("squeue", OPTIONS, help::SQUEUE, args, &["jobs", "steps"])?;
    let opt = |name: &str| args.get(name).map(str::to_owned);
    if args.has("helpformat") || args.has("helpFormat") {
        let listing = table::help(COLUMNS);
        return Err(Stop::Print(format!(
            "Columns for --format (-o) and --Format (-O):\n{listing}"
        )));
    }
    if let Some(word) = args.operands.first() {
        return Err(fail(format_args!("Unrecognized option: {word}")));
    }
    if args.has("yaml") {
        return Err(fail("--yaml: YAML output is not supported, use --json"));
    }
    let mut warnings: Vec<String> = WITHOUT
        .iter()
        .filter(|w| args.has(w.0))
        .map(|(name, why)| format!("squeue: error: --{name}: {why}\n"))
        .collect();

    let (mut format, mut long_format) = (opt("format"), opt("Format"));
    let (long, start, steps) = (args.has("long"), args.has("start"), args.has("steps"));
    if format.is_some() && long_format.is_some() {
        return Err(fail("-O (--Format) is incompatible with -o (--format)"));
    }
    table::long_alone("squeue", long, format.is_some(), long_format.is_some())?;
    if !(long || start || steps) && format.is_none() && long_format.is_none() {
        format = var("SQUEUE_FORMAT");
        if format.is_none() {
            long_format = var("SQUEUE_FORMAT2");
        }
    }
    let listed = if steps { STEP_COLUMNS } else { COLUMNS };
    let kind = if steps { "job step" } else { "job" };
    let bad = |what: &str| format!("squeue: error: Invalid {kind} format specification: {what}\n");
    let layout = if let Some(list) = &long_format {
        let (layout, unknown) = Layout::named(list, |n| table::by_name(listed, n));
        warnings.extend(unknown.iter().map(|n| bad(n)));
        layout
    } else {
        let default = match () {
            () if args.has("only-job-state") => STATE_ONLY,
            () if steps => STEPS,
            () if start => START,
            () if long => LONG,
            () => PLAIN,
        };
        let format = format.as_deref().unwrap_or(default);
        let (layout, unknown) = Layout::percent(format, |c| table::by_letter(listed, c));
        warnings.extend(unknown.iter().map(|c| bad(&c.to_string())));
        layout
    };

    let mut jobs = Vec::new();
    if let Some(list) = args.get("jobs") {
        for name in grammar::job_items(list).map_err(fail)? {
            let sel =
                grammar::job_sel(name).map_err(|_| fail(format_args!("Invalid job id: {name}")))?;
            jobs.push(sel);
        }
    }
    let mut step_ids = Vec::new();
    if let Some(list) = args.get("steps") {
        let infer_jobs = jobs.is_empty();
        for item in grammar::job_items(list).map_err(fail)? {
            let bad = || fail(format_args!("Invalid step id: {item}"));
            let (id, step) = item.split_once('.').ok_or_else(bad)?;
            let id = grammar::job_sel(id).map_err(|_| bad())?;
            let step = if step == "batch" {
                StepId::Batch
            } else {
                StepId::Num(step.parse().map_err(|_| bad())?)
            };
            if infer_jobs {
                jobs.push(id.clone());
            }
            step_ids.push((id, step));
        }
    }
    if jobs.len() > 10_000 || step_ids.len() > 10_000 {
        return Err(fail("too many job or step selections"));
    }

    let users = opt("user").or_else(|| var("SQUEUE_USERS"));
    let mut user_masks = Vec::new();
    let uids = if args.has("me") {
        Some(vec![ME])
    } else if let Some(users) = users {
        let mut uids = Vec::new();
        for name in crate::glob::list(Some(&users)).map_err(fail)? {
            if crate::glob::magic(&name) {
                user_masks.push(name);
                continue;
            }
            match args::whose(&name) {
                Some(uid) => uids.push(uid),
                None => warnings.push(format!("squeue: error: Invalid user: {name}\n\n")),
            }
        }
        Some(uids)
    } else {
        None
    };

    let states = opt("states").or_else(|| var("SQUEUE_STATES"));
    let states = match states.as_deref() {
        Some(all) if items(Some(all)).any(|s| s.eq_ignore_ascii_case("all")) => Some(Vec::new()),
        Some(names) => {
            let mut wanted = Vec::new();
            for name in items(Some(names)) {
                let Some(state) = Wanted::parse(name) else {
                    return Err(Stop::Fail(format!(
                        "squeue: error: Invalid job state specified: {name}\n\
                         squeue: error: Valid job states include: {VALID_STATES}\n\n"
                    )));
                };
                wanted.push(state);
            }
            Some(wanted)
        }
        None if start => Some(vec![Wanted::Base(JobState::Pending)]),
        None => None,
    };

    let order = opt("sort").or_else(|| var("SQUEUE_SORT"));
    let order = order
        .as_deref()
        .unwrap_or(if start { "S,i" } else { "P,t,-p" });
    let sort = parse_sort(order, &mut warnings)?;

    let span = |name: &str| {
        let value = args.get(name);
        value
            .map(|v| grammar::duration(v).map_err(fail))
            .transpose()
    };
    let iterate = args.interval("squeue")?;

    let owned = |value: Option<String>| crate::glob::list(value.as_deref()).map_err(fail);
    let nodes = match args.get("nodelist") {
        Some(hosts) => purr_core::hostlist::patterns(hosts, 10_000, false)
            .ok_or_else(|| fail(format_args!("Invalid node name {hosts}")))?,
        None => Vec::new(),
    };
    let header = !args.has("noheader");
    let custom = format.is_some() || long_format.is_some();
    // Naming a format on the command line asks for Slurm's answer.
    let shaped = ["format", "Format", "json", "steps"];
    let agent =
        agent::formatted(env("PURR_AGENT")) && !shaped.iter().any(|option| args.has(option));
    Ok(Options {
        layout,
        jobs,
        uids,
        user_masks,
        not_me: args.has("notme"),
        states,
        partitions: owned(opt("partition").or_else(|| var("SQUEUE_PARTITION")))?,
        names: owned(opt("name").or_else(|| var("SQUEUE_NAMES")))?,
        accounts: owned(opt("account").or_else(|| var("SQUEUE_ACCOUNT")))?,
        qos: owned(opt("qos").or_else(|| var("SQUEUE_QOS")))?,
        reservations: owned(opt("reservation"))?,
        licenses: owned(opt("licenses").or_else(|| var("SQUEUE_LICENSES")))?,
        nodes,
        sort,
        over: span("running-over")?,
        under: span("running-under")?,
        custom,
        all: args.has("all") || args.has("jobs") || var("SQUEUE_ALL").is_some(),
        array: agent || args.has("array") || var("SQUEUE_ARRAY").is_some(),
        steps,
        step_ids,
        header,
        banner: header && (long || iterate.is_some()),
        json: args.has("json"),
        no_convert: args.has("noconvert"),
        expand: args.has("expand-patterns"),
        iterate,
        clusters: multi::list(opt("clusters"), env),
        scope: args.get("scope").map(agent::within),
        agent,
        warnings,
    })
}

pub(super) type SortBy = (char, &'static str, bool);

fn parse_sort(order: &str, warnings: &mut Vec<String>) -> Result<Vec<SortBy>, Stop> {
    let mut keys = Vec::new();
    for item in items(Some(order)) {
        if item == "cluster" {
            continue;
        }
        let descending = item.starts_with('-');
        let letter = item.trim_start_matches(['-', '+']);
        let mut chars = letter.chars();
        match (chars.next(), chars.next()) {
            (Some(c), None) if SORT_LETTERS.contains(c) => {
                let name = table::by_letter(COLUMNS, c).map_or("", |h| h.name);
                keys.push((c, name, descending));
            }
            (Some(c), None) if IGNORED_SORT.contains(c) => {
                if c == 'b' {
                    warnings.push("squeue: Invalid sort specification: b is ignored\n".to_owned());
                }
            }
            _ => return Err(fail(format_args!("Invalid sort specification: {letter}"))),
        }
    }
    Ok(keys)
}
