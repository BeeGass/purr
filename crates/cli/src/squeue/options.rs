//! The options of `squeue`: which jobs are listed, in which columns and in what order.

use std::time::Duration;

use purr_conf::grammar;
use purr_core::job::{Job, JobState};
use purr_core::msg::JobSel;
use purr_core::time::Span;

use super::OPTIONS;
use super::columns::{COLUMNS, STEP_COLUMNS};
use crate::args::{self, Args, items};
use crate::facts::{self, QOS};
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
REQUEUE_FED RF REVOKED RV SIGNALING SI SPECIAL_EXIT SE STAGE_OUT SO STOPPED ST";

/// A state `--states` can ask for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Wanted {
    Base(JobState),
    Completing,
    RequeueHold,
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
            other => table::among(NEVER_SET, other).then_some(Self::Never),
        }
    }

    pub(super) fn matches(self, job: &Job) -> bool {
        match self {
            Self::Base(state) => {
                job.state == state && job.ending.is_none() && !facts::requeue_held(job)
            }
            Self::Completing => job.ending.is_some(),
            Self::RequeueHold => facts::requeue_held(job),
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

#[derive(Debug)]
pub(super) struct Options {
    pub(super) layout: Layout<Heading>,
    pub(super) jobs: Vec<JobSel>,
    pub(super) uids: Option<Vec<u32>>,
    pub(super) not_uid: Option<u32>,
    pub(super) states: Option<Vec<Wanted>>,
    pub(super) partitions: Vec<String>,
    pub(super) names: Vec<String>,
    pub(super) accounts: Vec<String>,
    pub(super) reservations: Vec<String>,
    pub(super) nodes: Vec<String>,
    /// Letter, column name and whether it sorts downwards.
    pub(super) sort: Vec<(char, &'static str, bool)>,
    pub(super) over: Option<Span>,
    pub(super) under: Option<Span>,
    /// The format is the user's own, so clusters are not named in front of its rows.
    pub(super) custom: bool,
    /// A filter on something that does not exist here, which matches nothing.
    pub(super) nothing: bool,
    pub(super) all: bool,
    pub(super) array: bool,
    pub(super) steps: bool,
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
    for name in items(args.get("jobs")) {
        let id = name.split_once('.').map_or(name, |(job, _step)| job);
        let sel = grammar::job_sel(id).map_err(|_| fail(format_args!("Invalid job id: {name}")));
        jobs.push(sel?);
    }

    let me = rustix::process::getuid().as_raw();
    let users = opt("user").or_else(|| var("SQUEUE_USERS"));
    let mut uids = users.map(|users| {
        let mut uids = Vec::new();
        for name in items(Some(&users)) {
            match args::uid(name) {
                Some(uid) => uids.push(uid),
                None => warnings.push(format!("squeue: error: Invalid user: {name}\n\n")),
            }
        }
        uids
    });
    if args.has("me") {
        uids = Some(vec![me]);
    }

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

    // Filters on things purr does not have are answered, and match nothing.
    let mut nothing = false;
    let other_qos = |q: &String| !items(Some(q)).any(|q| q.eq_ignore_ascii_case(QOS));
    let absent = [
        (
            opt("licenses").or_else(|| var("SQUEUE_LICENSES")),
            "licenses: there are no licenses",
        ),
        (
            opt("qos").or_else(|| var("SQUEUE_QOS")).filter(other_qos),
            "qos: the only QOS is normal",
        ),
    ];
    for (given, what) in absent {
        if given.is_some() {
            nothing = true;
            warnings.push(format!("squeue: error: --{what}\n"));
        }
    }

    let owned = |value: Option<String>| items(value.as_deref()).map(str::to_owned).collect();
    let nodes = match args.get("nodelist") {
        Some(hosts) => purr_core::hostlist::expand(hosts)
            .ok_or_else(|| fail(format_args!("Invalid node name {hosts}")))?,
        None => Vec::new(),
    };
    let header = !args.has("noheader");
    let custom = format.is_some() || long_format.is_some();
    // Naming a format on the command line asks for Slurm's answer.
    let shaped = ["format", "Format", "json", "steps"];
    let agent = env("PURR_AGENT").is_some_and(|v| agent::asks(&v))
        && !shaped.iter().any(|option| args.has(option));
    Ok(Options {
        layout,
        jobs,
        uids,
        not_uid: args.has("notme").then_some(me),
        states,
        partitions: owned(opt("partition").or_else(|| var("SQUEUE_PARTITION"))),
        names: owned(opt("name").or_else(|| var("SQUEUE_NAMES"))),
        accounts: owned(opt("account").or_else(|| var("SQUEUE_ACCOUNT"))),
        reservations: owned(opt("reservation")),
        nodes,
        sort,
        over: span("running-over")?,
        under: span("running-under")?,
        custom,
        nothing,
        all: args.has("all") || args.has("jobs") || var("SQUEUE_ALL").is_some(),
        array: agent || args.has("array") || var("SQUEUE_ARRAY").is_some(),
        steps,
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
