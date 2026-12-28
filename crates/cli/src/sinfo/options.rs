//! The options of `sinfo` and the states that `--states` asks for.

use std::time::Duration;

use purr_core::view::{ClusterView, NodeView};

use super::OPTIONS;
use super::columns::COLUMNS;
use crate::args::{Args, items};
use crate::table::{self, Heading, Layout};
use crate::{Stop, agent, help, multi, nodes};

const PLAIN: &str = "partition:9 ,available:.5 ,time:.10 ,nodes:.6 ,statecompact:.6 ,nodelist:0";
const LONG: &str = "partition:9 ,available:.5 ,time:.10 ,size:.10 ,root:.4 ,oversubscribe:.8 ,\
groups:.10 ,nodes:.6 ,statelong:.11 ,reservation:.11 ,nodelist:0";
const BY_NODE: &str = "nodelist:0 ,nodes:.6 ,partition:.9 ,statecompact:6";
const BY_NODE_LONG: &str = "nodelist:0 ,nodes:.6 ,partition:.9 ,statelong:.11 ,cpus:4 ,\
socketcorethread:.8 ,memory:.6 ,disk:.8 ,weight:.6 ,features:.8 ,reason:20";
const SUMMARY: &str = "partition:9 ,available:.5 ,time:.10 ,nodeaiot:.16 ,nodelist:0";
const REASONS: &str = "reason:20 ,user:9 ,timestamp:19 ,nodelist:0";
const REASONS_LONG: &str = "reason:20 ,userlong:12 ,timestamp:19 ,statecompact:6 ,nodelist:0";

/// Every state `--states` knows, and its test; `None` for those no node here is ever in.
const STATES: &[(&str, Option<Test>)] = &[
    ("unknown", Some(Test::Unknown)),
    ("down", Some(Test::Down)),
    ("idle", Some(Test::Idle)),
    ("allocated", Some(Test::Allocated)),
    ("mixed", Some(Test::Mixed)),
    ("future", None),
    ("drain", Some(Test::Drain)),
    ("drained", Some(Test::Drained)),
    ("draining", Some(Test::Draining)),
    ("no_respond", Some(Test::Silent)),
    ("reserved", Some(Test::Reserved)),
    ("planned", Some(Test::Planned)),
    ("blocked", None),
    ("cloud", None),
    ("completing", Some(Test::Completing)),
    ("powering_down", None),
    ("powered_down", None),
    ("power_down", None),
    ("powering_up", None),
    ("power_up", None),
    ("inval", None),
    ("fail", None),
    ("maint", Some(Test::Maintenance)),
    ("reboot", None),
    ("reboot^", None),
    ("external", None),
    ("dynamic_future", None),
    ("dynamic_norm", None),
    ("soak", Some(Test::Soak)),
    ("quarantine", Some(Test::Quarantine)),
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Test {
    Unknown,
    Down,
    Idle,
    Allocated,
    Mixed,
    Drain,
    Drained,
    Draining,
    Silent,
    Planned,
    Completing,
    Reserved,
    Maintenance,
    Soak,
    Quarantine,
}

impl Test {
    fn passes(self, node: &NodeView, view: &ClusterView) -> bool {
        let state = nodes::State::in_view(node, view);
        let busy = state.busy || state.completing;
        match self {
            Self::Unknown => state.base == nodes::Base::Unknown,
            Self::Down => state.base == nodes::Base::Down,
            Self::Idle => state.base == nodes::Base::Idle,
            Self::Allocated => node.alloc_cpus > 0,
            Self::Mixed => state.base == nodes::Base::Mixed,
            Self::Drain => state.drain,
            Self::Drained => state.drain && !busy,
            Self::Draining => state.drain && busy,
            Self::Silent => state.silent,
            Self::Planned => state.planned,
            Self::Completing => state.completing,
            Self::Reserved => state.reserved,
            Self::Maintenance => state.maintenance,
            Self::Soak => state.base == nodes::Base::Soak,
            Self::Quarantine => state.base == nodes::Base::Quarantine,
        }
    }
}

/// One `--states` expression: any group matches when all of its terms (test, negated) do.
pub(super) type StateFilter = Vec<Vec<(Option<Test>, bool)>>;

fn state_filter(list: &str) -> Result<StateFilter, Stop> {
    let short = [
        ("alloc", "allocated"),
        ("mix", "mixed"),
        ("drng", "draining"),
    ];
    let short = short
        .into_iter()
        .chain([("plnd", "planned"), ("resv", "reserved")]);
    let short: Vec<_> = short.chain([("boot", "reboot")]).collect();
    let term = |word: &str| {
        let name = word.trim_start_matches(['!', '~']);
        let lower = name.to_ascii_lowercase();
        let full = short
            .iter()
            .find(|s| s.0 == lower)
            .map_or(lower.as_str(), |s| s.1);
        let exact = STATES.iter().find(|s| s.0 == full);
        let found = exact.or_else(|| {
            let mut all = STATES.iter();
            all.find(|s| !full.is_empty() && s.0.starts_with(full))
        });
        let (_, test) = found.ok_or_else(|| {
            let all: Vec<&str> = STATES.iter().map(|s| s.0).collect();
            Stop::Fail(format!(
                "sinfo: error: Bad state string: \"{name}\"\n\
                 sinfo: error: valid states: {}\n",
                all.join(",")
            ))
        })?;
        Ok((*test, name.len() != word.len()))
    };
    let group = |g: &str| {
        g.split(['&', '+'])
            .filter(|w| !w.is_empty())
            .map(term)
            .collect()
    };
    list.split(',')
        .filter(|g| !g.is_empty())
        .map(group)
        .collect()
}

pub(super) fn matches(filter: &StateFilter, node: &NodeView, view: &ClusterView) -> bool {
    let passes = |t: Test| t.passes(node, view);
    let term = |(test, not): &(Option<Test>, bool)| test.is_some_and(passes) != *not;
    filter.is_empty() || filter.iter().any(|group| group.iter().all(term))
}

// GUARDRAIL-ALLOW(DESIGN-BOOL-STATE-MATRIX): owner=API-DESIGN reason=orthogonal CLI flags (fitted, all, per_node, exact, reservations, header, banner, json, agent)
#[derive(Debug)]
pub(super) struct Options {
    pub(super) layout: Layout<Heading>,
    /// The layout is one of the built-in ones, whose name columns fit their contents.
    pub(super) fitted: bool,
    pub(super) partitions: Vec<String>,
    pub(super) nodes: Vec<String>,
    pub(super) states: StateFilter,
    /// Column name, or `None` for the order of the partitions, and whether downwards.
    pub(super) sort: Vec<(Option<&'static str>, bool)>,
    pub(super) all: bool,
    pub(super) per_node: bool,
    pub(super) exact: bool,
    pub(super) responding: Option<bool>,
    pub(super) reservations: bool,
    pub(super) header: bool,
    pub(super) banner: bool,
    pub(super) json: bool,
    pub(super) iterate: Option<Duration>,
    pub(super) clusters: Option<String>,
    /// Agent mode, and no format was asked for.
    pub(super) agent: bool,
    pub(super) warnings: Vec<String>,
}

fn fail(what: impl std::fmt::Display) -> Stop {
    Stop::error("sinfo", what)
}

pub(super) fn parse(
    args: Vec<String>,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<Options, Stop> {
    let var = |name: &str| env(name).filter(|v| !v.is_empty());
    let args = Args::command("sinfo", OPTIONS, help::SINFO, args, &[])?;
    let opt = |name: &str| args.get(name).map(str::to_owned);
    if args.has("helpformat") || args.has("helpFormat") {
        return Err(Stop::Print(table::help(COLUMNS)));
    }
    if args.has("yaml") {
        return Err(fail("--yaml: YAML output is not supported, use --json"));
    }
    let mut warnings = Vec::new();
    if args.has("federation") {
        warnings.push("sinfo: error: --federation: there are no federations\n".to_owned());
    }

    let (format, long_format) = (opt("format"), opt("Format"));
    let (long, per_node) = (args.has("long"), args.has("Node"));
    let reasons = args.has("list-reasons");
    table::long_alone("sinfo", long, format.is_some(), long_format.is_some())?;
    let named = match () {
        () if reasons && long => REASONS_LONG,
        () if reasons => REASONS,
        () if per_node && long => BY_NODE_LONG,
        () if per_node => BY_NODE,
        () if args.has("summarize") => SUMMARY,
        () if long => LONG,
        () => PLAIN,
    };
    let env_format = (named == PLAIN).then(|| var("SINFO_FORMAT")).flatten();
    let format = format.or_else(|| long_format.is_none().then_some(env_format).flatten());
    let fitted = format.is_none() && long_format.is_none();
    let layout = if let Some(format) = &format {
        let (layout, unknown) = Layout::percent(format, |c| table::by_letter(COLUMNS, c));
        let bad = |c: &char| format!("Invalid node format specification: {c}\n");
        warnings.extend(unknown.iter().map(bad));
        layout
    } else {
        let list = long_format.as_deref().unwrap_or(named);
        let (layout, unknown) = Layout::named(list, |n| table::by_name(COLUMNS, n));
        let bad = |n: &String| format!("sinfo: error: Invalid job format specification: {n}\n");
        warnings.extend(unknown.iter().map(bad));
        layout
    };

    let states = opt("states").or_else(|| reasons.then(|| "down,fail,drain".to_owned()));
    let states = states
        .map(|s| state_filter(&s))
        .transpose()?
        .unwrap_or_default();
    let mut all = args.has("all");
    let partitions = opt("partition");
    let env_partitions = var("SINFO_PARTITION");
    if env_partitions.is_some() && var("SINFO_ALL").is_some() {
        return Err(fail(
            "Conflicting options, please specify only one of SINFO_PARTITION and SINFO_ALL",
        ));
    }
    all |= var("SINFO_ALL").is_some();
    let partitions = partitions.or(env_partitions.filter(|_| !all));
    let partitions = crate::glob::list(partitions.as_deref()).map_err(fail)?;
    let nodes = match args.get("nodes") {
        Some(hosts) => purr_core::hostlist::patterns(hosts, 10_000, false)
            .ok_or_else(|| fail(format_args!("Invalid node name {hosts}")))?,
        None => Vec::new(),
    };
    let sort = opt("sort").or_else(|| var("SINFO_SORT"));
    let mut keys = Vec::new();
    for item in items(sort.as_deref()) {
        let descending = item.starts_with('-');
        let item = item.trim_start_matches(['-', '+']);
        // `#P` is the configuration order of partitions; a `#` stands for it below.
        let letter = if item == "#P" {
            Some('#')
        } else {
            item.chars().next()
        };
        let name = |c| table::by_letter(COLUMNS, c).map(|h| h.name);
        keys.extend(letter.map(|c| (name(c), descending)));
    }
    let iterate = args.interval("sinfo")?;
    let header = !args.has("noheader");
    let responding = if args.has("dead") {
        Some(false)
    } else {
        args.has("responding").then_some(true)
    };
    // Naming a format on the command line asks for Slurm's answer.
    let shaped = ["format", "Format", "json"];
    let agent =
        agent::formatted(env("PURR_AGENT")) && !shaped.iter().any(|option| args.has(option));
    Ok(Options {
        agent,
        layout,
        fitted,
        partitions,
        nodes,
        states,
        sort: keys,
        all,
        per_node,
        exact: args.has("exact"),
        responding,
        reservations: args.has("reservation"),
        header,
        banner: header && (long || iterate.is_some()),
        json: args.has("json"),
        iterate,
        clusters: multi::list(opt("clusters"), env),
        warnings,
    })
}
