//! Scheduled recurring jobs (`scrontab`): UTC 5-field cron schedules,
//! crontab records, uploads, and replayable events. Zero I/O.

use std::fmt;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::ids::JobId;
use crate::spec::JobSpec;
use crate::time::Time;

const ALL_MINUTES: u64 = (1_u64 << 60) - 1;
const ALL_HOURS: u32 = (1_u32 << 24) - 1;
const ALL_DAYS: u32 = ((1_u32 << 31) - 1) << 1;
const ALL_MONTHS: u16 = ((1_u16 << 12) - 1) << 1;
const ALL_WEEKDAYS: u8 = (1_u8 << 7) - 1;

/// Maximum Gregorian year cycle needed to match any valid `(month, day, weekday)`.
const MAX_SCAN_YEARS: i64 = 400;

/// Reason a 5-field UTC cron schedule could not be parsed.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ScheduleError {
    /// Input was empty or whitespace-only.
    Empty,
    /// Expected exactly five whitespace-separated fields (or a supported `@` alias).
    FieldCount(usize),
    /// A field contained an invalid token, step, or range.
    InvalidField {
        /// Zero-based field position (`0` = minute .. `4` = weekday).
        index: usize,
        /// Raw field text.
        text: String,
    },
    /// A numeric value fell outside the field's allowed bounds.
    OutOfRange {
        /// Zero-based field position.
        index: usize,
        /// Parsed numeric value.
        value: u32,
        /// Inclusive minimum allowed value.
        min: u32,
        /// Inclusive maximum allowed value.
        max: u32,
    },
    /// A step value after `/` was zero or malformed.
    InvalidStep {
        /// Zero-based field position.
        index: usize,
        /// Raw step text.
        text: String,
    },
    /// A range had a start value strictly greater than its end value.
    ReversedRange {
        /// Zero-based field position.
        index: usize,
        /// Range start.
        start: u32,
        /// Range end.
        end: u32,
    },
}

const _: () = assert!(std::mem::size_of::<ScheduleError>() <= 48);

impl fmt::Display for ScheduleError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => f.write_str("empty cron schedule"),
            Self::FieldCount(n) => write!(f, "expected 5 cron fields, got {n}"),
            Self::InvalidField { index, text } => {
                write!(f, "invalid cron field {index}: '{text}'")
            }
            Self::OutOfRange {
                index,
                value,
                min,
                max,
            } => write!(f, "cron field {index} value {value} outside {min}..={max}"),
            Self::InvalidStep { index, text } => {
                write!(f, "invalid cron step in field {index}: '{text}'")
            }
            Self::ReversedRange { index, start, end } => {
                write!(f, "reversed cron range in field {index}: {start}-{end}")
            }
        }
    }
}

impl std::error::Error for ScheduleError {}

/// A parsed 5-field UTC cron schedule stored as compact bitsets.
///
/// Field semantics match POSIX/Vixie cron in UTC:
/// - `minutes`: bits `0..=59`
/// - `hours`: bits `0..=23`
/// - `days`: bits `1..=31`
/// - `months`: bits `1..=12`
/// - `weekdays`: bits `0..=6` (`0` = Sunday; `7` is normalized to `0`)
///
/// When both day-of-month and day-of-week are restricted (neither is `*`), a date
/// matches if either condition holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Schedule {
    /// Allowed UTC minutes (`0..=59`).
    pub minutes: u64,
    /// Allowed UTC hours (`0..=23`).
    pub hours: u32,
    /// Allowed UTC days of month (`1..=31`).
    pub days: u32,
    /// Allowed UTC months (`1..=12`).
    pub months: u16,
    /// Allowed UTC days of week (`0..=6`, Sunday = `0`).
    pub weekdays: u8,
    /// Whether the day-of-month field was an unrestricted wildcard (`*`).
    pub dom_any: bool,
    /// Whether the day-of-week field was an unrestricted wildcard (`*`).
    pub dow_any: bool,
}

impl Schedule {
    /// Parse a 5-field UTC cron expression or standard `@` alias.
    ///
    /// # Errors
    /// Returns [`ScheduleError`] when the input is empty, has the wrong number of fields,
    /// or contains an invalid token, step, or out-of-range value.
    pub fn parse(spec: &str) -> Result<Self, ScheduleError> {
        let trimmed = spec.trim();
        if trimmed.is_empty() {
            return Err(ScheduleError::Empty);
        }
        let expanded = match trimmed.to_ascii_lowercase().as_str() {
            "@yearly" | "@annually" => "0 0 1 1 *",
            "@monthly" => "0 0 1 * *",
            "@weekly" => "0 0 * * 0",
            "@daily" | "@midnight" => "0 0 * * *",
            "@hourly" => "0 * * * *",
            _ => trimmed,
        };
        let fields: Vec<&str> = expanded.split_whitespace().collect();
        if fields.len() != 5 {
            return Err(ScheduleError::FieldCount(fields.len()));
        }
        let (minutes, _) = parse_field(0, fields[0], 0, 59, None)?;
        let (hours, _) = parse_field(1, fields[1], 0, 23, None)?;
        let (days, dom_any) = parse_field(2, fields[2], 1, 31, None)?;
        let (months, _) = parse_field(3, fields[3], 1, 12, Some(parse_month_name))?;
        let (raw_weekdays, dow_any) = parse_field(4, fields[4], 0, 7, Some(parse_weekday_name))?;
        let mut weekdays = (raw_weekdays & 0x7f) as u8;
        if (raw_weekdays & (1_u64 << 7)) != 0 {
            weekdays |= 1;
        }
        Ok(Self {
            minutes: minutes & ALL_MINUTES,
            hours: (hours as u32) & ALL_HOURS,
            days: (days as u32) & ALL_DAYS,
            months: (months as u16) & ALL_MONTHS,
            weekdays: weekdays & ALL_WEEKDAYS,
            dom_any,
            dow_any,
        })
    }

    /// True if `time` falls in a UTC minute selected by this schedule.
    #[must_use]
    pub fn matches(&self, time: Time) -> bool {
        let secs = time.secs();
        let total_mins = secs.div_euclid(60);
        let minute = total_mins.rem_euclid(60) as u32;
        let total_hours = total_mins.div_euclid(60);
        let hour = total_hours.rem_euclid(24) as u32;
        let day_index = total_hours.div_euclid(24);
        let (_, month, day) = civil_from_days(day_index);
        let weekday = weekday_from_days(day_index);

        (self.minutes & (1_u64 << minute)) != 0
            && (self.hours & (1_u32 << hour)) != 0
            && (self.months & (1_u16 << month)) != 0
            && self.day_matches(day, weekday)
    }

    /// Earliest UTC minute slot strictly after `time` that satisfies this schedule.
    ///
    /// Returns `None` if no matching slot exists within the 400-year Gregorian cycle
    /// or if the result overflows [`Time::FAR`].
    #[must_use]
    pub fn next_slot_after(&self, time: Time) -> Option<Time> {
        if self.minutes == 0
            || self.hours == 0
            || self.days == 0
            || self.months == 0
            || self.weekdays == 0
        {
            return None;
        }
        let start_min = time.secs().div_euclid(60).checked_add(1)?;
        let start_hour = start_min.div_euclid(60);
        let start_minute = start_min.rem_euclid(60) as u32;
        let start_day_idx = start_hour.div_euclid(24);
        let start_h = start_hour.rem_euclid(24) as u32;
        let (start_year, start_month, start_day) = civil_from_days(start_day_idx);
        let max_year = start_year.checked_add(MAX_SCAN_YEARS)?;

        let mut year = start_year;
        let mut month = start_month;
        let mut day = start_day;
        let mut hour = start_h;
        let mut minute = start_minute;

        while year <= max_year {
            let Some(next_month) = next_set_in(u64::from(self.months), month, 12) else {
                year = year.checked_add(1)?;
                month = 1;
                day = 1;
                hour = 0;
                minute = 0;
                continue;
            };
            if next_month != month {
                month = next_month;
                day = 1;
                hour = 0;
                minute = 0;
            }
            let dim = days_in_month(year, month);
            let mut found_day = None;
            for d in day..=dim {
                let day_idx = days_from_civil(year, month, d);
                if self.day_matches(d, weekday_from_days(day_idx)) {
                    found_day = Some((d, day_idx));
                    break;
                }
            }
            let Some((chosen_day, day_idx)) = found_day else {
                if month == 12 {
                    year = year.checked_add(1)?;
                    month = 1;
                } else {
                    month += 1;
                }
                day = 1;
                hour = 0;
                minute = 0;
                continue;
            };
            if chosen_day != day {
                day = chosen_day;
                hour = 0;
                minute = 0;
            }
            let Some(next_hour) = next_set_in(u64::from(self.hours), hour, 23) else {
                if day < dim {
                    day += 1;
                } else if month == 12 {
                    year = year.checked_add(1)?;
                    month = 1;
                    day = 1;
                } else {
                    month += 1;
                    day = 1;
                }
                hour = 0;
                minute = 0;
                continue;
            };
            if next_hour != hour {
                hour = next_hour;
                minute = 0;
            }
            let Some(next_minute) = next_set_in(self.minutes, minute, 59) else {
                hour += 1;
                minute = 0;
                if hour > 23 {
                    hour = 0;
                    if day < dim {
                        day += 1;
                    } else if month == 12 {
                        year = year.checked_add(1)?;
                        month = 1;
                        day = 1;
                    } else {
                        month += 1;
                        day = 1;
                    }
                }
                continue;
            };
            let secs = day_idx
                .checked_mul(86_400)?
                .checked_add(i64::from(next_hour) * 3600)?
                .checked_add(i64::from(next_minute) * 60)?;
            let millis = secs.checked_mul(1000)?;
            let candidate = Time(millis);
            return (!candidate.is_far()).then_some(candidate);
        }
        None
    }

    /// Earliest minute slot strictly after `time` evaluated in `tz`.
    ///
    /// - Spring-forward nonexistent local wall times are skipped without fabricating launches.
    /// - Fall-back repeated local wall times match only the earlier occurrence so each logical
    ///   wall time fires at most once.
    #[must_use]
    pub fn next_slot_after_in_tz(&self, time: Time, tz: &TzRule) -> Option<Time> {
        if tz.is_utc() {
            return self.next_slot_after(time);
        }
        if self.minutes == 0
            || self.hours == 0
            || self.days == 0
            || self.months == 0
            || self.weekdays == 0
        {
            return None;
        }
        // Start scanning slightly before the earliest possible local representation so a
        // fall-back hour or negative offset never skips a valid future occurrence.
        let base_secs = time.secs().div_euclid(60) * 60;
        let local_start = base_secs.saturating_add(tz.offset_at_utc(base_secs));
        let mut scan_min = local_start.div_euclid(60);
        let start_year = civil_from_days(scan_min.div_euclid(1440)).0;
        let max_year = start_year.checked_add(MAX_SCAN_YEARS)?;

        loop {
            let day_idx_in = scan_min.div_euclid(1440);
            let min_of_day = scan_min.rem_euclid(1440) as u32;
            let (mut year, mut month, day) = civil_from_days(day_idx_in);
            let mut hour = min_of_day / 60;
            let mut minute = min_of_day % 60;

            if year > max_year {
                return None;
            }
            let Some(next_month) = next_set_in(u64::from(self.months), month, 12) else {
                year = year.checked_add(1)?;
                scan_min = days_from_civil(year, 1, 1).checked_mul(1440)?;
                continue;
            };
            if next_month != month {
                month = next_month;
                scan_min = days_from_civil(year, month, 1).checked_mul(1440)?;
                continue;
            }
            let dim = days_in_month(year, month);
            let mut found_day = None;
            for d in day..=dim {
                let di = days_from_civil(year, month, d);
                if self.day_matches(d, weekday_from_days(di)) {
                    found_day = Some((d, di));
                    break;
                }
            }
            let Some((chosen_day, day_idx)) = found_day else {
                if month == 12 {
                    year = year.checked_add(1)?;
                    month = 1;
                } else {
                    month += 1;
                }
                scan_min = days_from_civil(year, month, 1).checked_mul(1440)?;
                continue;
            };
            if chosen_day != day {
                hour = 0;
                minute = 0;
            }
            let Some(next_hour) = next_set_in(u64::from(self.hours), hour, 23) else {
                scan_min = (day_idx + 1).checked_mul(1440)?;
                continue;
            };
            if next_hour != hour {
                hour = next_hour;
                minute = 0;
            }
            let Some(next_minute) = next_set_in(self.minutes, minute, 59) else {
                let next_h = hour + 1;
                scan_min = day_idx
                    .checked_mul(1440)?
                    .checked_add(i64::from(next_h) * 60)?;
                continue;
            };
            let local_secs = day_idx
                .checked_mul(86_400)?
                .checked_add(i64::from(next_hour) * 3600)?
                .checked_add(i64::from(next_minute) * 60)?;
            if let Some(utc) = tz.resolve_local_first(local_secs)
                && utc > base_secs
            {
                let candidate = Time(utc.checked_mul(1000)?);
                return (!candidate.is_far()).then_some(candidate);
            }
            scan_min = day_idx
                .checked_mul(1440)?
                .checked_add(i64::from(next_hour) * 60)?
                .checked_add(i64::from(next_minute) + 1)?;
        }
    }

    const fn day_matches(&self, day: u32, weekday: u8) -> bool {
        let dom_match = (self.days & (1_u32 << day)) != 0;
        let dow_match = (self.weekdays & (1_u8 << weekday)) != 0;
        if self.dom_any || self.dow_any {
            dom_match && dow_match
        } else {
            dom_match || dow_match
        }
    }
}

fn next_set_in(mask: u64, from: u32, max: u32) -> Option<u32> {
    if from > max {
        return None;
    }
    let shifted = mask >> from;
    if shifted == 0 {
        return None;
    }
    let candidate = from + shifted.trailing_zeros();
    (candidate <= max).then_some(candidate)
}

fn parse_field(
    index: usize,
    text: &str,
    min: u32,
    max: u32,
    named: Option<fn(&str) -> Option<u32>>,
) -> Result<(u64, bool), ScheduleError> {
    let mut bits = 0_u64;
    let is_plain_star = text == "*";
    for item in text.split(',') {
        if item.is_empty() {
            return Err(ScheduleError::InvalidField {
                index,
                text: text.to_owned(),
            });
        }
        let (range_part, step) = match item.split_once('/') {
            Some((left, step_text)) => {
                if step_text.is_empty() || !step_text.bytes().all(|b| b.is_ascii_digit()) {
                    return Err(ScheduleError::InvalidStep {
                        index,
                        text: step_text.to_owned(),
                    });
                }
                let parsed = step_text
                    .parse::<u32>()
                    .map_err(|_| ScheduleError::InvalidStep {
                        index,
                        text: step_text.to_owned(),
                    })?;
                if parsed == 0 {
                    return Err(ScheduleError::InvalidStep {
                        index,
                        text: step_text.to_owned(),
                    });
                }
                (left, parsed)
            }
            None => (item, 1),
        };
        let (start, end) = if range_part == "*" {
            (min, max)
        } else if let Some((a, b)) = range_part.split_once('-') {
            let start = parse_value(index, a, min, max, named)?;
            let end = parse_value(index, b, min, max, named)?;
            if start > end {
                return Err(ScheduleError::ReversedRange { index, start, end });
            }
            (start, end)
        } else {
            let start = parse_value(index, range_part, min, max, named)?;
            let end = if item.contains('/') { max } else { start };
            (start, end)
        };
        let mut v = start;
        while v <= end {
            bits |= 1_u64 << v;
            let Some(next) = v.checked_add(step) else {
                break;
            };
            v = next;
        }
    }
    Ok((bits, is_plain_star))
}

fn parse_value(
    index: usize,
    text: &str,
    min: u32,
    max: u32,
    named: Option<fn(&str) -> Option<u32>>,
) -> Result<u32, ScheduleError> {
    if text.is_empty() {
        return Err(ScheduleError::InvalidField {
            index,
            text: text.to_owned(),
        });
    }
    if let Some(lookup) = named
        && let Some(value) = lookup(text)
    {
        return Ok(value);
    }
    if !text.bytes().all(|b| b.is_ascii_digit()) {
        return Err(ScheduleError::InvalidField {
            index,
            text: text.to_owned(),
        });
    }
    let value = text
        .parse::<u32>()
        .map_err(|_| ScheduleError::InvalidField {
            index,
            text: text.to_owned(),
        })?;
    if !(min..=max).contains(&value) {
        return Err(ScheduleError::OutOfRange {
            index,
            value,
            min,
            max,
        });
    }
    Ok(value)
}

fn parse_month_name(text: &str) -> Option<u32> {
    match text.to_ascii_lowercase().as_str() {
        "jan" => Some(1),
        "feb" => Some(2),
        "mar" => Some(3),
        "apr" => Some(4),
        "may" => Some(5),
        "jun" => Some(6),
        "jul" => Some(7),
        "aug" => Some(8),
        "sep" => Some(9),
        "oct" => Some(10),
        "nov" => Some(11),
        "dec" => Some(12),
        _ => None,
    }
}

fn parse_weekday_name(text: &str) -> Option<u32> {
    match text.to_ascii_lowercase().as_str() {
        "sun" => Some(0),
        "mon" => Some(1),
        "tue" => Some(2),
        "wed" => Some(3),
        "thu" => Some(4),
        "fri" => Some(5),
        "sat" => Some(6),
        _ => None,
    }
}

const fn is_leap_year(year: i64) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

const fn days_in_month(year: i64, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap_year(year) => 29,
        2 => 28,
        _ => 0,
    }
}

/// Howard Hinnant's civil-from-days conversion (days since 1970-01-01).
const fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    (y, m as u32, d as u32)
}

/// Howard Hinnant's days-from-civil conversion (days since 1970-01-01).
const fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400) as u64;
    let m = m as u64;
    let d = d as u64;
    let mp = if m > 2 { m - 3 } else { m + 9 };
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe as i64 - 719_468
}

/// Day of week (`0` = Sunday .. `6` = Saturday) for days since 1970-01-01 (Thursday).
const fn weekday_from_days(z: i64) -> u8 {
    (z + 4).rem_euclid(7) as u8
}

/// Reason a `CRON_TZ` timezone specification could not be parsed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TzError(pub String);

impl fmt::Display for TzError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "invalid CRON_TZ value: {}", self.0)
    }
}

impl std::error::Error for TzError {}

/// Transition rule (`Mm.w.d[/HH[:MM]]`) for POSIX DST evaluation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DstRule {
    /// Month (`1..=12`).
    pub month: u32,
    /// Week of month (`1..=5`, where `5` means last matching weekday).
    pub week: u32,
    /// Weekday (`0` = Sunday .. `6` = Saturday).
    pub weekday: u8,
    /// Local wall-clock transition seconds past midnight.
    pub secs_of_day: i64,
}

impl DstRule {
    fn parse(spec: &str) -> Result<Self, TzError> {
        let (date_part, time_part) = spec.split_once('/').map_or((spec, "2"), |(d, t)| (d, t));
        let rest = date_part
            .strip_prefix('M')
            .ok_or_else(|| TzError(format!("unsupported DST rule '{spec}' (expected Mm.w.d)")))?;
        let mut parts = rest.split('.');
        let month: u32 = parts
            .next()
            .and_then(|s| s.parse().ok())
            .filter(|m| (1..=12).contains(m))
            .ok_or_else(|| TzError(format!("invalid month in '{spec}'")))?;
        let week: u32 = parts
            .next()
            .and_then(|s| s.parse().ok())
            .filter(|w| (1..=5).contains(w))
            .ok_or_else(|| TzError(format!("invalid week in '{spec}'")))?;
        let weekday: u8 = parts
            .next()
            .and_then(|s| s.parse().ok())
            .filter(|d| *d <= 6)
            .ok_or_else(|| TzError(format!("invalid weekday in '{spec}'")))?;
        if parts.next().is_some() {
            return Err(TzError(format!("extra component in '{spec}'")));
        }
        let mut tp = time_part.split(':');
        let h: i64 = tp
            .next()
            .and_then(|s| s.parse().ok())
            .filter(|v| (0..=23).contains(v))
            .ok_or_else(|| TzError(format!("invalid transition hour in '{spec}'")))?;
        let m: i64 = match tp.next() {
            Some(s) => s
                .parse()
                .ok()
                .filter(|v| (0..=59).contains(v))
                .ok_or_else(|| TzError(format!("invalid transition minute in '{spec}'")))?,
            None => 0,
        };
        if tp.next().is_some() {
            return Err(TzError(format!("invalid transition time in '{spec}'")));
        }
        Ok(Self {
            month,
            week,
            weekday,
            secs_of_day: h * 3600 + m * 60,
        })
    }

    fn local_transition_secs(self, year: i64) -> i64 {
        let dim = days_in_month(year, self.month);
        let day = if self.week <= 4 {
            let mut first = 1_u32;
            for d in 1..=7 {
                if weekday_from_days(days_from_civil(year, self.month, d)) == self.weekday {
                    first = d;
                    break;
                }
            }
            first + (self.week - 1) * 7
        } else {
            let mut last = dim;
            for d in (dim.saturating_sub(6)..=dim).rev() {
                if weekday_from_days(days_from_civil(year, self.month, d)) == self.weekday {
                    last = d;
                    break;
                }
            }
            last
        };
        days_from_civil(year, self.month, day) * 86_400 + self.secs_of_day
    }
}

/// Zero-I/O timezone rule for `CRON_TZ` schedule evaluation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TzRule {
    /// Seconds to add to UTC to obtain standard local time (e.g., `-18_000` for EST).
    pub std_offset_secs: i64,
    /// Optional DST offset and transition rules (`(dst_offset_secs, start, end)`).
    pub dst: Option<(i64, DstRule, DstRule)>,
}

impl TzRule {
    /// Pure UTC rule.
    pub const UTC: Self = Self {
        std_offset_secs: 0,
        dst: None,
    };

    /// True if this rule is fixed UTC with no offset or DST.
    #[must_use]
    pub const fn is_utc(&self) -> bool {
        self.std_offset_secs == 0 && self.dst.is_none()
    }

    /// Parse an optional `CRON_TZ` name (`None` means UTC).
    ///
    /// # Errors
    ///
    /// Returns [`TzError`] if `name` is non-empty and cannot be parsed as a valid zone or POSIX TZ rule.
    pub fn parse_opt(name: Option<&str>) -> Result<Self, TzError> {
        match name.map(str::trim) {
            None | Some("") => Ok(Self::UTC),
            Some(s) => Self::parse(s),
        }
    }

    /// Parse a `CRON_TZ` zone name, common IANA alias, fixed `UTC±HH[:MM]`, or POSIX TZ string.
    ///
    /// # Errors
    ///
    /// Returns [`TzError`] if `raw` is not a recognized timezone alias, UTC offset, or POSIX TZ string.
    pub fn parse(raw: &str) -> Result<Self, TzError> {
        let s = raw.trim();
        let posix = match s {
            "UTC" | "Etc/UTC" | "GMT" | "Etc/GMT" | "Z" => return Ok(Self::UTC),
            "America/New_York" | "US/Eastern" => "EST5EDT,M3.2.0,M11.1.0",
            "America/Chicago" | "US/Central" => "CST6CDT,M3.2.0,M11.1.0",
            "America/Denver" | "US/Mountain" => "MST7MDT,M3.2.0,M11.1.0",
            "America/Los_Angeles" | "US/Pacific" => "PST8PDT,M3.2.0,M11.1.0",
            "Europe/London" => "GMT0BST,M3.5.0/1,M10.5.0",
            "Europe/Paris" | "Europe/Berlin" => "CET-1CEST,M3.5.0,M10.5.0/3",
            "Asia/Tokyo" => "JST-9",
            other => {
                if let Some(rest) = other
                    .strip_prefix("UTC")
                    .or_else(|| other.strip_prefix("GMT"))
                    && !rest.is_empty()
                {
                    let off = parse_iso_offset_secs(rest)?;
                    return Ok(Self {
                        std_offset_secs: off,
                        dst: None,
                    });
                }
                other
            }
        };
        parse_posix_tz(posix)
    }

    fn is_dst_utc(&self, utc_secs: i64) -> bool {
        let Some((dst_off, start, end)) = self.dst else {
            return false;
        };
        let year = civil_from_days(utc_secs.div_euclid(86_400)).0;
        let start_utc = start.local_transition_secs(year) - self.std_offset_secs;
        let end_utc = end.local_transition_secs(year) - dst_off;
        if start_utc < end_utc {
            utc_secs >= start_utc && utc_secs < end_utc
        } else {
            utc_secs >= start_utc || utc_secs < end_utc
        }
    }

    fn offset_at_utc(&self, utc_secs: i64) -> i64 {
        match self.dst {
            Some((dst_off, ..)) if self.is_dst_utc(utc_secs) => dst_off,
            _ => self.std_offset_secs,
        }
    }

    /// Resolve a local wall-clock instant to its **earliest** valid UTC second.
    /// Returns `None` for nonexistent spring-forward gap times.
    fn resolve_local_first(&self, local_secs: i64) -> Option<i64> {
        let u_std = local_secs.checked_sub(self.std_offset_secs)?;
        let Some((dst_off, ..)) = self.dst else {
            return Some(u_std);
        };
        let u_dst = local_secs.checked_sub(dst_off)?;
        let std_ok = !self.is_dst_utc(u_std);
        let dst_ok = self.is_dst_utc(u_dst);
        match (dst_ok, std_ok) {
            (true, true) => Some(u_dst.min(u_std)),
            (true, false) => Some(u_dst),
            (false, true) => Some(u_std),
            (false, false) => None,
        }
    }
}

fn parse_iso_offset_secs(s: &str) -> Result<i64, TzError> {
    let (sign, rest) = if let Some(r) = s.strip_prefix('+') {
        (1_i64, r)
    } else if let Some(r) = s.strip_prefix('-') {
        (-1_i64, r)
    } else {
        return Err(TzError(format!("expected +/- offset in '{s}'")));
    };
    let (h_s, m_s) = rest.split_once(':').unwrap_or((rest, "0"));
    let h: i64 = h_s
        .parse()
        .ok()
        .filter(|v| (0..=14).contains(v))
        .ok_or_else(|| TzError(format!("invalid offset hour in '{s}'")))?;
    let m: i64 = m_s
        .parse()
        .ok()
        .filter(|v| (0..=59).contains(v))
        .ok_or_else(|| TzError(format!("invalid offset minute in '{s}'")))?;
    Ok(sign * (h * 3600 + m * 60))
}

fn parse_posix_offset_secs(s: &str) -> Result<i64, TzError> {
    // POSIX signs are inverted relative to ISO-8601 (`EST5` => UTC-5).
    let (sign, rest) = if let Some(r) = s.strip_prefix('-') {
        (1_i64, r)
    } else if let Some(r) = s.strip_prefix('+') {
        (-1_i64, r)
    } else {
        (-1_i64, s)
    };
    let (h_s, m_s) = rest.split_once(':').unwrap_or((rest, "0"));
    let h: i64 = h_s
        .parse()
        .ok()
        .filter(|v| (0..=14).contains(v))
        .ok_or_else(|| TzError(format!("invalid POSIX offset in '{s}'")))?;
    let m: i64 = m_s
        .parse()
        .ok()
        .filter(|v| (0..=59).contains(v))
        .ok_or_else(|| TzError(format!("invalid POSIX offset minute in '{s}'")))?;
    Ok(sign * (h * 3600 + m * 60))
}

fn parse_posix_tz(s: &str) -> Result<TzRule, TzError> {
    let mut parts = s.split(',');
    let head = parts.next().unwrap_or("");
    let idx = head
        .find(|c: char| c.is_ascii_digit() || c == '+' || c == '-')
        .ok_or_else(|| TzError(format!("missing offset in '{s}'")))?;
    if idx < 3 {
        return Err(TzError(format!("invalid timezone abbreviation in '{s}'")));
    }
    let after_std = &head[idx..];
    let dst_idx = after_std.find(|c: char| c.is_ascii_alphabetic());
    let (std_off_s, dst_part) = match dst_idx {
        Some(i) => (&after_std[..i], Some(&after_std[i..])),
        None => (after_std, None),
    };
    let std_offset_secs = parse_posix_offset_secs(std_off_s)?;
    let Some(dst_part) = dst_part else {
        if parts.next().is_some() {
            return Err(TzError(format!("unexpected DST rules in '{s}'")));
        }
        return Ok(TzRule {
            std_offset_secs,
            dst: None,
        });
    };
    let dst_off_idx = dst_part.find(|c: char| c.is_ascii_digit() || c == '+' || c == '-');
    let dst_offset_secs = match dst_off_idx {
        Some(i) => parse_posix_offset_secs(&dst_part[i..])?,
        None => std_offset_secs + 3600,
    };
    let start_s = parts
        .next()
        .ok_or_else(|| TzError(format!("missing DST start rule in '{s}'")))?;
    let end_s = parts
        .next()
        .ok_or_else(|| TzError(format!("missing DST end rule in '{s}'")))?;
    if parts.next().is_some() {
        return Err(TzError(format!("unexpected extra DST rule in '{s}'")));
    }
    Ok(TzRule {
        std_offset_secs,
        dst: Some((
            dst_offset_secs,
            DstRule::parse(start_s)?,
            DstRule::parse(end_s)?,
        )),
    })
}

/// One validated recurring job entry inside a user's stored [`Crontab`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CrontabEntry {
    /// Parsed 5-field schedule.
    pub schedule: Schedule,
    /// Original command line text from the crontab.
    pub command: String,
    /// Job template submitted when the schedule fires.
    pub spec: Arc<JobSpec>,
    /// Most recent UTC slot that triggered a submission.
    pub last_slot: Option<Time>,
    /// Job id created by the most recent firing.
    pub last_job: Option<JobId>,
    /// Optional `CRON_TZ` zone name (`None` means UTC, added in Format 7).
    #[serde(
        default,
        deserialize_with = "crate::format::since_7",
        skip_serializing_if = "crate::format::before_7"
    )]
    pub tz: Option<String>,
}

/// A user's installed crontab stored in controller state.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Crontab {
    /// Owner user id.
    pub uid: u32,
    /// Original crontab text as uploaded.
    pub raw: Vec<u8>,
    /// Parsed recurring entries.
    pub entries: Vec<CrontabEntry>,
    /// When the crontab was last installed or replaced.
    pub updated_at: Time,
}

/// One parsed entry carried inside a [`CrontabUpload`] request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CrontabEntryUpload {
    /// Parsed 5-field schedule.
    pub schedule: Schedule,
    /// Original command line text from the crontab.
    pub command: String,
    /// Job template to submit when the schedule fires.
    pub spec: JobSpec,
    /// Optional `CRON_TZ` zone name (`None` means UTC, added in Format 7).
    #[serde(
        default,
        deserialize_with = "crate::format::since_7",
        skip_serializing_if = "crate::format::before_7"
    )]
    pub tz: Option<String>,
}

/// Client request payload to install or replace a user's crontab.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CrontabUpload {
    /// Target user id (`None` means the caller; operators may name another user).
    pub uid: Option<u32>,
    /// Raw crontab text preserved for `scrontab -l`.
    pub raw: Vec<u8>,
    /// Pre-parsed recurring entries to execute.
    pub entries: Vec<CrontabEntryUpload>,
}

/// Replayable journal change for crontabs.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ScronChange {
    /// Install or replace the crontab for `uid`.
    Installed {
        /// Owner user id.
        uid: u32,
        /// Full crontab record.
        crontab: Box<Crontab>,
    },
    /// Remove any installed crontab for `uid`.
    Removed {
        /// Owner user id.
        uid: u32,
    },
    /// Record that entry `entry` fired for UTC `slot` producing `job`.
    Fired {
        /// Owner user id.
        uid: u32,
        /// Zero-based index into `Crontab::entries`.
        entry: u32,
        /// Scheduled UTC slot time.
        slot: Time,
        /// Submitted job id.
        job: JobId,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    fn utc(year: i64, month: u32, day: u32, hour: u32, minute: u32) -> Time {
        let secs = days_from_civil(year, month, day) * 86_400
            + i64::from(hour) * 3600
            + i64::from(minute) * 60;
        Time::from_secs(secs)
    }

    #[test]
    fn parse_wildcards_ranges_steps_and_names() -> Result<(), ScheduleError> {
        let s = Schedule::parse("*/15 9-17/2 1,15 JAN,DEC MON-FRI")?;
        assert!(s.matches(utc(2026, 1, 15, 9, 0)));
        assert!(s.matches(utc(2026, 1, 15, 11, 45)));
        assert!(!s.matches(utc(2026, 1, 15, 10, 0)));
        assert!(!s.matches(utc(2026, 2, 15, 9, 0)));
        assert!(!s.dom_any && !s.dow_any);
        // Both dom and dow are restricted, so Friday Jan 2 matches via dow even though day != 1,15.
        assert!(s.matches(utc(2026, 1, 2, 9, 0)));
        // Saturday Jan 3 matches neither.
        assert!(!s.matches(utc(2026, 1, 3, 9, 0)));
        Ok(())
    }

    #[test]
    fn sunday_accepts_zero_and_seven() -> Result<(), ScheduleError> {
        let a = Schedule::parse("0 12 * * 0")?;
        let b = Schedule::parse("0 12 * * 7")?;
        let c = Schedule::parse("0 12 * * sun")?;
        let d = Schedule::parse("0 12 * * 5-7")?;
        assert_eq!(a, b);
        assert_eq!(a, c);
        assert_eq!(d.weekdays, (1 << 5) | (1 << 6) | 1);
        // 2026-01-04 is Sunday.
        assert!(a.matches(utc(2026, 1, 4, 12, 0)));
        assert!(!a.matches(utc(2026, 1, 5, 12, 0)));
        Ok(())
    }

    #[test]
    fn next_slot_rolls_over_month_year_and_leap_day() -> Result<(), ScheduleError> {
        let every_5 = Schedule::parse("*/5 * * * *")?;
        assert_eq!(
            every_5.next_slot_after(Time::from_secs(60 * 5)),
            Some(Time::from_secs(60 * 10))
        );
        assert_eq!(
            every_5.next_slot_after(Time::from_secs(60 * 5 + 30)),
            Some(Time::from_secs(60 * 10))
        );
        let leap = Schedule::parse("30 23 29 2 *")?;
        assert_eq!(
            leap.next_slot_after(utc(2024, 2, 29, 23, 30)),
            Some(utc(2028, 2, 29, 23, 30))
        );
        let yearly = Schedule::parse("@yearly")?;
        assert_eq!(
            yearly.next_slot_after(utc(2026, 12, 31, 23, 59)),
            Some(utc(2027, 1, 1, 0, 0))
        );
        Ok(())
    }

    #[test]
    fn rejects_invalid_schedules() {
        for bad in [
            "",
            "   ",
            "* * * *",
            "* * * * * *",
            "60 * * * *",
            "* 24 * * *",
            "* * 0 * *",
            "* * 32 * *",
            "* * * 0 *",
            "* * * 13 *",
            "* * * * 8",
            "*/0 * * * *",
            "5-2 * * * *",
            "1,,2 * * * *",
            "foo * * * *",
        ] {
            assert!(Schedule::parse(bad).is_err(), "expected error for '{bad}'");
        }
    }

    #[test]
    fn crontab_change_round_trips() -> Result<(), ScheduleError> {
        let schedule = Schedule::parse("@daily")?;
        let change = ScronChange::Installed {
            uid: 1000,
            crontab: Box::new(Crontab {
                uid: 1000,
                raw: b"@daily echo hi\n".to_vec(),
                entries: vec![CrontabEntry {
                    schedule,
                    command: "echo hi".to_owned(),
                    spec: Arc::new(JobSpec::default()),
                    last_slot: None,
                    last_job: None,
                    tz: None,
                }],
                updated_at: Time::from_secs(100),
            }),
        };
        let bytes = postcard::to_stdvec(&change);
        assert!(bytes.is_ok());
        if let Ok(bytes) = bytes {
            let decoded = postcard::from_bytes::<ScronChange>(&bytes);
            assert_eq!(decoded.ok(), Some(change));
        }
        Ok(())
    }

    #[test]
    fn cron_tz_handles_dst_spring_forward_and_fall_back() -> Result<(), Box<dyn std::error::Error>>
    {
        let ny = TzRule::parse("America/New_York")?;
        // Spring-forward: 2026-03-08 02:30 does not exist in New York (EST -> EDT at 07:00Z).
        let gap_sched = Schedule::parse("30 2 * * *")?;
        let before_gap = utc(2026, 3, 8, 6, 0); // 01:00 EST
        assert_eq!(
            gap_sched.next_slot_after_in_tz(before_gap, &ny),
            Some(utc(2026, 3, 9, 6, 30)) // 2026-03-09 02:30 EDT (skips nonexistent Mar 8!)
        );
        // 03:00 EDT exists right after the jump at 07:00Z.
        let three_am = Schedule::parse("0 3 * * *")?;
        assert_eq!(
            three_am.next_slot_after_in_tz(before_gap, &ny),
            Some(utc(2026, 3, 8, 7, 0))
        );

        // Fall-back: 2026-11-01 01:30 occurs twice (05:30Z EDT and 06:30Z EST).
        // It must fire ONCE at 05:30Z, and the next occurrence after 05:30Z is Nov 2 06:30Z.
        let fb_sched = Schedule::parse("30 1 * * *")?;
        let before_fb = utc(2026, 11, 1, 4, 0); // 00:00 EDT
        let first = fb_sched.next_slot_after_in_tz(before_fb, &ny);
        assert_eq!(first, Some(utc(2026, 11, 1, 5, 30)));
        assert_eq!(
            fb_sched.next_slot_after_in_tz(utc(2026, 11, 1, 5, 30), &ny),
            Some(utc(2026, 11, 2, 6, 30))
        );
        assert_eq!(
            fb_sched.next_slot_after_in_tz(utc(2026, 11, 1, 5, 45), &ny),
            Some(utc(2026, 11, 2, 6, 30))
        );

        // Invalid timezone fails closed.
        assert!(TzRule::parse("Mars/Olympus").is_err());
        Ok(())
    }
}
