use purr_core::cluster::NodeAdmin;
use purr_core::msg::NodeReason;
use purr_core::reserve::{Period, Reservation};
use purr_core::time::Time;
use purr_core::view::ClusterView;

use super::columns::{COLUMNS, EXACT, OF_PARTITION, SPLITTING};
use super::*;
use crate::Stop;
use crate::facts::fixture::NOW;
use crate::nodes::fixture::{cluster, node};
use crate::table::{self, Heading};

fn options(args: &[&str]) -> Result<Options, Stop> {
    let args = args.iter().map(|a| (*a).to_owned()).collect();
    parse(args, &|_| None)
}

fn list(args: &[&str], view: &ClusterView) -> String {
    let options = options(args).unwrap();
    let people = People::of(&[(0, "root")]);
    let style = TimeStyle::Standard;
    let look = Look {
        view,
        people: &people,
        style: &style,
        cluster: None,
    };
    if options.json {
        json(&[look], &options, &["sinfo"])
    } else {
        render(&look, &options)
    }
}

fn drained() -> ClusterView {
    let mut view = cluster();
    let mut n = node(1, 0);
    n.status.admin = NodeAdmin::Drain;
    n.status.reason = Some(NodeReason {
        text: "broken fan".into(),
        uid: 0,
        at: Time::from_secs(NOW - 60),
        silent: false,
    });
    view.nodes[1] = n;
    view
}

#[test]
fn soak_and_quarantine_are_never_idle_capacity() {
    let mut view = cluster();
    view.nodes[0] = node(0, 0);
    view.nodes[0].status.admin = NodeAdmin::Soak;
    view.nodes[1].status.admin = NodeAdmin::Quarantine;
    let nodes: Vec<_> = view.nodes.iter().collect();
    assert_eq!(columns::cpu_counts(&nodes), [0, 0, 32, 32]);
    assert_eq!(columns::node_counts(&nodes), [0, 0, 2, 2]);
    let idle = options(&["-t", "idle"]).unwrap();
    assert!(
        nodes
            .iter()
            .all(|n| !options::matches(&idle.states, n, &view))
    );
    for (state, name) in [("soak", "n1"), ("quarantine", "n2")] {
        let text = list(&["-h", "-t", state, "-o", "%T %n"], &view);
        assert!(text.contains(&format!("{state} {name}")), "{text}");
    }
}

#[test]
fn the_default_listing_groups_nodes_by_partition_and_state() {
    assert_eq!(
        list(&[], &cluster()),
        "PARTITION AVAIL  TIMELIMIT  NODES  STATE NODELIST\n\
         main*        up 3-00:00:00      1    mix n1\n\
         main*        up 3-00:00:00      1   idle n2\n\
         debug        up   infinite      1   idle n2\n"
    );
    assert_eq!(
        list(&["-h", "-o", "%P %t %n"], &cluster()),
        "main* mix n1\nmain* idle n2\ndebug idle n2\n"
    );
    assert_eq!(list(&["-h", "-o", "%t"], &cluster()), "mix\nidle\n");
    assert_eq!(list(&["-h", "-n", "n1", "-o", "%T"], &cluster()), "mixed\n");
    let mut two = cluster();
    two.nodes[1] = node(1, 4);
    let joined = list(&["-h", "-p", "main"], &two);
    assert_eq!(joined, "main*        up 3-00:00:00      2    mix n[1-2]\n");
}

#[test]
fn the_node_listing_has_one_line_for_each_node_and_partition() {
    assert_eq!(
        list(&["-N"], &cluster()),
        "NODELIST   NODES PARTITION STATE \n\
         n1             1     main* mix   \n\
         n2             1     main* idle  \n\
         n2             1     debug idle  \n"
    );
    let long = list(&["-N", "-l"], &cluster());
    let lines: Vec<&str> = long.lines().collect();
    assert_eq!(
        lines[1],
        "NODELIST   NODES PARTITION       STATE CPUS    S:C:T MEMORY TMP_DISK WEIGHT AVAIL_FE REASON              "
    );
    assert_eq!(
        lines[2],
        "n1             1     main*       mixed 16      1:8:2  32768        0      1   (null) none                "
    );
}

#[test]
fn partitions_without_a_matching_node_still_show() {
    assert_eq!(
        list(&["-h", "-t", "drain"], &cluster()),
        "main*        up 3-00:00:00      0    n/a \ndebug        up   infinite      0    n/a \n"
    );
    assert_eq!(list(&["-h", "-t", "drain"], &drained()).lines().count(), 2);
    let summary = list(&["-s", "-p", "main"], &drained());
    assert_eq!(
        summary,
        "PARTITION AVAIL  TIMELIMIT   NODES(A/I/O/T) NODELIST\n\
         main*        up 3-00:00:00          1/0/1/2 n[1-2]\n"
    );
    assert_eq!(list(&["-h", "-p", "nosuch"], &cluster()), "");
}

#[test]
fn state_filters_combine_and_negate() {
    let view = drained();
    let names = |filter: &str| list(&["-h", "-N", "-p", "main", "-t", filter, "-o", "%N"], &view);
    assert_eq!(names("alloc"), "n1\n");
    assert_eq!(names("MIXED,drain"), "n1\nn2\n");
    assert_eq!(names("idle&drained"), "n2\n");
    assert_eq!(names("!idle"), "n1\n");
    assert_eq!(names("~mi"), "n2\n");
    assert_eq!(names("reserved"), "");
    let Err(Stop::Fail(text)) = options(&["-t", "foo"]) else {
        panic!("foo is no state");
    };
    assert!(text.starts_with("sinfo: error: Bad state string: \"foo\"\n"));
    assert!(text.ends_with("dynamic_norm,soak,quarantine\n"));
}

#[test]
fn reasons_name_who_set_them_and_when() {
    let when = TimeStyle::Standard.show(Time::from_secs(NOW - 60), Time::from_secs(NOW));
    assert_eq!(
        list(&["-R"], &drained()),
        format!(
            "REASON               USER      TIMESTAMP           NODELIST\n\
             broken fan           root      {when} n2\n"
        )
    );
    let long = list(&["-R", "-l", "-h"], &drained());
    assert_eq!(
        long,
        format!("broken fan           root(0)      {when} drain  n2\n")
    );
}

#[test]
fn letters_give_the_numbers_of_a_row() {
    let out = list(
        &["-h", "-p", "debug", "-o", "%c|%C|%A|%F|%m|%G|%w|%z|%s|%h"],
        &cluster(),
    );
    assert_eq!(
        out,
        "16|0/16/0/16|0/1|0/1/0/1|32768|gpu:1(S:0),shard:96(S:0)|1|1:8:2|1-infinite|NO\n"
    );
    let gpu = list(
        &["-h", "-O", "Gres:30,GresUsed:50,AllocMem,StateComplete:0"],
        &cluster(),
    );
    assert!(gpu.contains("gpu:1(S:0),shard:96(S:0)"), "{gpu}");
    assert!(
        gpu.contains("gpu:(null):0(IDX:N/A),shard:(null):0(0/96)"),
        "{gpu}"
    );
    let mixed = list(&["-h", "-p", "main", "-o", "%D %t %c %O"], &two_alike());
    assert_eq!(mixed, "2 mix 16 1.50-2.50\n");
    let narrow = list(&["-h", "-o", "%.3P|%.3N|"], &cluster());
    assert!(narrow.starts_with("ma*|n[1|\n"), "{narrow}");
}

/// Both nodes half used, one with more load.
fn two_alike() -> ClusterView {
    let mut view = cluster();
    view.nodes[1] = node(0, 4);
    std::sync::Arc::make_mut(&mut view.nodes[1].config).name = "n2".into();
    view.nodes[1].load = 250;
    view
}

#[test]
fn json_groups_by_partition_and_state() {
    let text = list(&["--json"], &cluster());
    assert!(text.starts_with("{\n  \"sinfo\": [\n    {\n      \"port\": 6818,"));
    assert_eq!(text.matches("\"hostnames\": []").count(), 3);
    assert!(text.contains("\"name\": \"debug\""));
}

#[test]
fn mistakes_and_formats_from_the_environment() {
    let fail = |args: &[&str]| match options(args) {
        Err(Stop::Fail(text)) => text,
        other => panic!("{args:?} gave {other:?}"),
    };
    assert!(fail(&["-l", "-o", "%P"]).starts_with("sinfo: fatal: Options -o(--format)"));
    assert_eq!(
        options(&["-o", "%Q"]).unwrap().warnings,
        ["Invalid node format specification: Q\n"]
    );
    let env = |name: &str| (name == "SINFO_FORMAT").then(|| "%t".to_owned());
    assert_eq!(parse(Vec::new(), &env).unwrap().layout.columns.len(), 1);
    assert!(parse(vec!["-N".into()], &env).unwrap().layout.columns.len() > 1);
    let conflict = |name: &str| {
        ["SINFO_ALL", "SINFO_PARTITION"]
            .contains(&name)
            .then(|| "x".to_owned())
    };
    assert!(parse(Vec::new(), &conflict).is_err());
    assert_eq!(list(&["-T"], &cluster()), "No reservations in the system\n");
}

#[test]
fn the_column_tables_name_real_columns() {
    let columns: Vec<Heading> = table::headings(COLUMNS).collect();
    assert_eq!(columns.len(), COLUMNS.split_whitespace().count(), "a typo");
    for list in [OF_PARTITION, SPLITTING, EXACT] {
        for name in list.split_whitespace() {
            assert!(columns.iter().any(|c| c.name == name), "{name}");
        }
    }
}

#[test]
fn in_agent_mode_each_node_is_a_line_of_json() {
    let env = |name: &str| (name == "PURR_AGENT").then(|| "1".to_owned());
    let parse = |args: &[&str]| {
        let args = args.iter().map(|a| (*a).to_owned()).collect();
        parse(args, &env).unwrap()
    };
    let view = crate::nodes::fixture::cluster();
    let lines = |args: &[&str]| node_lines(&view, &parse(args), None);
    let all = lines(&[]);
    assert_eq!(all.lines().count(), 2, "{all}");
    assert!(
        all.starts_with(r#"{"schema":"purr/1","node":"n1","state":"MIXED","partitions":["main"],"#)
    );
    assert!(
        all.contains(r#""node":"n2","state":"IDLE","partitions":["main","debug"],"#),
        "{all}"
    );
    assert_eq!(lines(&["-p", "debug"]).lines().count(), 1);
    assert_eq!(lines(&["-t", "idle"]).lines().count(), 1);
    assert_eq!(lines(&["-n", "n1"]).lines().count(), 1);
    assert!(!parse(&["-o", "%n"]).agent);
}

/// The cluster with `course` on `n2`, on now for an hour, and `repairs` on `n1` tomorrow.
fn reserved() -> ClusterView {
    let mut view = cluster();
    let held = |name: &str, node: &str, from: i64| Reservation {
        name: name.into(),
        period: Period {
            from: Time::from_secs(NOW + from),
            until: Time::from_secs(NOW + from + 3600),
            every: None,
        },
        nodes: vec![node.into()],
        ..Reservation::default()
    };
    view.reservations = vec![held("course", "n2", -60), held("repairs", "n1", 86_400)];
    view
}

#[test]
fn reservations_are_listed_with_their_times() {
    let shown = |secs: i64| TimeStyle::Standard.show(Time::from_secs(NOW + secs), reserved().now);
    let rows = format!(
        "course       ACTIVE  {}  {}     01:00:00  n2\n\
         repairs    INACTIVE  {}  {}     01:00:00  n1\n",
        shown(-60),
        shown(3540),
        shown(86_400),
        shown(90_000),
    );
    let header = "RESV_NAME     STATE           START_TIME             END_TIME     DURATION  \
                  NODELIST\n";
    assert_eq!(list(&["-T"], &reserved()), format!("{header}{rows}"));
    assert_eq!(list(&["-h", "-T"], &reserved()), rows);
    assert_eq!(list(&["-T"], &cluster()), "No reservations in the system\n");
}

#[test]
fn nodes_of_a_reservation_that_is_on_read_so() {
    let states = |view: &ClusterView| list(&["-h", "-N", "-p", "main", "-o", "%n %t %T %i"], view);
    let mut view = reserved();
    assert_eq!(states(&view), "n1 mix mixed \nn2 resv reserved course\n");
    assert_eq!(list(&["-h", "-t", "resv", "-o", "%n"], &view), "n2\n");
    // One for maintenance, on both nodes and not only the idle one.
    view.reservations[0].maintenance = true;
    view.reservations[0].nodes = vec!["n1".into(), "n2".into()];
    assert_eq!(
        states(&view),
        "n1 mix$ mixed$ course\nn2 maint maint course\n"
    );
    assert_eq!(list(&["-h", "-t", "maint", "-o", "%n"], &view), "n1\nn2\n");
}
