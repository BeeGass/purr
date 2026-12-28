//! Tests of how durations, sizes, instants and node lists are written.

use super::*;
use proptest::prelude::*;

#[test]
fn durations_take_the_three_forms() {
    let cases = [
        (0, "0:00", "00:00:00"),
        (480, "8:00", "00:08:00"),
        (2465, "41:05", "00:41:05"),
        (18_000, "5:00:00", "05:00:00"),
        (259_200, "3-00:00:00", "3-00:00:00"),
        (90_061, "1-01:01:01", "1-01:01:01"),
    ];
    for (secs, short, long) in cases {
        assert_eq!(short_duration(secs), short);
        assert_eq!(long_duration(secs), long);
    }
    assert_eq!(cpu_time(0), "00:00:00");
    assert_eq!(cpu_time(56_216_000), "00:56.216");
    assert_eq!(cpu_time(61_000_000), "00:01:01");
    assert_eq!(cpu_time(3_600_500_000), "01:00:00");
    assert_eq!(short_limit(Span::UNLIMITED), "UNLIMITED");
}

#[test]
fn control_characters_are_replaced_one_for_one() {
    assert!(
        matches!(safe("plain text"), Cow::Borrowed(_)),
        "no copy made"
    );
    let escape = "clear\x1b[2Jtitle\x1b]0;hi\x07done";
    let cleaned = safe(escape);
    assert!(!cleaned.contains(['\x1b', '\x07']));
    assert_eq!(
        cleaned.chars().count(),
        escape.chars().count(),
        "widths still line up"
    );
    assert_eq!(safe("a\nb\tc"), "a?b?c");
    assert_eq!(safe_lines("a\n\tb \x1b]0;x\x07\r"), "a\n\tb ?]0;x??");
}

#[test]
fn sizes_move_up_only_without_loss() {
    assert_eq!(mem(0), "0");
    assert_eq!(mem(8192), "8G");
    assert_eq!(mem(1536), "1.50G");
    assert_eq!(mem(1537), "1537M");
    assert_eq!(mem(49_152), "48G");
    assert_eq!(mem(512), "512M");
    assert_eq!(scaled(1840, 1), "1840K");
    assert_eq!(scaled(1_572_864, 2), "1.50T");
    assert_eq!(in_unit(8192, 2, 1), "8388608K");
    assert_eq!(in_unit(8192, 2, 2), "8192M");
    assert_eq!(in_unit(1537, 2, 3), "1.50G");
    assert_eq!(unit("g"), Some(3));
    assert_eq!(unit("GiB"), Some(3));
    assert_eq!(unit("tb"), Some(4));
    assert_eq!(unit("Q"), None);
}

#[test]
fn instants_follow_the_time_format() {
    // Local time decides the digits, so compare with what the parts say.
    let t = Time::from_secs(1_798_258_455);
    let l = localtime::local(t.secs());
    let standard = TimeStyle::Standard.show(t, t);
    assert_eq!(standard.len(), 19);
    assert!(standard.starts_with(&format!("{}-{:02}-", l.year, l.month)));
    let custom = TimeStyle::parse("%F %T %%x").map(|s| s.show(t, t));
    assert_eq!(custom, Some(format!("{} %x", standard.replace('T', " "))));
    assert_eq!(TimeStyle::parse("iso"), None);
    let relative = |ahead: i64| TimeStyle::Relative.show(t + Span::from_secs(ahead), t);
    assert_eq!(relative(0).len(), 8);
    assert!(relative(86_400).starts_with("Tomorr "));
    assert!(relative(-86_400).starts_with("Ystday "));
    assert_eq!(relative(3 * 86_400).len(), 9);
    assert!(relative(800 * 86_400).ends_with(char::is_numeric));
    assert_eq!(date_banner(t).len(), 24);
}

#[test]
fn civil_days_count_from_the_epoch() {
    assert_eq!(civil_day(1970, 1, 1), 0);
    assert_eq!(civil_day(2000, 3, 1), 11_017);
    assert_eq!(civil_day(2026, 12, 25), 20_812);
}

#[test]
fn host_lists_keep_or_sort_order_as_scontrol_does() {
    let keep = |l: &str| ranges_in_order(&l.split(',').collect::<Vec<_>>());
    assert_eq!(keep("b2,a1,a10,a2"), "b2,a[1,10,2]");
    assert_eq!(keep("a1,a1,a2"), "a[1,1-2]");
    assert_eq!(keep("a2,a3,a1"), "a[2-3,1]");
    assert_eq!(keep("n07,n08,n9,n10"), "n[07-08,9-10]");
    assert_eq!(keep("n08,n09,n10"), "n[08-10]");
    assert_eq!(keep("x1y,x2y"), "x1y,x2y");
    assert_eq!(keep("n1,m1,n2"), "n1,m1,n2");
    assert_eq!(node_list(&["n5", "n1", "n2"]), "n[1-2,5]");
    assert_eq!(node_list(&["n10", "n9", "n8", "a"]), "a,n[8-10]");
    assert_eq!(node_list::<&str>(&[]), "");
}

#[test]
fn task_sets_use_strides_and_are_bounded() {
    assert_eq!(task_set(&[0, 1, 2, 3, 7, 9, 10], None, 0), "0-3,7,9-10");
    assert_eq!(task_set(&[0, 2, 4, 6, 8, 10], None, 0), "0-10:2");
    assert_eq!(task_set(&[0, 2, 4, 6, 8], None, 0), "0,2,4,6,8");
    assert_eq!(task_set(&[5], Some(2), 63), "5%2");
    let many: Vec<u32> = (0..200).map(|i| i * i).collect();
    let text = task_set(&many, None, 63);
    assert_eq!((text.len(), &text[60..]), (63, "..."));
}

proptest! {
    /// Expanding a compressed list gives back the names in the same order.
    #[test]
    fn compressing_in_order_loses_nothing(
        names in proptest::collection::vec("(n|gpu|r1c)(0?[0-9]{1,2})?", 1..20)
    ) {
        let back = purr_core::hostlist::expand(&ranges_in_order(&names));
        prop_assert_eq!(back, Some(names));
    }
}
