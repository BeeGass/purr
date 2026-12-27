use super::*;

#[test]
fn periods_begin_at_local_midnight() {
    let at = |year, month, day, hour| {
        let t = Local {
            year,
            month,
            day,
            hour,
            ..Local::default()
        };
        Time::from_secs(localtime::unix(&t).unwrap())
    };
    // A Thursday.
    let now = at(2026, 12, 31, 13);
    let check = |period, start, next| assert_eq!(bounds(period, now), Some((start, next)));
    check(ResetPeriod::Daily, at(2026, 12, 31, 0), at(2027, 1, 1, 0));
    check(ResetPeriod::Weekly, at(2026, 12, 27, 0), at(2027, 1, 3, 0));
    check(ResetPeriod::Monthly, at(2026, 12, 1, 0), at(2027, 1, 1, 0));
    check(
        ResetPeriod::Quarterly,
        at(2026, 10, 1, 0),
        at(2027, 1, 1, 0),
    );
    check(ResetPeriod::Yearly, at(2026, 1, 1, 0), at(2027, 1, 1, 0));
    assert_eq!(bounds(ResetPeriod::Now, now), None);
}
