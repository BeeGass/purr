//! Conversion between Unix time and local calendar time.

use std::mem::MaybeUninit;

/// A local calendar time.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Local {
    /// For example 2026.
    pub year: i32,
    /// 1 to 12. Other values are carried over by [`unix`], as are all fields below.
    pub month: i32,
    /// 1 to 31.
    pub day: i32,
    /// 0 to 23.
    pub hour: i32,
    /// 0 to 59.
    pub minute: i32,
    /// 0 to 60.
    pub second: i32,
    /// 0 is Sunday. Ignored by [`unix`].
    pub weekday: i32,
}

/// A UTC certificate expiry date, using a four-digit year.
#[must_use]
pub fn utc_date(secs: i64) -> Option<String> {
    let mut tm = MaybeUninit::<libc::tm>::zeroed();
    // SAFETY: the input and output pointers are valid for the duration of the call.
    let made = unsafe { libc::gmtime_r(&raw const secs, tm.as_mut_ptr()) };
    if made.is_null() {
        return None;
    }
    // SAFETY: a non-null return indicates that gmtime_r filled the whole value.
    let t = unsafe { tm.assume_init() };
    Some(format!(
        "{:04}{:02}{:02}{:02}{:02}{:02}Z",
        t.tm_year + 1900,
        t.tm_mon + 1,
        t.tm_mday,
        t.tm_hour,
        t.tm_min,
        t.tm_sec
    ))
}

/// Local time at a Unix time in seconds.
#[must_use]
pub fn local(secs: i64) -> Local {
    let mut tm = MaybeUninit::<libc::tm>::zeroed();
    // SAFETY: both pointers are valid. If the year is out of range nothing is written.
    unsafe { libc::localtime_r(&raw const secs, tm.as_mut_ptr()) };
    // SAFETY: initialised to zeros above, and only written to since.
    let tm = unsafe { tm.assume_init() };
    Local {
        year: tm.tm_year + 1900,
        month: tm.tm_mon + 1,
        day: tm.tm_mday,
        hour: tm.tm_hour,
        minute: tm.tm_min,
        second: tm.tm_sec,
        weekday: tm.tm_wday,
    }
}

/// Unix time of a local calendar time. Fields out of range are carried over, so the day after
/// the 31st of January may be written as the 32nd.
#[must_use]
pub fn unix(t: &Local) -> Option<i64> {
    // SAFETY: all-zero is a valid `tm`.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    tm.tm_year = t.year - 1900;
    tm.tm_mon = t.month - 1;
    tm.tm_mday = t.day;
    tm.tm_hour = t.hour;
    tm.tm_min = t.minute;
    tm.tm_sec = t.second;
    tm.tm_isdst = -1;
    tm.tm_wday = -1;
    // SAFETY: `tm` is valid for reading and writing.
    let secs = unsafe { libc::mktime(&raw mut tm) };
    // -1 is also a valid time; only the untouched weekday tells an error apart.
    (secs != -1 || tm.tm_wday != -1).then_some(secs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conversions_undo_each_other_and_carry() {
        for secs in [0, 1_798_254_805, 1_720_094_400] {
            assert_eq!(unix(&local(secs)), Some(secs));
        }
        let new_year = Local {
            year: 2026,
            month: 12,
            day: 32,
            ..Local::default()
        };
        let next = local(unix(&new_year).unwrap());
        assert_eq!((next.year, next.month, next.day), (2027, 1, 1));
    }
}
