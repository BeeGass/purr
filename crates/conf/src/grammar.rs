//! The small languages of Slurm's options: durations, instants, sizes, signals, arrays,
//! dependencies, generic resources, constraints and job selections.
//!
//! Every function takes the value of one option and says what it means, or what is wrong
//! with it. None of them looks at the configuration, so limits such as `MaxArraySize` are
//! for the controller to check.

use std::fmt;
use std::str::FromStr;

use purr_core::ids::JobId;
use purr_core::msg::JobSel;
use purr_core::spec::{ArraySpec, Constraint, GresReq, Per, TaskRange, WarnSignal};
use purr_core::time::Span;

mod dependency;
mod time;

pub use dependency::dependency;
pub use time::{duration, exact, instant, minute_count, seconds};

/// What is wrong with a value, in words.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Bad(pub String);

impl fmt::Display for Bad {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Bad {}

fn bad<T>(what: impl Into<String>) -> Result<T, Bad> {
    Err(Bad(what.into()))
}

/// A number made of digits only; `str::parse` would also allow a sign.
fn number<T: FromStr>(s: &str) -> Option<T> {
    (!s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
        .then(|| s.parse().ok())
        .flatten()
}

/// A number with an optional binary suffix, as in `2k` or `1M`.
pub(crate) fn scaled(s: &str) -> Option<u64> {
    let (digits, shift) = match s.bytes().last()?.to_ascii_lowercase() {
        b'k' => (&s[..s.len() - 1], 10),
        b'm' => (&s[..s.len() - 1], 20),
        b'g' => (&s[..s.len() - 1], 30),
        _ => (s, 0),
    };
    number::<u64>(digits)?.checked_mul(1 << shift)
}

/// A count; one too large to hold is as large as can be, and no node will have it.
fn count(s: &str) -> Option<u32> {
    scaled(s).map(|n| u32::try_from(n).unwrap_or(u32::MAX))
}

/// A number that may have a decimal part, as numerator and denominator.
fn decimal(s: &str) -> Option<(u128, u128)> {
    let Some((whole, part)) = s.split_once('.') else {
        return Some((number(s)?, 1));
    };
    if part.len() > 6 {
        return None;
    }
    let scale = 10_u128.pow(part.len() as u32);
    let whole = if whole.is_empty() { "0" } else { whole };
    let n = number::<u128>(whole)?.checked_mul(scale)?;
    Some((n.checked_add(number(part)?)?, scale))
}

// --- sizes and signals --------------------------------------------------------------------

/// A memory size in MB: `16G`, `2048M`, `1024` (MB) or `500000K`, which rounds up. Beyond what
/// Slurm takes also `1.5T` and `16GiB`. All units are binary, whatever they are called. Zero is
/// returned as it is; for `--mem` it means all of the node.
///
/// # Errors
///
/// Returns `Bad` if `s` is not a valid non-negative decimal with a recognized
/// binary size suffix, or if the converted value overflows `u64`.
pub fn memory_mb(s: &str) -> Result<u64, Bad> {
    scaled_size(s, 1 << 20, 1 << 20)
        .ok_or_else(|| Bad(format!("Invalid memory specification: {s}")))
}

/// A byte-valued option. Bare numbers are bytes, unlike `--mem`.
#[must_use]
pub fn bytes(s: &str) -> Option<u64> {
    scaled_size(s, 1, 1)
}

/// A budget amount, preserving bare whole watts, MiB/s or megabits/s.
/// Explicit dimensions distinguish bits from bytes. Never round a site's
/// upper bound up, or the charge for an individual allocation down.
#[must_use]
pub fn capacity(name: &str, value: &str, upper: bool) -> Option<u32> {
    if let Some(n) = number(value) {
        return Some(n);
    }
    if name == "nvme-mib" {
        let (size, precision) = size_ratio(value, 1 << 20, 1 << 20)?;
        let whole = if upper {
            size / precision
        } else {
            size.div_ceil(precision)
        };
        return u32::try_from(whole).ok();
    }
    let split = value.find(|c: char| c.is_ascii_alphabetic())?;
    let (n, scale) = decimal(&value[..split])?;
    let (multiplier, divisor) = match (name, &value[split..]) {
        ("metadata-ops", "ops/s")
        | ("power-watts", "W")
        | ("io-mibps", "MiB/s" | "MiBps")
        | ("network-mbps", "Mb/s" | "Mbps") => (1, 1),
        ("metadata-ops", "kops/s") | ("power-watts", "kW") | ("network-mbps", "Gb/s" | "Gbps") => {
            (1_000, 1)
        }
        ("power-watts", "MW") | ("network-mbps", "Tb/s" | "Tbps") => (1_000_000, 1),
        ("io-mibps", "B/s" | "Bps") => (1, 1 << 20),
        ("io-mibps", "KiB/s" | "KiBps") => (1, 1 << 10),
        ("io-mibps", "GiB/s" | "GiBps") => (1 << 10, 1),
        ("io-mibps", "TiB/s" | "TiBps") => (1 << 20, 1),
        ("network-mbps", "kb/s" | "kbps") => (1, 1_000),
        _ => return None,
    };
    let amount = n.checked_mul(multiplier)?;
    let precision = scale * divisor;
    let whole = if upper {
        amount / precision
    } else {
        amount.div_ceil(precision)
    };
    u32::try_from(whole).ok()
}

fn scaled_size(s: &str, bare: u64, precision: u64) -> Option<u64> {
    let (size, divisor) = size_ratio(s, bare, precision)?;
    u64::try_from(size.div_ceil(divisor)).ok()
}

fn size_ratio(s: &str, bare: u64, precision: u64) -> Option<(u128, u128)> {
    let t = s.trim();
    let end = t.find(|c: char| c.is_ascii_alphabetic());
    let (amount, unit) = t.split_at(end.unwrap_or(t.len()));
    let unit = match unit.to_ascii_uppercase().as_str() {
        "" => bare,
        "B" => 1,
        "K" | "KB" | "KIB" => 1 << 10,
        "M" | "MB" | "MIB" => 1 << 20,
        "G" | "GB" | "GIB" => 1 << 30,
        "T" | "TB" | "TIB" => 1 << 40,
        "P" | "PB" | "PIB" => 1 << 50,
        _ => return None,
    };
    let (n, scale) = decimal(amount)?;
    let size = n.checked_mul(u128::from(unit))?;
    Some((size, scale * u128::from(precision)))
}

/// Signals by number, starting at one, as on every Linux architecture Rust targets first.
const SIGNALS: [&str; 31] = [
    "HUP", "INT", "QUIT", "ILL", "TRAP", "ABRT", "BUS", "FPE", "KILL", "USR1", "SEGV", "USR2",
    "PIPE", "ALRM", "TERM", "STKFLT", "CHLD", "CONT", "STOP", "TSTP", "TTIN", "TTOU", "URG",
    "XCPU", "XFSZ", "VTALRM", "PROF", "WINCH", "IO", "PWR", "SYS",
];

/// Highest real-time signal.
const MAX_SIGNAL: i32 = 64;

/// A signal number or name, with or without `SIG`, in any case.
///
/// # Errors
///
/// Returns `Bad` if `s` is neither a signal number in `1..=64` nor a known
/// signal name.
pub fn signal(s: &str) -> Result<i32, Bad> {
    let t = s.trim();
    let upper = t.to_ascii_uppercase();
    let name = upper.strip_prefix("SIG").unwrap_or(&upper);
    let found = match number::<i32>(t) {
        Some(n) => (1..=MAX_SIGNAL).contains(&n).then_some(n),
        None => SIGNALS
            .iter()
            .position(|known| *known == name)
            .map(|i| i as i32 + 1),
    };
    found.map_or_else(|| bad(format!("Invalid signal specification: {s}")), Ok)
}

/// The name of a signal without `SIG`, for example "KILL".
#[must_use]
pub fn signal_name(n: i32) -> Option<&'static str> {
    let at = usize::try_from(n).ok()?.checked_sub(1)?;
    SIGNALS.get(at).copied()
}

/// `--signal=[{R|B}:]sig[@seconds]`. `R` is about reservations, which do not exist here.
///
/// # Errors
///
/// Returns `Bad` if the flags, signal specification, or `@seconds` offset is
/// invalid or does not fit in `u16`.
pub fn warn_signal(s: &str) -> Result<WarnSignal, Bad> {
    let wrong = || Bad(format!("Invalid signal specification: {s}"));
    let (flags, rest) = s.trim().split_once(':').unwrap_or(("", s.trim()));
    if !flags.bytes().all(|b| b"rbRB".contains(&b)) {
        return Err(wrong());
    }
    let (name, before) = match rest.split_once('@') {
        Some((name, secs)) => (
            name,
            seconds(secs)
                .and_then(|n| u16::try_from(n).ok())
                .ok_or_else(wrong)?,
        ),
        None => (rest, 60),
    };
    Ok(WarnSignal {
        signal: signal(name).map_err(|_| wrong())?,
        before: Span::from_secs(i64::from(before)),
        batch_only: flags.contains(['b', 'B']),
    })
}

// --- arrays and job selections ------------------------------------------------------------

/// `N`, `N-M` or `N-M:step`.
fn task_range(s: &str) -> Option<TaskRange> {
    let (span, step) = match s.split_once(':') {
        Some((span, step)) => (span, number(step).filter(|n| *n > 0)?),
        None => (s, 1),
    };
    let (first, last) = span.split_once('-').unwrap_or((span, span));
    let (first, last) = (number(first)?, number(last)?);
    (first <= last).then_some(TaskRange { first, last, step })
}

fn task_ranges(s: &str) -> Option<Vec<TaskRange>> {
    s.split(',').map(|r| task_range(r.trim())).collect()
}

/// `--array`: ranges such as `0-15:4,20`, optionally `%N` for at most `N` at a time.
///
/// # Errors
///
/// Returns `Bad` if any task range or optional `%N` limit is malformed or has
/// invalid bounds or step.
pub fn array(s: &str) -> Result<ArraySpec, Bad> {
    let t = s.trim();
    let parsed = (|| {
        let (list, max) = match t.split_once('%') {
            Some((list, max)) => (list, Some(number::<u32>(max)?)),
            None => (t, None),
        };
        Some(ArraySpec {
            ranges: task_ranges(list)?,
            max_running: max.filter(|n| *n > 0),
        })
    })();
    parsed.map_or_else(|| bad(format!("Invalid job array specification: {s}")), Ok)
}

/// Split job selectors without breaking a list of array indices. Reject
/// empty items and broken brackets before a control request can take effect.
///
/// # Errors
///
/// Returns `Bad` if brackets are nested or unbalanced, any item is empty, or
/// the list exceeds 131,072 items.
pub fn job_items(value: &str) -> Result<Vec<&str>, Bad> {
    let bad = || Bad(format!("Invalid job list: {value}"));
    let mut parts = Vec::new();
    let mut bracket = false;
    let mut from = 0;
    for (at, byte) in value.bytes().enumerate() {
        match (byte, bracket) {
            (b'[', true) | (b']', false) => return Err(bad()),
            (b'[', false) => bracket = true,
            (b']', true) => bracket = false,
            (b',', false) => {
                let part = value[from..at].trim();
                if part.is_empty() || parts.len() >= 131_071 {
                    return Err(bad());
                }
                parts.push(part);
                from = at + 1;
            }
            _ => {}
        }
    }
    let rest = value[from..].trim();
    if bracket || rest.is_empty() {
        return Err(bad());
    }
    parts.push(rest);
    Ok(parts)
}

/// A job as commands name it: `123`, `123_4`, `123_*` or `123_[1-3,7:2]`.
///
/// # Errors
///
/// Returns `Bad` if the job id is not positive or the task selection syntax or
/// range is invalid.
pub fn job_sel(s: &str) -> Result<JobSel, Bad> {
    let t = s.trim();
    let parsed = (|| {
        let (id, tasks) = match t.split_once('_') {
            Some((id, tasks)) => (id, Some(tasks)),
            None => (t, None),
        };
        let job = JobId(number(id).filter(|n| *n > 0)?);
        let tasks = match tasks {
            None | Some("*") => None,
            Some(list) => Some(match list.strip_prefix('[') {
                Some(inner) => {
                    let inner = inner.strip_suffix(']')?;
                    // squeue shows the throttle inside the brackets; accept it back.
                    let inner = match inner.split_once('%') {
                        Some((ranges, max)) => number::<u32>(max).map(|_| ranges)?,
                        None => inner,
                    };
                    task_ranges(inner)?
                }
                None => vec![task_range(list).filter(|r| r.first == r.last)?],
            }),
        };
        Some(JobSel { job, tasks })
    })();
    parsed.map_or_else(|| bad(format!("Invalid job id specified: {s}")), Ok)
}

// --- generic resources ------------------------------------------------------------------

/// Adds a request, joining it with an earlier one for the same thing.
fn want(list: &mut Vec<GresReq>, kind: &str, model: Option<&str>, count: u32, per: Per) {
    if count == 0 {
        return;
    }
    let same = list
        .iter_mut()
        .find(|g| g.kind == kind && g.model.as_deref() == model);
    match same {
        Some(g) => g.count = g.count.saturating_add(count),
        None => list.push(GresReq {
            kind: kind.to_owned(),
            model: model.map(str::to_owned),
            count,
            per,
        }),
    }
}

fn name(s: &str) -> Option<&str> {
    let fine = |c: char| c.is_ascii_alphanumeric() || "_-.".contains(c);
    (!s.is_empty() && s.chars().all(fine)).then_some(s)
}

/// `--gres` and relatives: `name[[:type]:count]`, comma separated, for example `gpu:2`,
/// `gpu:a100:4` or `shard:24`. The TRES spelling `gres/gpu=1` works too, `none` asks for
/// nothing and counts may end in K, M or G.
///
/// # Errors
///
/// Returns `Bad` if any item has too many fields, an invalid resource name or
/// model, or a malformed count.
pub fn gres(s: &str, per: Per) -> Result<Vec<GresReq>, Bad> {
    let wrong = || {
        Bad(format!(
            "Invalid generic resource (gres) specification: {s}"
        ))
    };
    let mut out = Vec::new();
    if s.trim().eq_ignore_ascii_case("none") {
        return Ok(out);
    }
    for item in s.split(',').map(str::trim) {
        let item = item
            .strip_prefix("gres/")
            .or_else(|| item.strip_prefix("gres:"))
            .unwrap_or(item);
        let fields: Vec<&str> = item.split([':', '=']).collect();
        let (kind, model, count) = match fields[..] {
            [kind] => (kind, None, 1),
            [kind, last] => match count(last) {
                Some(n) => (kind, None, n),
                None => (kind, Some(last), 1),
            },
            [kind, model, n] => (kind, Some(model), count(n).ok_or_else(wrong)?),
            _ => return Err(wrong()),
        };
        let kind = name(kind).ok_or_else(wrong)?;
        let model = model.map(|m| name(m).ok_or_else(wrong)).transpose()?;
        want(&mut out, kind, model, count, per);
    }
    Ok(out)
}

/// The `--gpus` family: `[type:]count`, comma separated.
///
/// # Errors
///
/// Returns `Bad` if any item has an invalid GPU model name or count.
pub fn gpus(s: &str, per: Per) -> Result<Vec<GresReq>, Bad> {
    let wrong = || Bad(format!("Invalid GPU specification: {s}"));
    let mut out = Vec::new();
    for item in s.split(',').map(str::trim) {
        let (model, number) = match item.rsplit_once(':') {
            Some((model, number)) => (Some(name(model).ok_or_else(wrong)?), number),
            None => (None, item),
        };
        let number = count(number).ok_or_else(wrong)?;
        want(&mut out, "gpu", model, number, per);
    }
    Ok(out)
}

// --- constraints and node counts ------------------------------------------------------------

/// Longest constraint taken. The expression tree is walked by recursion.
const MAX_CONSTRAINT: usize = 1024;

/// `--constraint`: feature names joined by `&` or `,` (both) and `|` (either), read from
/// left to right, with parentheses. `feature*count` asks for so many nodes with it, and one
/// pair of square brackets holds several counts joined by `&`, or features of which all nodes
/// have the same one, joined by `|`.
///
/// # Errors
///
/// Returns `Bad` if `s` exceeds `MAX_CONSTRAINT`, nests parentheses too deeply,
/// uses more than one bracket group, mixes incompatible operators, or has
/// invalid syntax.
pub fn constraint(s: &str) -> Result<Constraint, Bad> {
    if s.len() > MAX_CONSTRAINT {
        return bad("the constraint is too long");
    }
    let wrong = || Bad(format!("Invalid feature specification: {s}"));
    let (first, rest) = operand(s, 0).ok_or_else(wrong)?;
    // A count without brackets stands alone, for one feature.
    if let Some(after) = rest.trim_start().strip_prefix('*') {
        let single = matches!(first, Constraint::Has(_));
        return match times(after).filter(|(_, tail)| single && tail.trim().is_empty()) {
            Some((n, _)) => Ok(Constraint::Count(Box::new(first), n)),
            None => Err(wrong()),
        };
    }
    let (found, rest) = joined(first, rest, 0).ok_or_else(wrong)?;
    let brackets = s.matches('[').count();
    if rest.is_empty() && brackets <= 1 {
        Ok(found)
    } else {
        Err(wrong())
    }
}

/// True if an expression says something about the nodes together.
fn of_a_set(tree: &Constraint) -> bool {
    let parts = tree.parts();
    !parts.one_of.is_empty() || !parts.counts.is_empty()
}

fn expression(s: &str, depth: u32) -> Option<(Constraint, &str)> {
    let (first, rest) = operand(s, depth)?;
    joined(first, rest, depth)
}

/// The operands after the first one.
fn joined(mut tree: Constraint, mut rest: &str, depth: u32) -> Option<(Constraint, &str)> {
    loop {
        rest = rest.trim_start();
        let both = match rest.bytes().next() {
            Some(b'&' | b',') => true,
            Some(b'|') => false,
            _ => return Some((tree, rest)),
        };
        let (next, after) = operand(&rest[1..], depth)?;
        // What is said about the nodes together holds for all of them.
        if !both && (of_a_set(&tree) || of_a_set(&next)) {
            return None;
        }
        // A list of counts stays as it is, or it could not be written again.
        let counted = |p: &Constraint| matches!(p, Constraint::Count(..));
        tree = match (both, tree) {
            (true, Constraint::All(mut parts)) if !parts.iter().all(counted) => {
                parts.push(next);
                Constraint::All(parts)
            }
            (false, Constraint::Any(mut parts)) => {
                parts.push(next);
                Constraint::Any(parts)
            }
            (true, first) => Constraint::All(vec![first, next]),
            (false, first) => Constraint::Any(vec![first, next]),
        };
        rest = after;
    }
}

fn operand(s: &str, depth: u32) -> Option<(Constraint, &str)> {
    let s = s.trim_start();
    if let Some(inner) = s.strip_prefix('(') {
        // Deeper than anyone writes by hand, and far from the end of the stack.
        if depth >= 32 {
            return None;
        }
        let (tree, rest) = expression(inner, depth + 1)?;
        return Some((tree, rest.strip_prefix(')')?));
    }
    if let Some(inner) = s.strip_prefix('[') {
        return (depth == 0).then(|| bracket(inner)).flatten();
    }
    let end = s
        .find(|c: char| "&|,()!*[]".contains(c) || c.is_whitespace())
        .unwrap_or(s.len());
    let (word, rest) = s.split_at(end);
    (!word.is_empty()).then(|| (Constraint::Has(word.to_owned()), rest))
}

/// A number of nodes, at least one.
fn times(s: &str) -> Option<(u32, &str)> {
    let end = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
    let (digits, rest) = s.split_at(end);
    let n = digits.parse().ok().filter(|n| *n > 0)?;
    Some((n, rest))
}

/// What follows `[`, up to and including `]`.
fn bracket(mut s: &str) -> Option<(Constraint, &str)> {
    let mut items = Vec::new();
    let mut both = None;
    loop {
        let (item, rest) = operand(s, 1)?;
        let mut rest = rest.trim_start();
        let mut counted = None;
        if let Some(after) = rest.strip_prefix('*') {
            let (n, after) = times(after)?;
            (counted, rest) = (Some(n), after.trim_start());
        }
        items.push((item, counted));
        let next = match rest.bytes().next() {
            Some(b'&' | b',') => true,
            Some(b'|') => false,
            Some(b']') => {
                s = &rest[1..];
                break;
            }
            _ => return None,
        };
        if both.replace(next).is_some_and(|before| before != next) {
            return None;
        }
        s = &rest[1..];
    }
    let tree = if items.iter().all(|i| i.1.is_none()) && both != Some(true) {
        Constraint::OneOf(items.into_iter().map(|i| i.0).collect())
    } else if both != Some(false) && items.iter().all(|i| i.1.is_some()) {
        let mut counts: Vec<Constraint> = items
            .into_iter()
            .filter_map(|(item, n)| Some(Constraint::Count(Box::new(item), n?)))
            .collect();
        if counts.len() == 1 {
            counts.remove(0)
        } else {
            Constraint::All(counts)
        }
    } else {
        return None;
    };
    Some((tree, s))
}

/// `--nodes`: `2` means exactly two, `2-4` anything from two to four. Counts may end in K.
///
/// # Errors
///
/// Returns `Bad` if `s` contains `,` or `:`, cannot be parsed as a positive
/// node count or range, or has an upper bound below the lower bound.
pub fn node_count(s: &str) -> Result<(u32, Option<u32>), Bad> {
    let t = s.trim();
    if t.contains([',', ':']) {
        return bad(format!("lists of node counts are not supported: {s}"));
    }
    let (min, max) = t.split_once('-').unwrap_or((t, t));
    match (count(min), count(max)) {
        (Some(min), Some(max)) if 0 < min && min <= max => Ok((min, Some(max))),
        _ => bad(format!("Invalid node count specification: {s}")),
    }
}

#[cfg(test)]
mod tests;
