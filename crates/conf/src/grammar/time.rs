//! Durations and instants, as `--time`, `--begin` and `sacct -S` take them.

use purr_core::time::{Span, Time};
use purr_sys::localtime::{self, Local};

use super::{Bad, bad, decimal, number};

/// Longest duration that can be written, in minutes. Slurm keeps minutes in 32 bits and
/// uses the top values as markers.
const MAX_MINUTES: u64 = 0xFFFF_FFFD;

/// A duration as `--time` takes it: `M`, `M:S`, `H:M:S`, `D-H`, `D-H:M` or `D-H:M:S`, and
/// beyond what Slurm takes also with units, as in `2h30m` or `1.5d`. Seconds round up to
/// whole minutes. Zero, `-1`, `UNLIMITED` and `INFINITE` mean no limit.
///
/// # Errors
///
/// Returns `Bad` if `s` cannot be parsed as a duration or exceeds the maximum
/// supported number of minutes (`MAX_MINUTES`).
pub fn duration(s: &str) -> Result<Span, Bad> {
    let t = s.trim();
    if t == "-1" || t.eq_ignore_ascii_case("unlimited") || t.eq_ignore_ascii_case("infinite") {
        return Ok(Span::UNLIMITED);
    }
    match minute_count(t) {
        Some(0) => Ok(Span::UNLIMITED),
        Some(m) if m <= MAX_MINUTES => Ok(Span::from_mins(m as i64)),
        _ => bad(format!("Invalid time specification: {s}")),
    }
}

/// A duration in a setting of our own: with units it is exact, otherwise as [`duration`] has it.
///
/// # Errors
///
/// Returns `Bad` if `s` cannot be parsed as a unit duration or [`duration`], or
/// exceeds the maximum supported duration (`MAX_MINUTES` minutes).
pub fn exact(s: &str) -> Result<Span, Bad> {
    match with_units(s.trim()) {
        Some(secs) if secs <= MAX_MINUTES * 60 => Ok(Span::from_secs(secs as i64)),
        _ => duration(s),
    }
}

/// A seconds-valued flag retains its original unit for bare numbers.
/// Explicit units are rounded up to seconds and overflow is refused.
#[must_use]
pub fn seconds(value: &str) -> Option<u64> {
    let value = value.trim();
    number(value).or_else(|| with_units(value))
}

/// A finite number of minutes. Keep a zero delay or increment distinct
/// from the unlimited sentinel used for an absolute job time limit.
#[must_use]
pub fn minute_count(value: &str) -> Option<u64> {
    let value = value.trim();
    minutes(value).or_else(|| Some(with_units(value)?.div_ceil(60)))
}

/// Sum in millionths before rounding once. Rounding the individual
/// terms of `0.001h56.4s` would incorrectly make it two minutes.
fn with_units(t: &str) -> Option<u64> {
    const SCALE: u128 = 1_000_000;
    let mut rest = t;
    let mut micros = 0_u128;
    let mut above = u128::MAX;
    while !rest.is_empty() {
        let end = rest.find(|c: char| c.is_ascii_alphabetic())?;
        let (amount, tail) = rest.split_at(end);
        let letters = tail.bytes().take_while(u8::is_ascii_alphabetic).count();
        let unit = match tail[..letters].to_ascii_lowercase().as_str() {
            "w" | "week" | "weeks" => 604_800,
            "d" | "day" | "days" => 86_400,
            "h" | "hour" | "hours" => 3600,
            "m" | "minute" | "minutes" => 60,
            "s" | "second" | "seconds" => 1,
            _ => return None,
        };
        let (n, scale) = decimal(amount)?;
        if unit >= above {
            return None;
        }
        above = unit;
        micros = micros.checked_add(n.checked_mul(unit * (SCALE / scale))?)?;
        rest = &tail[letters..];
    }
    (!t.is_empty()).then_some(())?;
    u64::try_from(micros.div_ceil(SCALE)).ok()
}

fn minutes(t: &str) -> Option<u64> {
    let (days, clock) = match t.split_once('-') {
        Some((d, rest)) => (Some(number::<u64>(d)?), rest),
        None => (None, t),
    };
    let fields: Vec<u64> = clock.split(':').map(number).collect::<Option<_>>()?;
    let [hours, mins, secs] = match (days, fields.as_slice()) {
        (None, &[m]) => [0, m, 0],
        (None, &[m, s]) => [0, m, s],
        (None | Some(_), &[h, m, s]) => [h, m, s],
        (Some(_), &[h]) => [h, 0, 0],
        (Some(_), &[h, m]) => [h, m, 0],
        _ => return None,
    };
    let seconds = days
        .unwrap_or(0)
        .checked_mul(86_400)?
        .checked_add(hours.checked_mul(3600)?)?
        .checked_add(mins.checked_mul(60)?)?
        .checked_add(secs)?;
    Some(seconds.div_ceil(60))
}

/// Anything earlier than this is not taken for a Unix time after `uts`.
const MIN_UTS: i64 = 1_000_000;

/// A time of day.
#[derive(Clone, Copy, Default)]
struct Clock {
    hour: i32,
    minute: i32,
    second: i32,
}

/// One piece of a time specification.
enum Piece {
    /// `now+...` and `uts...`, which say everything.
    Exact(Time),
    /// A calendar day; the year may be left out.
    Date(Option<i32>, i32, i32),
    /// A time of day.
    Clock(Clock),
}

/// An instant as `--begin`, `--deadline` and `sacct -S/-E` take it.
///
/// Pieces may be combined, separated by spaces, `T` or `-`; a later piece replaces an
/// earlier one of its kind. With `past` false a time of day that has gone by means
/// tomorrow and a date without a year means its next occurrence. With `past` true both
/// refer to today and to this year.
///
/// # Errors
///
/// Returns `Bad` if `s` contains malformed syntax, combines `now` or `uts` with
/// other pieces, or specifies a calendar time that cannot be resolved.
pub fn instant(s: &str, now: Time, past: bool) -> Result<Time, Bad> {
    let lower = s.to_ascii_lowercase();
    let text = lower.trim();
    let wrong = |at: usize| Bad(format!("Invalid time specification (pos={at}): {s}"));

    let today = localtime::local(now.secs());
    let mut date = None;
    let mut clock = None;
    let mut exact = None;
    let mut at = 0;
    let mut count = 0;
    loop {
        let (piece, next) = piece(text, at, now, &today).map_err(wrong)?;
        count += 1;
        match piece {
            Piece::Exact(t) => exact = Some(t),
            Piece::Date(y, m, d) => date = Some((y, m, d)),
            Piece::Clock(c) => clock = Some(c),
        }
        if next == text.len() {
            break;
        }
        at = skip_separators(text, next);
        if at == next || at == text.len() {
            return Err(wrong(next));
        }
    }
    if let Some(t) = exact {
        return if count == 1 { Ok(t) } else { Err(wrong(0)) };
    }

    let c = clock.unwrap_or_default();
    let resolve = |year, month, day| {
        localtime::unix(&Local {
            year,
            month,
            day,
            hour: c.hour,
            minute: c.minute,
            second: c.second,
            weekday: 0,
        })
    };
    let secs = match date {
        None => match resolve(today.year, today.month, today.day) {
            Some(t) if !past && t <= now.secs() => resolve(today.year, today.month, today.day + 1),
            t => t,
        },
        Some((Some(year), month, day)) => resolve(year, month, day),
        Some((None, month, day)) => match resolve(today.year, month, day) {
            Some(t) if !past && t < now.secs() => resolve(today.year + 1, month, day),
            t => t,
        },
    };
    secs.map(at_second).ok_or_else(|| wrong(0))
}

/// The instant `secs` after the epoch, kept within what [`Time`] can express.
fn at_second(secs: i64) -> Time {
    Time(secs.saturating_mul(1000).clamp(0, Time::FAR.0))
}

fn skip_separators(s: &str, mut at: usize) -> usize {
    let b = s.as_bytes();
    while let Some(&c) = b.get(at) {
        // A "t" joins a date and a time, but it also begins "today" and "teatime".
        let joint = c == b't' && b.get(at + 1).is_some_and(u8::is_ascii_digit);
        if !(c.is_ascii_whitespace() || c == b'-' || joint) {
            break;
        }
        at += 1;
    }
    at
}

fn skip_spaces(s: &str, at: usize) -> usize {
    at + (s[at..].len() - s[at..].trim_start().len())
}

/// The run of digits at `at`, and where it ends.
fn digits(s: &str, at: usize) -> (&str, usize) {
    let end = s[at..]
        .find(|c: char| !c.is_ascii_digit())
        .map_or(s.len(), |n| at + n);
    (&s[at..end], end)
}

/// A field of `min..=max` digits whose value lies in `range`; errors give its position.
fn field(
    s: &str,
    at: usize,
    width: std::ops::RangeInclusive<usize>,
    range: std::ops::RangeInclusive<i32>,
) -> Result<(i32, usize), usize> {
    let (text, end) = digits(s, at);
    match number(text) {
        Some(n) if width.contains(&text.len()) && range.contains(&n) => Ok((n, end)),
        _ => Err(at),
    }
}

/// Reads the piece that starts at `at`. The error is the position of what is wrong.
fn piece(s: &str, at: usize, now: Time, today: &Local) -> Result<(Piece, usize), usize> {
    let rest = &s[at..];
    if rest.starts_with("uts") {
        let from = skip_spaces(s, at + 3);
        let (text, end) = digits(s, from);
        let secs = number::<i64>(text).filter(|n| *n >= MIN_UTS).ok_or(at)?;
        return Ok((Piece::Exact(at_second(secs)), end));
    }
    if rest.starts_with("now") {
        return offset_from_now(s, at + 3, now);
    }
    let word = [
        (
            "today",
            Piece::Date(Some(today.year), today.month, today.day),
        ),
        (
            "tomorrow",
            Piece::Date(Some(today.year), today.month, today.day + 1),
        ),
        ("midnight", Piece::Clock(hour(0))),
        ("noon", Piece::Clock(hour(12))),
        ("elevenses", Piece::Clock(hour(11))),
        ("fika", Piece::Clock(hour(15))),
        ("teatime", Piece::Clock(hour(16))),
    ]
    .into_iter()
    .find(|(w, _)| rest.starts_with(w));
    if let Some((w, piece)) = word {
        return Ok((piece, at + w.len()));
    }
    let (lead, end) = digits(s, at);
    match s.as_bytes().get(end) {
        Some(b':') => clock_from(s, at),
        Some(b'-') if lead.len() == 4 => {
            let year = number(lead).ok_or(at)?;
            let (month, end) = field(s, end + 1, 1..=2, 1..=12)?;
            if s.as_bytes().get(end) != Some(&b'-') {
                return Err(end);
            }
            let (day, end) = field(s, end + 1, 1..=2, 1..=31)?;
            Ok((Piece::Date(Some(year), month, day), end))
        }
        Some(&sep @ (b'/' | b'.')) => {
            let (month, end) = field(s, at, 1..=2, 1..=12)?;
            let (day, end) = field(s, end + 1, 1..=2, 1..=31)?;
            if s.as_bytes().get(end) != Some(&sep) {
                return Ok((Piece::Date(None, month, day), end));
            }
            let (year, end) = field(s, end + 1, 2..=2, 0..=99)?;
            Ok((Piece::Date(Some(2000 + year), month, day), end))
        }
        // MMDD or MMDDYY.
        _ if lead.len() == 4 || lead.len() == 6 => {
            let part = |from: usize| number::<i32>(&lead[from..from + 2]).unwrap_or(0);
            let (month, day) = (part(0), part(2));
            if !(1..=12).contains(&month) {
                return Err(at);
            }
            if !(1..=31).contains(&day) {
                return Err(at + 2);
            }
            let year = (lead.len() == 6).then(|| 2000 + part(4));
            Ok((Piece::Date(year, month, day), end))
        }
        _ => Err(at),
    }
}

fn hour(hour: i32) -> Clock {
    Clock {
        hour,
        ..Clock::default()
    }
}

/// `HH:MM[:SS]`, optionally followed by `AM` or `PM`.
fn clock_from(s: &str, at: usize) -> Result<(Piece, usize), usize> {
    let (hour, end) = field(s, at, 1..=2, 0..=23)?;
    let (minute, mut end) = field(s, end + 1, 2..=2, 0..=59)?;
    let mut second = 0;
    if s.as_bytes().get(end) == Some(&b':') {
        (second, end) = field(s, end + 1, 2..=2, 0..=59)?;
    }
    let mut clock = Clock {
        hour,
        minute,
        second,
    };
    let from = skip_spaces(s, end);
    let half = ["am", "pm"].iter().position(|w| s[from..].starts_with(w));
    if let Some(pm) = half {
        if hour > 12 {
            return Err(from);
        }
        clock.hour = hour % 12 + 12 * pm as i32;
        end = from + 2;
    }
    Ok((Piece::Clock(clock), end))
}

/// What may follow `now`: nothing, or a signed count of a unit (seconds unless named).
fn offset_from_now(s: &str, at: usize, now: Time) -> Result<(Piece, usize), usize> {
    let sign_at = skip_spaces(s, at);
    let sign: i64 = match s.as_bytes().get(sign_at) {
        Some(b'+') => 1,
        // "now-10:00" would mean something else, but no such form exists.
        Some(b'-') => -1,
        _ => return Ok((Piece::Exact(now), at)),
    };
    let from = skip_spaces(s, sign_at + 1);
    let moved = |seconds: i64| {
        let offset = seconds.saturating_mul(1000).saturating_mul(sign);
        Piece::Exact(Time(now.0.saturating_add(offset).clamp(0, Time::FAR.0)))
    };
    // `now+2h30m`, which Slurm does not know: there the unit is a whole word, and only one.
    let word = s[from..].split_whitespace().next().unwrap_or_default();
    if let Some(seconds) = with_units(word) {
        let seconds = i64::try_from(seconds).unwrap_or(i64::MAX);
        return Ok((moved(seconds), from + word.len()));
    }
    let (text, end) = digits(s, from);
    let count: i64 = number(text).ok_or(from)?;
    let unit_at = skip_spaces(s, end);
    let word: String = s[unit_at..]
        .chars()
        .take_while(char::is_ascii_alphabetic)
        .collect();
    let seconds: i64 = match word.strip_suffix('s').unwrap_or(&word) {
        "" | "second" => 1,
        "minute" => 60,
        "hour" => 3600,
        "day" => 86_400,
        "week" => 7 * 86_400,
        _ => return Err(unit_at),
    };
    let end = if word.is_empty() {
        end
    } else {
        unit_at + word.len()
    };
    Ok((moved(count.saturating_mul(seconds)), end))
}
