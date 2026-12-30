//! Durations, instants, sizes, node lists and the other small things, written the way Slurm
//! writes them. Scripts compare this output, so the odd cases are deliberate.

// GUARDRAIL-ALLOW(DESIGN-PARSE-DONT-VALIDATE): owner=API-DESIGN reason=unrelated formatting helpers check .is_empty() on distinct output buffers and inputs
use std::borrow::Cow;
use std::fmt::Write;
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

use purr_core::job::{Exit, Job};
use purr_core::time::{Span, Time};
use purr_sys::localtime::{self, Local};

/// What `--version` prints after the command name.
pub const VERSION: &str = concat!("purr ", env!("CARGO_PKG_VERSION"));

/// The current instant.
#[must_use]
pub fn now() -> Time {
    let since = SystemTime::now().duration_since(UNIX_EPOCH);
    Time(since.map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX / 4)))
}

/// A string as it is, unless it holds a control character: a job name, comment or other free
/// text a user chose is shown to every other user and to an administrator, and none of it is
/// a place to move a cursor, rewrite a title bar or write to a terminal's clipboard. Replaced
/// one character for one, so a column that counts characters for width still lines up.
#[must_use]
pub fn safe(text: &str) -> Cow<'_, str> {
    if text.bytes().all(|b| (0x20..0x7f).contains(&b)) {
        return Cow::Borrowed(text);
    }
    replaced(text, char::is_control)
}

/// [`safe`] for what people copy to submit a job again, a script or the line that was typed:
/// line breaks and tabs stay, as Slurm shows them.
#[must_use]
pub fn safe_lines(text: &str) -> Cow<'_, str> {
    replaced(text, |c| c.is_control() && c != '\n' && c != '\t')
}

fn replaced(text: &str, unfit: fn(char) -> bool) -> Cow<'_, str> {
    if text.chars().any(unfit) {
        Cow::Owned(
            text.chars()
                .map(|c| if unfit(c) { '?' } else { c })
                .collect(),
        )
    } else {
        Cow::Borrowed(text)
    }
}

// --- durations --------------------------------------------------------------------------

/// Writes `short_duration(secs)` directly into `out` without allocating a `String`.
pub fn write_short_duration(out: &mut String, secs: i64) {
    let s = secs.max(0);
    if s == 0 {
        out.push_str("0:00");
        return;
    }
    let (d, h, m, s) = (s / 86_400, s / 3600 % 24, s / 60 % 60, s % 60);
    let ok = if d > 0 {
        write!(out, "{d}-{h:02}:{m:02}:{s:02}")
    } else if h > 0 {
        write!(out, "{h}:{m:02}:{s:02}")
    } else {
        write!(out, "{m}:{s:02}")
    };
    debug_assert!(ok.is_ok());
}

/// `M:SS`, `H:MM:SS` or `D-HH:MM:SS`, as the columns of squeue and sinfo show time.
#[must_use]
pub fn short_duration(secs: i64) -> String {
    let mut out = String::with_capacity(12);
    write_short_duration(&mut out, secs);
    out
}

/// `HH:MM:SS` or `D-HH:MM:SS`, as scontrol and sacct show time.
#[must_use]
pub fn long_duration(secs: i64) -> String {
    let s = secs.max(0);
    let d = s / 86_400;
    let (h, m, s) = (s / 3600 % 24, s / 60 % 60, s % 60);
    if d > 0 {
        format!("{d}-{h:02}:{m:02}:{s:02}")
    } else {
        format!("{h:02}:{m:02}:{s:02}")
    }
}

/// CPU time in microseconds as sacct shows it: below an hour with milliseconds, if there
/// are any.
#[must_use]
pub fn cpu_time(us: u64) -> String {
    let (secs, ms) = (us / 1_000_000, us / 1000 % 1000);
    if secs >= 3600 {
        long_duration(i64::try_from(secs).unwrap_or(i64::MAX))
    } else if ms > 0 {
        format!("{:02}:{:02}.{ms:03}", secs / 60, secs % 60)
    } else {
        format!("00:{:02}:{:02}", secs / 60, secs % 60)
    }
}

/// A duration as people type it, in whole minutes: `30m`, `1h30m`, `2d`.
#[must_use]
pub fn typed_duration(span: Span) -> String {
    let minutes = span.secs().max(0) / 60;
    let mut text = String::new();
    for (n, unit) in [
        (minutes / 1440, 'd'),
        (minutes / 60 % 24, 'h'),
        (minutes % 60, 'm'),
    ] {
        if n > 0 || (unit == 'm' && text.is_empty()) {
            let _ = write!(text, "{n}{unit}");
        }
    }
    text
}

/// A time limit in the form of squeue and sinfo, or `UNLIMITED`.
#[must_use]
pub fn short_limit(limit: Span) -> String {
    if limit.is_unlimited() {
        "UNLIMITED".to_owned()
    } else {
        short_duration(limit.secs())
    }
}

/// A time limit in the form of scontrol and sacct, or `UNLIMITED`.
#[must_use]
pub fn long_limit(limit: Span) -> String {
    if limit.is_unlimited() {
        "UNLIMITED".to_owned()
    } else {
        long_duration(limit.secs())
    }
}

// --- instants ---------------------------------------------------------------------------

const DAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

fn day_name(t: &Local) -> &'static str {
    DAYS[usize::try_from(t.weekday).unwrap_or(0) % 7]
}

fn month_name(t: &Local) -> &'static str {
    MONTHS[usize::try_from(t.month - 1).unwrap_or(0) % 12]
}

/// Days since 1970-01-01 of a calendar date.
fn civil_day(year: i32, month: i32, day: i32) -> i64 {
    let y = i64::from(year) - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = i64::from((month + 9) % 12);
    let doy = (153 * mp + 2) / 5 + i64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// How `SLURM_TIME_FORMAT` wants instants written.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum TimeStyle {
    /// `2026-12-25T22:25:57`.
    #[default]
    Standard,
    /// Close to now by the clock or the weekday, further away by the date.
    Relative,
    /// A `strftime` format.
    Format(String),
}

impl TimeStyle {
    /// Reads the value of `SLURM_TIME_FORMAT`; `None` if it is not a valid one.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "" | "standard" => Some(Self::Standard),
            "relative" => Some(Self::Relative),
            f if f.contains('%') && f.len() < 32 => Some(Self::Format(f.to_owned())),
            _ => None, // exhaustive-ok: matching &str input for SLURM_TIME_FORMAT
        }
    }

    /// The style the environment asks for; an invalid one is reported and ignored.
    #[must_use]
    pub fn from_env() -> Self {
        let value = std::env::var("SLURM_TIME_FORMAT").unwrap_or_default();
        Self::parse(&value).unwrap_or_else(|| {
            eprintln!("error: invalid SLURM_TIME_FORMAT = '{value}'");
            Self::Standard
        })
    }

    /// Appends an instant. `now` only matters to the relative style.
    pub fn write(&self, out: &mut String, t: Time, now: Time) {
        let local = localtime::local(t.secs());
        let (year, month, day) = (local.year, local.month, local.day);
        let (hour, minute, second) = (local.hour, local.minute, local.second);
        match self {
            Self::Standard => {
                let date = format_args!("{year}-{month:02}-{day:02}");
                let _ = write!(out, "{date}T{hour:02}:{minute:02}:{second:02}");
            }
            Self::Relative => {
                let today = localtime::local(now.secs());
                let ahead =
                    civil_day(year, month, day) - civil_day(today.year, today.month, today.day);
                let time = format_args!("{hour:02}:{minute:02}");
                let month = month_name(&local);
                let _ = match ahead {
                    0 => write!(out, "{time}:{second:02}"),
                    -1 => write!(out, "Ystday {time}"),
                    1 => write!(out, "Tomorr {time}"),
                    2..=6 => write!(out, "{} {time}", day_name(&local)),
                    -365..=365 => write!(out, "{day} {month} {time}"),
                    _ => write!(out, "{day} {month} {year}"), // exhaustive-ok: matching i64 day delta outside +-365
                };
            }
            Self::Format(format) => strftime(out, format, &local, t.secs()),
        }
    }

    /// An instant as a new string.
    #[must_use]
    pub fn show(&self, t: Time, now: Time) -> String {
        let mut out = String::new();
        self.write(&mut out, t, now);
        out
    }
}

/// An instant in the style of `SLURM_TIME_FORMAT`.
#[must_use]
pub fn timestamp(t: Time) -> String {
    static STYLE: OnceLock<TimeStyle> = OnceLock::new();
    STYLE.get_or_init(TimeStyle::from_env).show(t, now())
}

/// `Fri Dec 25 22:25:57 2026`, the banner of long listings.
#[must_use]
pub fn date_banner(t: Time) -> String {
    let local = localtime::local(t.secs());
    let (day, month) = (day_name(&local), month_name(&local));
    let Local {
        day: date,
        hour,
        minute,
        second,
        year,
        ..
    } = local;
    format!("{day} {month} {date:02} {hour:02}:{minute:02}:{second:02} {year}")
}

/// The conversions of `strftime` that do not depend on the time zone's name.
fn strftime(out: &mut String, format: &str, l: &Local, secs: i64) {
    let mut chars = format.chars();
    while let Some(c) = chars.next() {
        if c != '%' {
            out.push(c);
            continue;
        }
        let spec = chars.next().unwrap_or('%');
        let _ = match spec {
            'Y' => write!(out, "{}", l.year),
            'y' => write!(out, "{:02}", l.year.rem_euclid(100)),
            'm' => write!(out, "{:02}", l.month),
            'd' => write!(out, "{:02}", l.day),
            'e' => write!(out, "{:2}", l.day),
            'H' => write!(out, "{:02}", l.hour),
            'I' => write!(out, "{:02}", (l.hour + 11) % 12 + 1),
            'M' => write!(out, "{:02}", l.minute),
            'S' => write!(out, "{:02}", l.second),
            'p' => write!(out, "{}", if l.hour < 12 { "AM" } else { "PM" }),
            'j' => {
                let day = civil_day(l.year, l.month, l.day) - civil_day(l.year, 1, 1) + 1;
                write!(out, "{day:03}")
            }
            'a' => write!(out, "{}", day_name(l)),
            'b' | 'h' => write!(out, "{}", month_name(l)),
            'T' => write!(out, "{:02}:{:02}:{:02}", l.hour, l.minute, l.second),
            'R' => write!(out, "{:02}:{:02}", l.hour, l.minute),
            'F' => write!(out, "{}-{:02}-{:02}", l.year, l.month, l.day),
            'D' => write!(
                out,
                "{:02}/{:02}/{:02}",
                l.month,
                l.day,
                l.year.rem_euclid(100)
            ),
            's' => write!(out, "{secs}"),
            '%' => write!(out, "%"),
            other => write!(out, "%{other}"),
        };
    }
}

// --- sizes ------------------------------------------------------------------------------

/// Unit letters by power of 1024.
const UNITS: [&str; 6] = ["", "K", "M", "G", "T", "P"];

/// Position of a unit letter in [`UNITS`], for `--units`.
#[must_use]
pub fn unit(letter: &str) -> Option<usize> {
    let letter = letter.to_ascii_uppercase();
    let letter = letter
        .strip_suffix("IB")
        .or_else(|| letter.strip_suffix('B'))
        .unwrap_or(&letter);
    UNITS.iter().position(|u| *u == letter).filter(|i| *i > 0)
}

fn decimal(value: f64, unit: usize) -> String {
    let letter = UNITS[unit.min(5)];
    if value.fract() == 0.0 {
        format!("{value:.0}{letter}")
    } else {
        format!("{value:.2}{letter}")
    }
}

/// A count in units of 1024 to the `from`, moved up while that loses no precision:
/// `1536` MB is `1.50G`, `1537` MB stays `1537M`. Zero has no unit.
#[must_use]
pub fn scaled(value: u64, from: usize) -> String {
    let (mut value, mut at) = (value as f64, from);
    while value >= 1024.0 && value % 512.0 == 0.0 && at < 5 {
        value /= 1024.0;
        at += 1;
    }
    if value == 0.0 {
        "0".to_owned()
    } else {
        decimal(value, at)
    }
}

/// A count in units of 1024 to the `from`, written in the unit `to`.
#[must_use]
pub fn in_unit(value: u64, from: usize, to: usize) -> String {
    let factor = 1024f64.powi(from as i32 - to as i32);
    decimal(value as f64 * factor, to)
}

/// A memory size given in MB: `8G`, `1.50G`, `1537M`, `0`.
#[must_use]
pub fn mem(mb: u64) -> String {
    scaled(mb, 2)
}

/// `code:signal`.
#[must_use]
pub fn exit_pair(exit: Exit) -> String {
    format!("{}:{}", exit.code, exit.signal)
}

// --- names and numbers ------------------------------------------------------------------

/// A name split before its trailing digits.
fn tail(name: &str) -> (&str, &str) {
    let digits = name.bytes().rev().take_while(u8::is_ascii_digit).count();
    name.split_at(name.len() - digits)
}

/// Node names sorted and compressed, which is how squeue and scontrol print them.
#[must_use]
pub fn node_list<S: AsRef<str>>(names: &[S]) -> String {
    let mut sorted: Vec<&str> = names.iter().map(AsRef::as_ref).collect();
    if sorted.len() > 1 {
        sorted.sort_by_key(|n| {
            let (prefix, digits) = tail(n);
            (prefix, digits.parse::<u64>().ok(), *n)
        });
        sorted.dedup();
    }
    ranges_in_order(&sorted)
}

/// Host names compressed without changing their order or dropping repeats, as
/// `scontrol show hostlist` does it: `b2,a1,a10,a2` becomes `b2,a[1,10,2]`.
#[must_use]
pub fn ranges_in_order<S: AsRef<str>>(names: &[S]) -> String {
    /// Consecutive numbers: first and last as written, and the last as a number.
    type Run<'a> = (&'a str, &'a str, u64);
    fn flush(out: &mut String, prefix: &str, runs: &mut Vec<Run<'_>>) {
        if runs.is_empty() {
            return;
        }
        if !out.is_empty() {
            out.push(',');
        }
        out.push_str(prefix);
        let single = runs.len() == 1 && runs[0].0 == runs[0].1;
        if !single {
            out.push('[');
        }
        for (i, (first, last, _)) in runs.drain(..).enumerate() {
            if i > 0 {
                out.push(',');
            }
            out.push_str(first);
            if first != last {
                let _ = write!(out, "-{last}");
            }
        }
        if !single {
            out.push(']');
        }
    }

    let padded = |s: &str| s.len() > 1 && s.starts_with('0');
    let mut out = String::new();
    let mut group = "";
    let mut runs: Vec<Run<'_>> = Vec::new();
    for name in names.iter().map(AsRef::as_ref) {
        let (prefix, digits) = tail(name);
        let Ok(n) = digits.parse::<u64>() else {
            flush(&mut out, group, &mut runs);
            if !out.is_empty() {
                out.push(',');
            }
            out.push_str(name);
            continue;
        };
        if prefix != group {
            flush(&mut out, group, &mut runs);
            group = prefix;
        }
        match runs.last_mut() {
            Some((first, last, end))
                if *end + 1 == n
                    && (digits.len() == last.len() || (!padded(first) && !padded(digits))) =>
            {
                *last = digits;
                *end = n;
            }
            _ => runs.push((digits, digits, n)),
        }
    }
    flush(&mut out, group, &mut runs);
    out
}

/// Increasing numbers as ranges: `0-3,7,9-12`.
#[must_use]
pub fn number_set(numbers: &[u32]) -> String {
    let mut out = String::new();
    let mut at = 0;
    while at < numbers.len() {
        let first = numbers[at];
        while numbers.get(at + 1).is_some_and(|n| *n == numbers[at] + 1) {
            at += 1;
        }
        let sep = if out.is_empty() { "" } else { "," };
        let _ = write!(out, "{sep}{first}");
        if numbers[at] > first {
            let _ = write!(out, "-{}", numbers[at]);
        }
        at += 1;
    }
    out
}

/// The number by which people know a job: `123`, or `123_4` for a task of an array.
#[must_use]
pub fn job_id(job: &Job) -> String {
    match job.array {
        Some(array) => format!("{}_{}", array.base, array.task),
        None => job.id.to_string(),
    }
}

/// The task indices of an array as squeue and scontrol show them, at most `limit`
/// characters (zero: no limit). A long regular stride is written `first-last:step`.
#[must_use]
pub fn task_set(tasks: &[u32], throttle: Option<u32>, limit: usize) -> String {
    let stride = match tasks {
        [a, b, .., last] if tasks.len() > 5 && last - a >= 10 && b - a > 1 => {
            let regular = tasks.windows(2).all(|w| w[1] - w[0] == b - a);
            regular.then(|| format!("{a}-{last}:{}", b - a))
        }
        _ => None,
    };
    let mut out = stride.unwrap_or_else(|| number_set(tasks));
    if let Some(n) = throttle {
        let _ = write!(out, "%{n}");
    }
    if limit > 3 && out.len() > limit {
        out.truncate(limit - 3);
        out.push_str("...");
    }
    out
}

#[cfg(test)]
mod tests;
