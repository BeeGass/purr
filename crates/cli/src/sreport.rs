//! sreport: reports over the records of jobs, added up by the controller when asked.

use std::fmt::Write;

use purr_conf::grammar;
use purr_core::time::{Span, Time};
use purr_core::view::accounting::{ReportFilter, ReportView};
use purr_core::view::{Answer, Query};

use crate::args::items;
use crate::ctl::{Controller, CtlError};
use crate::{multi, text};

mod reports;
pub mod wckey;

const HELP: &str = "\
Usage: sreport [OPTIONS] REPORT_TYPE REPORT [CONDITIONS]
  -n, --noheader       no header
  -p, --parsable       output delimited by '|', with one at the end
  -P, --parsable2      the same without the one at the end
  -t, --time=format    Seconds, Minutes, Hours, Percent, SecPer, MinPer or HourPer
  -T, --tres=list      the resources, cpu by default, or ALL
  -M, --cluster=name   the cluster to ask
  -h, --help           this text
  -V, --version        the version
Reports:
  cluster utilization | AccountUtilizationByUser | UserUtilizationByAccount
  job     SizesByAccount
  user    TopUsage
  reservation utilization
Conditions:
  start=TIME end=TIME (yesterday by default), accounts=list, users=list, format=list,
  tree, FlatView, PrintJobCount, grouping=list, TopCount=n
";

/// How amounts of time are written.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Unit {
    /// Raw seconds.
    Seconds,
    /// Rounded minutes (default).
    #[default]
    Minutes,
    /// Rounded hours.
    Hours,
    /// Percentage of total reported window.
    Percent,
    /// Seconds with percentage in parentheses.
    SecPer,
    /// Minutes with percentage in parentheses.
    MinPer,
    /// Hours with percentage in parentheses.
    HourPer,
}

impl Unit {
    fn named(word: &str) -> Option<Self> {
        let word = word.to_ascii_lowercase();
        let all = [
            ("seconds", Self::Seconds),
            ("minutes", Self::Minutes),
            ("hours", Self::Hours),
            ("percent", Self::Percent),
            ("secper", Self::SecPer),
            ("minper", Self::MinPer),
            ("hourper", Self::HourPer),
        ];
        all.iter()
            .find(|(n, _)| n.starts_with(&word) && !word.is_empty())
            .map(|(_, u)| *u)
    }

    /// An amount of seconds, with `whole` what percentages are of.
    pub(crate) fn show(self, seconds: u64, whole: u64) -> String {
        let rounded = |per: u64| (seconds + per / 2) / per;
        let percent = || {
            let part = if whole == 0 {
                0.0
            } else {
                seconds as f64 * 100.0 / whole as f64
            };
            format!("{part:.2}%")
        };
        match self {
            Self::Seconds => seconds.to_string(),
            Self::Minutes => rounded(60).to_string(),
            Self::Hours => rounded(3600).to_string(),
            Self::Percent => percent(),
            Self::SecPer => format!("{seconds}({})", percent()),
            Self::MinPer => format!("{}({})", rounded(60), percent()),
            Self::HourPer => format!("{}({})", rounded(3600), percent()),
        }
    }

    const fn words(self) -> &'static str {
        match self {
            Self::Seconds => "Seconds",
            Self::Minutes => "Minutes",
            Self::Hours => "Hours",
            Self::Percent => "Percentage of Total",
            Self::SecPer => "Seconds/Percentage of Total",
            Self::MinPer => "Minutes/Percentage of Total",
            Self::HourPer => "Hours/Percentage of Total",
        }
    }
}

/// What the command line asks for.
// GUARDRAIL-ALLOW(DESIGN-BOOL-STATE-MATRIX): owner=API-DESIGN reason=orthogonal CLI flags (header, tree, flat, job_counts, group)
#[derive(Debug, Default)]
pub(crate) struct Asked {
    pub(crate) report: Report,
    pub(crate) unit: Unit,
    pub(crate) tres: Vec<String>,
    pub(crate) header: bool,
    pub(crate) parsable: Option<bool>,
    pub(crate) accounts: Vec<String>,
    pub(crate) users: Vec<String>,
    pub(crate) format: Option<String>,
    pub(crate) tree: bool,
    pub(crate) flat: bool,
    pub(crate) job_counts: bool,
    pub(crate) group: bool,
    pub(crate) sizes: Vec<u32>,
    pub(crate) top: usize,
    start: Option<Time>,
    end: Option<Time>,
    cluster: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Report {
    #[default]
    Utilization,
    AccountByUser,
    UserByAccount,
    JobSizes,
    TopUsage,
    Reservations,
    Wckey(wckey::WckeyReportKind),
}

const REPORTS: &[(&str, &str, Report)] = &[
    ("cluster", "utilization", Report::Utilization),
    ("cluster", "accountutilizationbyuser", Report::AccountByUser),
    ("cluster", "userutilizationbyaccount", Report::UserByAccount),
    ("job", "sizesbyaccount", Report::JobSizes),
    ("user", "topusage", Report::TopUsage),
    ("reservation", "utilization", Report::Reservations),
];

fn fits(full: &str, word: &str) -> bool {
    !word.is_empty() && full.starts_with(word)
}

/// The report two words name, each of which may be cut short.
fn report(kind: &str, name: &str) -> Option<Report> {
    let kind = kind.to_ascii_lowercase();
    let name = name.to_ascii_lowercase();
    let mut found = REPORTS
        .iter()
        .filter(|(k, n, _)| fits(k, &kind) && fits(n, &name));
    let first = found.next()?.2;
    found.next().is_none().then_some(first)
}

fn parse(args: Vec<String>, now: Time) -> Result<Asked, String> {
    let mut asked = Asked {
        header: true,
        top: 10,
        sizes: vec![50, 250, 500, 1000],
        ..Asked::default()
    };
    let mut words = Vec::new();
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        let Some(option) = arg.strip_prefix('-').filter(|o| !o.is_empty()) else {
            words.push(arg);
            continue;
        };
        let (name, attached) = if let Some(long) = option.strip_prefix('-') {
            long.split_once('=')
                .map_or((long.to_owned(), None), |(n, v)| {
                    (n.to_owned(), Some(v.to_owned()))
                })
        } else {
            let mut chars = option.chars();
            let letter = chars.next().map(String::from).unwrap_or_default();
            let rest = chars.as_str();
            (letter, (!rest.is_empty()).then(|| rest.to_owned()))
        };
        let mut value = || {
            attached
                .clone()
                .or_else(|| args.next())
                .ok_or(format!("option '-{name}' requires an argument"))
        };
        match name.as_str() {
            "n" | "noheader" => asked.header = false,
            "p" | "parsable" => asked.parsable = Some(true),
            "P" | "parsable2" => asked.parsable = Some(false),
            "t" | "time" => {
                let word = value()?;
                asked.unit = Unit::named(&word).ok_or(format!("Invalid time format: {word}"))?;
            }
            "T" | "tres" => {
                asked.tres = crate::glob::list(Some(&value()?.to_ascii_lowercase()))?;
            }
            "M" | "cluster" | "clusters" => asked.cluster = Some(value()?),
            "Q" | "quiet" | "v" | "verbose" | "a" | "all_clusters" => {}
            "h" | "help" => return Err(String::new()),
            _ => return Err(format!("unrecognized option '{arg}'")),
        }
    }
    let mut words = words.into_iter();
    let (Some(kind), Some(name)) = (words.next(), words.next()) else {
        return Err("Need a report type and a report".to_owned());
    };
    asked.report = match report(&kind, &name) {
        Some(report) => report,
        None => match (!REPORTS.iter().any(|(k, n, _)| {
            fits(k, &kind.to_ascii_lowercase()) && fits(n, &name.to_ascii_lowercase())
        }))
        .then(|| wckey::WckeyReportKind::parse(&kind, &name))
        .flatten()
        {
            Some(wk) => Report::Wckey(wk),
            None => return Err(format!("Unknown report: {kind} {name}")),
        },
    };
    for word in words {
        condition(&mut asked, &word, now)?;
    }
    Ok(asked)
}

fn condition(asked: &mut Asked, word: &str, now: Time) -> Result<(), String> {
    let (key, value) = word.split_once('=').unwrap_or((word, ""));
    let key = key.to_ascii_lowercase();
    let is = |full: &str| !key.is_empty() && full.starts_with(&key);
    let names = || crate::glob::list(Some(&value.to_ascii_lowercase()));
    let instant = || grammar::instant(value, now, true).map_err(|e| e.to_string());
    let number = || value.parse().map_err(|_| format!("Bad number: {word}"));
    match () {
        () if is("start") => asked.start = Some(instant()?),
        () if is("end") => asked.end = Some(instant()?),
        () if is("accounts") => asked.accounts = names()?,
        () if is("users") => asked.users = names()?,
        () if is("clusters") => asked.cluster = Some(value.to_owned()),
        () if is("format") => asked.format = Some(value.to_owned()),
        () if is("tree") => asked.tree = true,
        () if is("flatview") => asked.flat = true,
        () if is("printjobcount") => asked.job_counts = true,
        () if key == "group" => asked.group = true,
        () if is("grouping") => {
            asked.sizes = items(Some(value))
                .map(|v| v.parse().map_err(|_| format!("Bad grouping: {value}")))
                .collect::<Result<_, _>>()?;
            asked.sizes.sort_unstable();
        }
        () if is("topcount") => asked.top = number()?,
        () if is("all_clusters") => {}
        () => return Err(format!("Unknown condition: {word}")),
    }
    Ok(())
}

/// Midnight at the start of the day of a time, in local time.
fn midnight(at: Time) -> Time {
    let local = purr_sys::localtime::local(at.secs());
    let day = purr_sys::localtime::Local {
        hour: 0,
        minute: 0,
        second: 0,
        ..local
    };
    purr_sys::localtime::unix(&day).map_or(at, Time::from_secs)
}

impl Asked {
    /// The period: what was given, else yesterday.
    fn period(&self, now: Time) -> (Time, Time) {
        let today = midnight(now);
        let end = self
            .end
            .unwrap_or(if self.start.is_some() { now } else { today });
        let start = self.start;
        let start = start.unwrap_or_else(|| midnight(end - Span::from_secs(1)));
        (start, end)
    }
}

/// The header lines over a report.
pub(crate) fn banner(title: &str, view: &ReportView, seconds: bool, unit_line: &str) -> String {
    let rule = "-".repeat(80);
    let start = text::timestamp(view.start);
    let end = text::timestamp(view.end - Span::from_secs(1));
    let mut out = format!("{rule}\n{title} {start} - {end}");
    if seconds {
        let _ = write!(out, " ({} secs)", (view.end - view.start).secs().max(0));
    }
    let _ = write!(out, "\n{unit_line}\n{rule}\n");
    out
}

/// The line that says in what the numbers are.
pub(crate) fn unit_line(asked: &Asked) -> String {
    let what = if asked.tres.len() == 1 && asked.tres[0] == "cpu" {
        "CPU"
    } else {
        "TRES"
    };
    match asked.unit {
        Unit::Percent => format!("Usage reported in {}", asked.unit.words()),
        Unit::Seconds
        | Unit::Minutes
        | Unit::Hours
        | Unit::SecPer
        | Unit::MinPer
        | Unit::HourPer => format!("Usage reported in {what} {}", asked.unit.words()),
    }
}

fn answer(asked: &Asked, now: Time) -> Result<String, i32> {
    let (start, end) = asked.period(now);
    let filter = ReportFilter {
        start,
        end,
        sizes: asked.sizes.clone(),
    };
    let target = multi::single("sreport", asked.cluster.as_deref())?;
    let fail = |why: CtlError| {
        eprintln!("sreport: error: {why}");
        1
    };
    let mut controller: Controller = target.connect().map_err(fail)?;
    if let Report::Wckey(wckey_kind) = asked.report {
        let Answer::Ecosystem(eco) = controller.ask(Query::Ecosystem).map_err(fail)? else {
            return Err(fail(CtlError::Unexpected));
        };
        let history_filter = purr_core::view::HistoryFilter {
            since: (start.0 > 0).then_some(start),
            until: Some(end),
            ..purr_core::view::HistoryFilter::default()
        };
        let history = controller.history(history_filter).map_err(fail)?;
        let cluster_name = asked
            .cluster
            .as_deref()
            .filter(|c| !c.is_empty())
            .unwrap_or(&history.names.cluster);
        return Ok(wckey::render_live_wckey_report(
            &eco,
            &history.jobs,
            cluster_name,
            wckey_kind,
            asked.unit,
            asked.header,
            asked.parsable,
        ));
    }
    let Answer::Report(view) = controller.ask(Query::Report(filter)).map_err(fail)? else {
        return Err(fail(CtlError::Unexpected));
    };
    let Answer::Accounts(accounts) = controller.ask(Query::Accounts).map_err(fail)? else {
        return Err(fail(CtlError::Unexpected));
    };
    let mut tres = asked.tres.clone();
    if tres.iter().any(|t| t == "all") {
        tres.clone_from(&view.tres);
    } else if tres.iter().any(|n| crate::glob::magic(n)) {
        let names: Vec<_> = view.tres.iter().map(String::as_str).collect();
        tres = purr_core::hostlist::resolve("TRES", &tres, &names).map_err(|why| {
            eprintln!("sreport: error: {why}");
            1
        })?;
    }
    if let Some(unknown) = tres.iter().find(|t| !view.tres.contains(t)) {
        eprintln!("sreport: fatal: No valid TRES given: {unknown}");
        return Err(1);
    }
    reports::render(asked, &view, &accounts, &tres).map_err(|why| {
        eprintln!("sreport: error: {why}");
        1
    })
}

/// Runs `sreport` and returns the exit status.
#[must_use]
pub fn run(args: Vec<String>) -> i32 {
    if args.iter().any(|a| a == "-V" || a == "--version") {
        crate::emit(&format!("{}\n", text::VERSION));
        return 0;
    }
    let now = text::now();
    let mut asked = match parse(args, now) {
        Ok(asked) => asked,
        Err(why) if why.is_empty() => {
            crate::emit(HELP);
            return 0;
        }
        Err(why) => {
            eprintln!("sreport: error: {why}");
            return 1;
        }
    };
    if asked.tres.is_empty() {
        asked.tres = vec!["cpu".to_owned()];
    }
    match answer(&asked, now) {
        Ok(out) => {
            crate::emit(&out);
            0
        }
        Err(status) => status,
    }
}

#[cfg(test)]
mod tests;
