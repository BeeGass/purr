use std::sync::Arc;

use purr_core::view::accounting::{Held, Sizes};

use super::*;

fn words(line: &str) -> Vec<String> {
    line.split_whitespace().map(str::to_owned).collect()
}

fn view() -> ReportView {
    let held = |account: &str, uid, cpu, mem| Held {
        account: account.into(),
        uid,
        seconds: vec![cpu, mem],
    };
    ReportView {
        cluster: "lab".into(),
        start: Time::from_secs(0),
        end: Time::from_secs(3600),
        tres: vec!["cpu".into(), "mem".into()],
        configured: vec![4, 1000],
        held: vec![held("physics", 0, 7200, 100), held("", 0, 600, 0)],
        sizes: vec![Sizes {
            account: "physics".into(),
            class: 0,
            jobs: 3,
            cpu_seconds: 7200,
        }],
        reservations: Vec::new(),
        down: Vec::new(),
        plnd_down: Vec::new(),
        planned: Vec::new(),
    }
}

fn rendered(line: &str) -> String {
    let mut asked = parse(words(line), Time::from_secs(10_000)).unwrap();
    if asked.tres.is_empty() {
        asked.tres = vec!["cpu".into()];
    }
    let tres = asked.tres.clone();
    let accounts = purr_core::view::accounting::AccountsView {
        accounts: Arc::default(),
        ..Default::default()
    };
    reports::render(&asked, &view(), &accounts, &tres).unwrap()
}

#[test]
fn amounts_are_written_in_the_unit_asked_for() {
    assert_eq!(Unit::Minutes.show(90, 0), "2");
    assert_eq!(Unit::Hours.show(5400, 0), "2");
    assert_eq!(Unit::Percent.show(1, 3), "33.33%");
    assert_eq!(Unit::SecPer.show(50, 200), "50(25.00%)");
    assert_eq!(Unit::named("secp"), Some(Unit::SecPer));
}

#[test]
fn reports_are_named_by_beginnings_of_their_words() {
    assert_eq!(report("cluster", "UserUtil"), Some(Report::UserByAccount));
    assert_eq!(report("clu", "ut"), Some(Report::Utilization));
    assert_eq!(report("res", "u"), Some(Report::Reservations));
    assert_eq!(report("cluster", ""), None);
    assert_eq!(report("job", "nothing"), None);
}

#[test]
fn utilization_adds_up_what_was_held() {
    let out = rendered("-n -P cluster utilization");
    // Four CPUs for an hour, of which 7800 seconds were held.
    assert_eq!(out, "lab|130|0|0|110|0|240\n");
    let out = rendered("-P -t percent cluster utilization");
    assert!(
        out.contains("Usage reported in Percentage of Total"),
        "{out}"
    );
    assert!(
        out.ends_with("lab|54.17%|0.00%|0.00%|45.83%|0.00%|100.00%\n"),
        "{out}"
    );
}

#[test]
fn utilization_renders_down_plnd_down_planned_and_conserves_reported() {
    let custom = ReportView {
        cluster: "lab".into(),
        start: Time::from_secs(0),
        end: Time::from_secs(3600),
        tres: vec!["cpu".into(), "mem".into()],
        configured: vec![4, 1000],
        held: vec![Held {
            account: "physics".into(),
            uid: 0,
            seconds: vec![3600, 900_000],
        }],
        sizes: Vec::new(),
        reservations: Vec::new(),
        down: vec![1800, 600_000],
        plnd_down: vec![3000, 1_200_000],
        planned: vec![2400, 300_000],
    };
    let accounts = purr_core::view::accounting::AccountsView {
        accounts: Arc::default(),
        ..Default::default()
    };
    let run = |line: &str| {
        let mut asked = parse(words(line), Time::from_secs(10_000)).unwrap();
        if asked.tres.is_empty() {
            asked.tres = vec!["cpu".into()];
        }
        let tres = asked.tres.clone();
        reports::render(&asked, &custom, &accounts, &tres).unwrap()
    };
    // 4 CPUs * 60 min = 240 min: 60 alloc + 30 down + 50 plnd_down + 60 idle + 40 planned = 240.
    assert_eq!(run("-n -P cluster utilization"), "lab|60|30|50|60|40|240\n");
    assert_eq!(
        run("-n -P -t percent cluster utilization"),
        "lab|25.00%|12.50%|20.83%|25.00%|16.67%|100.00%\n"
    );
    // Multi-TRES seconds check: mem reported = 3_600_000; 900k + 600k + 1.2M + 600k + 300k = 3.6M.
    assert_eq!(
        run("-n -P -t sec -T cpu,mem cluster utilization"),
        "lab|cpu|3600|1800|3000|3600|2400|14400\nlab|mem|900000|600000|1200000|600000|300000|3600000\n"
    );
}

#[test]
fn utilization_clamps_in_precedence_order_without_overflow_or_underflow() {
    let custom = ReportView {
        cluster: "lab".into(),
        start: Time::from_secs(0),
        end: Time::from_secs(100),
        tres: vec!["cpu".into(), "mem".into()],
        configured: vec![1, 10],
        held: vec![
            Held {
                account: "a".into(),
                uid: 1,
                seconds: vec![40, u64::MAX],
            },
            Held {
                account: "b".into(),
                uid: 2,
                seconds: vec![0, 50],
            },
        ],
        sizes: Vec::new(),
        reservations: Vec::new(),
        down: vec![50, u64::MAX],
        plnd_down: vec![30, u64::MAX],
        planned: vec![20, u64::MAX],
    };
    let accounts = purr_core::view::accounting::AccountsView {
        accounts: Arc::default(),
        ..Default::default()
    };
    let asked = parse(
        words("-n -P -t sec -T cpu,mem cluster utilization"),
        Time::from_secs(1000),
    )
    .unwrap();
    let out = reports::render(&asked, &custom, &accounts, &asked.tres).unwrap();
    // cpu: reported=100, alloc=40, rem=60 -> down=50, rem=10 -> plnd_down=10, planned=0, idle=0.
    // mem: reported=1000, alloc saturated and clamped to 1000 -> rest 0.
    assert_eq!(out, "lab|cpu|40|50|10|0|0|100\nlab|mem|1000|0|0|0|0|1000\n");
}

#[test]
fn accounts_that_the_database_does_not_have_are_listed_under_the_root() {
    let out = rendered("-n -P cluster AccountUtilizationByUser format=accounts,login,used");
    assert_eq!(out, "root||130\nphysics||120\nphysics|root|120\n");
    let out = rendered("-n -P job SizesByAccount PrintJobCount FlatView");
    assert_eq!(out, "lab|physics|3|0|0|0|0|3|100.00%\n");
    assert_eq!(
        rendered("-n -P job SizesByAccount PrintJobCount Accounts=phy*,test[1,2]"),
        out
    );
    assert_eq!(
        rendered("-n -P job SizesByAccount PrintJobCount Accounts=missing*"),
        ""
    );
}

#[test]
fn group_sums_each_user_across_accounts_before_top_count() {
    let out = rendered("-n -P user TopUsage format=login,account,used");
    assert_eq!(out, "root|physics|120\nroot||10\n");
    let grouped = rendered("-n -P user TopUsage group format=login,account,used");
    assert_eq!(grouped, "root||130\n");
    let by_acct =
        rendered("-n -P cluster UserUtilizationByAccount group format=login,account,used");
    assert_eq!(by_acct, "root||130\n");

    let held = |account: &str, uid, cpu, mem| Held {
        account: account.into(),
        uid,
        seconds: vec![cpu, mem],
    };
    let custom = ReportView {
        cluster: "lab".into(),
        start: Time::from_secs(0),
        end: Time::from_secs(3600),
        tres: vec!["cpu".into(), "mem".into()],
        configured: vec![8, 1000],
        held: vec![
            held("alpha", 60_001, 4200, 10),
            held("beta", 60_001, 3600, 20),
            held("gamma", 60_002, 6000, 30),
        ],
        sizes: Vec::new(),
        reservations: Vec::new(),
        down: Vec::new(),
        plnd_down: Vec::new(),
        planned: Vec::new(),
    };
    let accounts = purr_core::view::accounting::AccountsView {
        accounts: Arc::default(),
        ..Default::default()
    };
    let run_custom = |line: &str| {
        let mut asked = parse(words(line), Time::from_secs(10_000)).unwrap();
        if asked.tres.is_empty() {
            asked.tres = vec!["cpu".into()];
        }
        let tres = asked.tres.clone();
        reports::render(&asked, &custom, &accounts, &tres).unwrap()
    };
    assert_eq!(
        run_custom("-n -P user TopUsage TopCount=1 format=login,account,used"),
        "60002|gamma|100\n"
    );
    assert_eq!(
        run_custom("-n -P user TopUsage group TopCount=1 format=login,account,used"),
        "60001||130\n"
    );
}

#[test]
fn more_than_seven_size_boundaries_keep_distinct_column_keys() {
    let mut custom = view();
    custom.sizes = vec![
        Sizes {
            account: "physics".into(),
            class: 7,
            jobs: 4,
            cpu_seconds: 1200,
        },
        Sizes {
            account: "physics".into(),
            class: 8,
            jobs: 9,
            cpu_seconds: 2400,
        },
    ];
    let asked = parse(
        words("-n -P job SizesByAccount PrintJobCount FlatView grouping=1,2,3,4,5,6,7,8 format=account,s7,s8,total"),
        Time::from_secs(10_000),
    )
    .unwrap();
    let accounts = purr_core::view::accounting::AccountsView {
        accounts: Arc::default(),
        ..Default::default()
    };
    let out = reports::render(&asked, &custom, &accounts, &["cpu".into()]).unwrap();
    assert_eq!(out, "physics|4|9|13\n");
}

#[test]
fn top_count_zero_returns_no_rows() {
    assert_eq!(rendered("-n -P user TopUsage TopCount=0"), "");
    let with_header = rendered("-P user TopUsage TopCount=0");
    assert!(with_header.contains("Top 0 Users"), "{with_header}");
    assert!(!with_header.contains("physics"), "{with_header}");
}

#[test]
fn wckey_reports_parse_to_live_wckey_report_variants() {
    for (line, expected) in [
        (
            "cluster WCKeyUtilizationByUser",
            wckey::WckeyReportKind::ByWckey,
        ),
        (
            "cluster UserUtilizationByWCKey",
            wckey::WckeyReportKind::ByUser,
        ),
        (
            "job SizesByAccountAndWCKey",
            wckey::WckeyReportKind::SizesByWckey,
        ),
        ("job SizesByWckey", wckey::WckeyReportKind::SizesByWckey),
        ("cluster WCKeyUtil", wckey::WckeyReportKind::ByWckey),
        ("cluster UserUtilizationByW", wckey::WckeyReportKind::ByUser),
        (
            "job SizesByAccountAndW",
            wckey::WckeyReportKind::SizesByWckey,
        ),
        ("job SizesByW", wckey::WckeyReportKind::SizesByWckey),
    ] {
        assert_eq!(
            parse(words(line), Time::from_secs(10_000)).unwrap().report,
            Report::Wckey(expected),
            "{line}"
        );
    }
    assert_eq!(
        parse(words("cluster u"), Time::from_secs(10_000)).unwrap_err(),
        "Unknown report: cluster u"
    );
    assert_eq!(
        parse(words("job SizesByAccount"), Time::from_secs(10_000))
            .unwrap()
            .report,
        Report::JobSizes
    );
}

#[test]
fn help_documents_time_flag_not_duplicate_tres_flag() {
    assert!(HELP.contains("-t, --time=format"), "{HELP}");
    assert!(!HELP.contains("--tres=format"), "{HELP}");
    let asked = parse(
        words("--time=percent cluster utilization"),
        Time::from_secs(10_000),
    )
    .unwrap();
    assert_eq!(asked.unit, Unit::Percent);
}
