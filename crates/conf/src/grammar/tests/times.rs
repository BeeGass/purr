//! Durations and instants.

use super::*;

#[test]
fn durations() {
    let mins = |s: &str| duration(s).unwrap().secs() / 60;
    assert_eq!(mins("10"), 10);
    assert_eq!(mins("10:30"), 11, "seconds round up");
    assert_eq!(mins("1:00:00"), 60);
    assert_eq!(mins("0:00:01"), 1);
    assert_eq!(mins("1-0"), 1440);
    assert_eq!(mins("1-2:30"), 1440 + 150);
    assert_eq!(mins("2-00:00:01"), 2 * 1440 + 1);
    assert_eq!(mins(" 90 "), 90);
    assert_eq!(mins("2h30m"), 150);
    assert_eq!(mins("1d12h"), 36 * 60);
    assert_eq!(mins("1.5h"), 90);
    assert_eq!(mins(".5h"), 30);
    assert_eq!(mins("1week2days3h"), 9 * 1440 + 180);
    assert_eq!(mins("0.001h56.4s"), 1);
    assert_eq!(mins("0.001h56.400001s"), 2);
    assert_eq!(seconds("0.000001d0.000001h0.000001m.9s"), Some(1));
    assert_eq!(seconds("18446744073709551615.0s"), Some(u64::MAX));
    assert_eq!(seconds("18446744073709551615.1s"), None);
    assert_eq!(minute_count("0s"), Some(0));
    assert_eq!(minute_count("unlimited"), None);
    assert_eq!(mins("90s"), 2);
    assert_eq!(mins("1D"), 1440);
    for unlimited in ["0", "00:00:00", "-1", "UNLIMITED", "infinite"] {
        assert_eq!(duration(unlimited), Ok(Span::UNLIMITED), "{unlimited}");
    }
    let wrong = [
        "",
        "a",
        "1:",
        ":1",
        "1-",
        "-5",
        "1-2-3",
        "1:2:3:4",
        "1-2:3:4:5",
        "1.5",
        "h",
        "1.h",
        "1h30",
        "30m1h",
        "1h1h",
        "1w2weeks",
        "1h-5m",
        "+5",
        "99999999999999999999",
        "5000000000",
    ];
    for s in wrong {
        assert!(duration(s).is_err(), "{s}");
    }
}

/// What `sacct -S` makes of these, observed on 2026-12-25 at 23:12.
#[test]
fn instants_in_the_past() {
    let day = |m, d| local_time(2026, m, d, 0, 0, 0);
    let at = |h, m, s| local_time(2026, 12, 25, h, m, s);
    let dec1 = local_time(2026, 12, 1, 10, 0, 0);
    let good = [
        ("now", now()),
        ("NOW", now()),
        ("now+1second", now() + Span::from_secs(1)),
        ("now+90", now() + Span::from_secs(90)),
        ("now+5minutes", now() + Span::from_mins(5)),
        ("now+1 hour", now() + Span::from_mins(60)),
        ("now + 1hour", now() + Span::from_mins(60)),
        ("NOW+1HOUR", now() + Span::from_mins(60)),
        ("now-1day", now() - Span::from_mins(1440)),
        ("now+1weeks", now() + Span::from_mins(7 * 1440)),
        // These Slurm does not take.
        ("now+1m", now() + Span::from_mins(1)),
        ("now+2h30m", now() + Span::from_mins(150)),
        ("now + 1.5h", now() + Span::from_mins(90)),
        ("now+1.5hour", now() + Span::from_mins(90)),
        ("now-7d", now() - Span::from_mins(7 * 1440)),
        ("now-0", now()),
        ("today", day(12, 25)),
        ("tomorrow", day(12, 26)),
        ("midnight", day(12, 25)),
        ("noon", at(12, 0, 0)),
        ("elevenses", at(11, 0, 0)),
        ("fika", at(15, 0, 0)),
        ("teatime", at(16, 0, 0)),
        ("23:59", at(23, 59, 0)),
        ("16:00:30", at(16, 0, 30)),
        ("4:00PM", at(16, 0, 0)),
        ("4:00 pm", at(16, 0, 0)),
        ("4:00AM", at(4, 0, 0)),
        ("12:00AM", day(12, 25)),
        ("12:00PM", at(12, 0, 0)),
        ("12:30AM", at(0, 30, 0)),
        ("0:00PM", at(12, 0, 0)),
        ("1201", day(12, 1)),
        ("1226", day(12, 26)),
        ("010127", local_time(2027, 1, 1, 0, 0, 0)),
        ("12/31", day(12, 31)),
        ("1/1", day(1, 1)),
        ("1/1/27", local_time(2027, 1, 1, 0, 0, 0)),
        ("12.01", day(12, 1)),
        ("2026-12-01", day(12, 1)),
        ("2026-12-1", day(12, 1)),
        ("2026-02-30", day(3, 2)),
        ("today 10:00", at(10, 0, 0)),
        ("10:00 tomorrow", local_time(2026, 12, 26, 10, 0, 0)),
        ("10:00 12/01", dec1),
        ("12/01-10:00", dec1),
        ("1201T10:00", dec1),
        ("12/01/26 10:00", dec1),
        ("2026-12-01T10:00:00", dec1),
        ("2026-12-01  10:00", dec1),
        ("2026-12-01-10:00", dec1),
        ("noon tomorrow", local_time(2026, 12, 26, 12, 0, 0)),
        ("today 10:00 11:00", at(11, 0, 0)),
        ("2026-12-01 2026-12-02", day(12, 2)),
        ("today tomorrow", day(12, 26)),
        ("uts1790000000", Time::from_secs(1_790_000_000)),
        ("uts 1790000000", Time::from_secs(1_790_000_000)),
        ("UTS1000000", Time::from_secs(1_000_000)),
    ];
    for (s, want) in good {
        assert_eq!(instant(s, now(), true), Ok(want), "{s}");
    }
}

#[test]
fn rejected_instants() {
    let wrong = [
        "",
        "4PM",
        "4 PM",
        "16:00PM",
        "13:00PM",
        "25:00",
        "24:00",
        "23:60",
        "23:00:60",
        "9:5",
        "09:05:7",
        "12/32",
        "13/45",
        "2026-13-01",
        "12/01/2026",
        "2026/12/01",
        "26-12-01",
        "12",
        "1200",
        "now+1min",
        "now+30m1h",
        "now+1hr",
        "now+1sec",
        "now+",
        "now-",
        "now+1.5hour2h",
        "now+1hour30",
        "now+hour",
        "today+1hour",
        "noon+1hour",
        "tomorrow 4pm",
        "garbage",
        "yesterday",
        "nowtomorrow",
        "uts1000",
        "uts999999",
        "now,",
        "12:00,12/01",
        "2026-12-01_10:00",
        "2026-12-01T10:00Z",
        "next week",
        "12:00:00.5",
        "00:00:00:00",
        "2026-12-01T10",
        "2026-12-01T24:00",
        "now 10:00",
        "10:00-",
        "-1",
    ];
    for s in wrong {
        for past in [false, true] {
            assert!(instant(s, now(), past).is_err(), "{s}");
        }
    }
    let message = instant("12/32", now(), false).unwrap_err().0;
    assert_eq!(message, "Invalid time specification (pos=3): 12/32");
}

/// For `--begin` an instant that has gone by is moved to the next time it comes round.
#[test]
fn instants_in_the_future() {
    let on = |y, mo, d, h, mi| local_time(y, mo, d, h, mi, 0);
    let good = [
        ("23:30", on(2026, 12, 25, 23, 30)),
        ("16:00", on(2026, 12, 26, 16, 0)),
        ("midnight", on(2026, 12, 26, 0, 0)),
        ("noon tomorrow", on(2026, 12, 26, 12, 0)),
        ("noon today", on(2026, 12, 25, 12, 0)),
        ("today", on(2026, 12, 25, 0, 0)),
        ("12/31", on(2026, 12, 31, 0, 0)),
        ("12/01", on(2027, 12, 1, 0, 0)),
        ("1/1", on(2027, 1, 1, 0, 0)),
        ("12/25", on(2027, 12, 25, 0, 0)),
        ("12/25 23:30", on(2026, 12, 25, 23, 30)),
        ("2026-01-01", on(2026, 1, 1, 0, 0)),
        ("now+1hour", now() + Span::from_mins(60)),
    ];
    for (s, want) in good {
        assert_eq!(instant(s, now(), false), Ok(want), "{s}");
    }
}

#[test]
fn absurd_instants_saturate() {
    let far = instant("now+999999999999999999weeks", now(), false).unwrap();
    assert!(far.is_far());
    let early = instant("now-999999999999999999weeks", now(), true).unwrap();
    assert_eq!(early, Time(0));
    assert!(
        instant("uts999999999999999999", now(), false)
            .unwrap()
            .is_far()
    );
}

/// Compares with the installed `sacct`, which only reads. Its error for a start after the
/// end prints the instant it understood.
#[test]
#[ignore = "queries the Slurm installed on this machine; run by hand"]
fn instants_as_the_installed_sacct_reads_them() {
    let ask = |spec: &str| {
        let mut sacct = std::process::Command::new("sacct");
        for (name, _) in std::env::vars().filter(|(k, _)| k.starts_with("SLURM_")) {
            sacct.env_remove(name);
        }
        let args = ["-S", spec, "-E", "uts1000001", "-n", "-X", "-j", "1"];
        let out = sacct.args(args).output().ok()?;
        let text = String::from_utf8_lossy(&out.stderr).into_owned();
        let start = text.split_once("Start time (").map(|(_, rest)| rest);
        Some(start.map(|rest| rest[..19].to_owned()).ok_or(text))
    };
    let specs = [
        "now",
        "now+90",
        "now-1day",
        "today",
        "tomorrow",
        "midnight",
        "noon",
        "elevenses",
        "fika",
        "teatime",
        "00:00",
        "23:59",
        "4:00PM",
        "12:00AM",
        "12:00PM",
        "0:00PM",
        "1201",
        "1227",
        "010127",
        "12/31",
        "1/1",
        "1/1/27",
        "12.01",
        "2026-12-26",
        "2026-02-30",
        "10:00 12/01",
        "12/01-10:00",
        "1201T10:00",
        "today 4:00PM",
        "noon tomorrow",
        "now + 1hour",
        "uts1790000000",
        "today 10:00 11:00",
        "today tomorrow",
        "4PM",
        "16:00PM",
        "25:00",
        "24:00",
        "9:5",
        "12/32",
        "12/01/2026",
        "2026/12/01",
        "26-12-01",
        "1200",
        "now+1min",
        "now+",
        "today+1hour",
        "tomorrow 4pm",
        "garbage",
        "yesterday",
        "nowtomorrow",
        "uts1000",
        "2026-12-01T10",
        "12:00:00.5",
    ];
    for spec in specs {
        let Some(theirs) = ask(spec) else {
            return; // No Slurm here.
        };
        let clock = Time(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis() as i64,
        );
        let ours = instant(spec, clock, true);
        match (theirs, ours) {
            (Ok(theirs), Ok(ours)) => {
                let t = localtime::local(ours.secs());
                let near = |d: i64| {
                    let u = localtime::local(ours.secs() + d);
                    format!(
                        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}",
                        u.year, u.month, u.day, u.hour, u.minute, u.second
                    ) == theirs
                };
                assert!(
                    (-5..=5).any(near),
                    "{spec}: sacct says {theirs}, we say {t:?}"
                );
            }
            (Err(_), Err(_)) => {}
            (theirs, ours) => panic!("{spec}: sacct says {theirs:?}, we say {ours:?}"),
        }
    }
}
