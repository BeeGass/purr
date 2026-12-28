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
