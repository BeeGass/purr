use std::sync::Arc;

use purr_core::acct::op::Filter;
use purr_core::budget::{Demand, Domain};
use purr_core::cluster::{ClusterConfig, NodeConfig};
use purr_core::ids::NodeIdx;
use purr_core::msg::NodeStatus;
use purr_core::reserve::{Period, Reservation};
use purr_core::time::{Span, Time};
use purr_core::view::{ClusterView, NodeView};

use super::*;

fn sample_config() -> ClusterConfig {
    let mut config = ClusterConfig {
        name: "alpha/1".to_owned(),
        nodes: vec![NodeConfig::simple("n1", 4, 2, 8192)],
        ..ClusterConfig::default()
    };
    config.params.mail_program = Some("/opt/mail \"bin\"\\\n\t\r\u{1b}\u{7f}\u{9b}".to_owned());
    config.params.budgets = vec![
        Domain {
            name: "rack1".to_owned(),
            partitions: vec!["main".to_owned()],
            limit: Demand {
                watts: 1000,
                ..Demand::default()
            },
            floor: Demand::default(),
        },
        Domain {
            name: "rack2".to_owned(),
            partitions: vec!["main".to_owned()],
            limit: Demand {
                watts: 2000,
                ..Demand::default()
            },
            floor: Demand::default(),
        },
    ];
    config
}

fn sample_cluster() -> ClusterView {
    let n1 = NodeConfig::simple("n1", 4, 2, 8192);
    let n2 = NodeConfig::simple("n2", 2, 2, 4096);
    let node_view = |idx: u32, cfg: NodeConfig| NodeView {
        node: NodeIdx(idx),
        config: Arc::new(cfg),
        status: NodeStatus::default(),
        hardware: None,
        responding: true,
        seen: None,
        alloc_cpus: 0,
        alloc_mem_mb: 0,
        alloc_devices: Vec::new(),
        alloc_counts: Vec::new(),
        jobs: 0,
        completing: false,
        planned: false,
        free_mem_mb: 0,
        load: 0,
        gpus: None,
        health: None,
        reboot: None,
    };
    let now = Time::from_secs(1_700_000_500);
    ClusterView {
        now,
        name: "alpha".to_owned(),
        nodes: vec![node_view(0, n1), node_view(1, n2)],
        partitions: Vec::new(),
        reservations: vec![
            Reservation {
                name: "maint/rack1".to_owned(),
                period: Period {
                    from: Time::from_secs(1_700_000_000),
                    until: Time::from_secs(1_700_003_600),
                    every: Some(Span::from_mins(24 * 60)),
                },
                nodes: vec!["n1".to_owned(), "n2".to_owned()],
                uids: vec![424_242],
                gids: vec![434_343],
                maintenance: true,
                licenses: vec![("fluent".to_owned(), 2)],
                ..Reservation::default()
            },
            Reservation {
                name: "future".to_owned(),
                period: Period {
                    from: Time::from_secs(1_700_010_000),
                    until: Time::from_secs(1_700_013_600),
                    every: Some(Span::from_mins(60)),
                },
                nodes: Vec::new(),
                uids: vec![424_243],
                gids: Vec::new(),
                maintenance: false,
                licenses: Vec::new(),
                ..Reservation::default()
            },
            Reservation {
                name: "expired".to_owned(),
                period: Period {
                    from: Time::from_secs(1_699_000_000),
                    until: Time::from_secs(1_699_003_600),
                    every: None,
                },
                nodes: vec!["n2".to_owned()],
                uids: Vec::new(),
                gids: Vec::new(),
                maintenance: false,
                licenses: Vec::new(),
                ..Reservation::default()
            },
        ],
        licenses: Vec::new(),
    }
}

#[test]
fn changing_accounting_records_never_expands_read_only_selectors() {
    for verb in [words::Verb::Modify, words::Verb::Delete] {
        for list in ["name=lab*", "partition=dev[1,2]", "account=lab?"] {
            let items = words::items(&[list.into()]);
            assert!(change::operation(verb, words::Subject::User, &items).is_err());
        }
    }
}

#[test]
fn options_may_stand_anywhere_and_together() {
    let args = |line: &str| split(line);
    let mut session = Session::default();
    let words = options(&mut session, args("show -Pn assoc set x=-1 -i")).unwrap();
    assert_eq!(words, ["show", "assoc", "set", "x=-1"]);
    assert_eq!(session.parsable, Some(false));
    assert!(session.immediate && !session.header);
    assert_eq!(args("a 'b c' d=\"e f\""), ["a", "'b c'", "d=\"e f\""]);

    let mut json_session = Session::default();
    let words = options(&mut json_session, args("--json show config")).unwrap();
    assert_eq!(words, ["show", "config"]);
    assert!(json_session.json);
    assert_eq!(
        options(&mut Session::default(), args("--yaml show config")).unwrap_err(),
        "--yaml is not supported, use --json"
    );
}

#[test]
fn configuration_and_reservations_refuse_mutations_and_preserve_exports() {
    let _: fn(&str, usize) -> usize = list::tres_id;
    let _: fn(PreemptMode) -> String = preempt_mode;
    assert_eq!(
        words::subject("configuration"),
        Some(Subject::Other("configuration"))
    );
    assert_eq!(
        words::subject("config"),
        Some(Subject::Other("configuration"))
    );
    assert_eq!(
        words::subject("reservations"),
        Some(Subject::Other("reservation"))
    );
    assert_eq!(
        words::subject("reservation"),
        Some(Subject::Other("reservation"))
    );

    for subject in [
        Subject::Other("configuration"),
        Subject::Other("reservation"),
    ] {
        for verb in [Verb::Add, Verb::Modify, Verb::Delete] {
            let items = words::items(&["name=alpha".to_owned()]);
            assert!(change::operation(verb, subject, &items).is_err());
        }
    }

    for args in [
        ["add", "configuration"],
        ["modify", "configuration"],
        ["delete", "configuration"],
        ["add", "reservations"],
        ["modify", "reservations"],
        ["delete", "reservations"],
    ] {
        let mut session = Session::default();
        let owned: Vec<String> = args.into_iter().map(str::to_owned).collect();
        assert!(matches!(command(&mut session, &owned), Flow::Status(1)));
    }
}

#[test]
fn json_is_rejected_for_mutations_and_file_commands() {
    for args in [
        &["--json", "add", "account", "lab"][..],
        &[
            "--json",
            "modify",
            "account",
            "where",
            "name=lab",
            "set",
            "description=x",
        ][..],
        &["--json", "delete", "account", "where", "name=lab"][..],
        &["--json", "add", "configuration"][..],
        &["--json", "modify", "reservations"][..],
        &["--json", "delete", "reservations"][..],
        &["--json", "dump", "alpha"][..],
        &["--json", "load", "accounts.cfg"][..],
    ] {
        let owned: Vec<String> = args.iter().copied().map(str::to_owned).collect();
        assert_eq!(run(owned), 1, "{args:?}");
    }
    let mut session = Session {
        json: true,
        ..Session::default()
    };
    assert!(matches!(
        command(&mut session, &["version".to_owned()]),
        Flow::Status(0)
    ));
}

#[test]
fn configuration_rendering_filters_sanitizes_and_escapes_json() {
    let config = sample_config();
    let now = Time::from_secs(1_700_000_500);
    let entries = list::configuration_entries(&config);
    assert!(
        entries
            .iter()
            .any(|(k, v)| k == "AccountingStorageType" && v == "accounting_storage/purr")
    );
    assert!(
        entries
            .iter()
            .any(|(k, v)| k == "ClusterName" && v == "alpha/1")
    );

    let name_filter = Filter {
        names: vec!["cluster*".to_owned(), "mailprog".to_owned()],
        ..Filter::default()
    };
    let filtered = list::filter_configuration(entries.clone(), &name_filter, &config.name);
    let keys: Vec<&str> = filtered.iter().map(|(k, _)| k.as_str()).collect();
    assert_eq!(keys, ["ClusterName", "MailProg"]);

    let wrong_cluster = Filter {
        clusters: vec!["beta".to_owned()],
        ..Filter::default()
    };
    assert_eq!(
        list::filter_configuration(entries.clone(), &wrong_cluster, &config.name),
        [] as [(String, String); 0]
    );

    let plain = list::format_configuration(&filtered, now, true, None);
    assert!(plain.starts_with("Configuration data as of "));
    assert!(plain.contains("ClusterName             = alpha/1\n"));
    assert!(!plain.contains('\u{1b}'));

    let no_header = list::format_configuration(&filtered, now, false, None);
    assert!(!no_header.starts_with("Configuration data as of "));

    let parsable = list::format_configuration(&filtered, now, true, Some(true));
    assert!(parsable.starts_with("Setting|Value|\n"));
    assert!(parsable.lines().all(|line| line.ends_with('|')));
    assert!(!parsable.contains('\u{1b}'));

    let parsable2 = list::format_configuration(&filtered, now, false, Some(false));
    assert!(!parsable2.contains("Setting|Value"));
    assert!(
        parsable2
            .lines()
            .all(|line| line.contains('|') && !line.ends_with('|'))
    );

    let json = list::format_configuration_json(
        &entries,
        now,
        &config.name,
        &["sacctmgr", "show", "configuration"],
    );
    assert_eq!(json.matches("\"name\": \"Budget\"").count(), 2);
    assert!(json.contains("\"value\": \"accounting_storage\\/purr\""));
    assert!(
        json.contains("\"value\": \"\\/opt\\/mail \\\"bin\\\"\\\\\\n\\t\\r\\u001b\\u007f\\u009b\"")
    );
    assert!(json.contains("\"cluster\": \"alpha\\/1\""));
    assert!(json.contains("\"number\": 1700000500"));
    assert!(json.contains(
        "\"command\": [\n      \"sacctmgr\",\n      \"show\",\n      \"configuration\"\n    ]"
    ));
    assert!(json.contains("\"errors\": []"));
    assert!(json.contains("\"warnings\": []"));

    let bad_filter = Filter {
        accounts: vec!["lab".to_owned()],
        ..Filter::default()
    };
    assert!(list::check_cluster_filter(&bad_filter, false, "configuration").is_err());
    let user_filter = Filter {
        users: vec!["alice".to_owned()],
        ..Filter::default()
    };
    assert!(list::check_cluster_filter(&user_filter, false, "configuration").is_err());
    assert!(list::check_cluster_filter(&user_filter, true, "reservations").is_ok());
}

#[test]
fn reservations_columns_filtering_values_and_json_work() {
    let cluster = sample_cluster();
    let defaults = list::reservation_columns(None).unwrap();
    let names: Vec<&str> = defaults.iter().map(|(name, _, _)| *name).collect();
    assert_eq!(
        names,
        [
            "cluster",
            "name",
            "tres",
            "nodenames",
            "timestart",
            "timeend",
            "flags"
        ]
    );
    let custom = list::reservation_columns(Some("name%20,state,lic")).unwrap();
    assert_eq!(custom[0], ("name", "Name", 20));
    assert_eq!(custom[1], ("state", "State", 8));
    assert_eq!(custom[2], ("licenses", "Licenses", -12));
    assert!(list::reservation_columns(Some("unknown")).is_err());
    assert!(list::reservation_columns(Some("node")).is_err());
    assert!(list::reservation_columns(Some("name%bad")).is_err());

    let by_name = Filter {
        names: vec!["maint/*".to_owned()],
        ..Filter::default()
    };
    let selected = list::filter_reservations(&cluster, &by_name);
    assert_eq!(selected.len(), 1);
    let maint = selected[0];
    assert_eq!(list::reservation_value(&cluster, maint, "cluster"), "alpha");
    assert_eq!(
        list::reservation_value(&cluster, maint, "name"),
        "maint/rack1"
    );
    assert_eq!(list::reservation_value(&cluster, maint, "tres"), "cpu=12");
    assert_eq!(
        list::reservation_value(&cluster, maint, "nodenames"),
        "n[1-2]"
    );
    assert_eq!(list::reservation_value(&cluster, maint, "nodecount"), "2");
    assert_eq!(
        list::reservation_value(&cluster, maint, "timestart"),
        text::timestamp(maint.period.from)
    );
    assert_eq!(
        list::reservation_value(&cluster, maint, "timeend"),
        text::timestamp(maint.period.until)
    );
    assert_eq!(
        list::reservation_value(&cluster, maint, "flags"),
        "MAINT,DAILY"
    );
    let expected_user =
        purr_sys::user::by_uid(424_242).map_or_else(|| "424242".to_owned(), |u| u.name);
    let expected_group = purr_sys::user::group_name(434_343).unwrap_or_else(|| "434343".to_owned());
    assert_eq!(
        list::reservation_value(&cluster, maint, "users"),
        expected_user
    );
    assert_eq!(
        list::reservation_value(&cluster, maint, "groups"),
        expected_group
    );
    assert_eq!(
        list::reservation_value(&cluster, maint, "licenses"),
        "fluent:2"
    );
    assert_eq!(list::reservation_value(&cluster, maint, "state"), "ACTIVE");

    let future = &cluster.reservations[1];
    assert_eq!(
        list::reservation_value(&cluster, future, "flags"),
        "HOURLY,ANY_NODES"
    );
    assert_eq!(list::reservation_value(&cluster, future, "tres"), "");
    assert_eq!(
        list::reservation_value(&cluster, future, "state"),
        "INACTIVE"
    );

    let expired = &cluster.reservations[2];
    assert_eq!(list::reservation_value(&cluster, expired, "timestart"), "");
    assert_eq!(list::reservation_value(&cluster, expired, "timeend"), "");
    assert_eq!(
        list::reservation_value(&cluster, expired, "state"),
        "EXPIRED"
    );

    let by_user = Filter {
        users: vec!["424243".to_owned()],
        ..Filter::default()
    };
    let user_selected = list::filter_reservations(&cluster, &by_user);
    assert_eq!(user_selected.len(), 1);
    assert_eq!(user_selected[0].name, "future");

    let wrong_cluster = Filter {
        clusters: vec!["beta".to_owned()],
        ..Filter::default()
    };
    assert_eq!(
        list::filter_reservations(&cluster, &wrong_cluster),
        [] as [&purr_core::reserve::Reservation; 0]
    );

    let json =
        list::format_reservations_json(&cluster, &selected, &["sacctmgr", "show", "reservations"]);
    assert!(json.contains("\"reservations\": ["));
    assert!(json.contains("\"name\": \"maint\\/rack1\""));
    assert!(json.contains("\"node_list\": \"n[1-2]\""));
    assert!(json.contains("\"tres\": \"cpu=12\""));
    assert!(json.contains("\"licenses\": \"fluent:2\""));
    assert!(json.contains("\"last_update\": {"));
    assert!(json.contains("\"cluster\": \"alpha\""));
    assert!(json.contains("\"errors\": []"));
    assert!(json.contains("\"warnings\": []"));
}

#[test]
fn json_rows_format_numbers_and_escape_strings() {
    let tres_json = list::format_json_rows(
        "tres",
        &["type", "name", "id"],
        &[vec!["gres".to_owned(), "gpu".to_owned(), "1001".to_owned()]],
        &["sacctmgr", "show", "tres"],
        "alpha",
    );
    assert!(tres_json.contains("\"tres\": ["));
    assert!(tres_json.contains("\"type\": \"gres\""));
    assert!(tres_json.contains("\"name\": \"gpu\""));
    assert!(tres_json.contains("\"id\": 1001"));

    let assoc_json = list::format_json_rows(
        "associations",
        &["account", "parentid", "description"],
        &[vec![
            "lab/ml".to_owned(),
            String::new(),
            "a \"b\"\\\n\r\t\u{01}\u{7f}\u{9b}".to_owned(),
        ]],
        &["sacctmgr", "show", "association"],
        "alpha/1",
    );
    assert!(assoc_json.contains("\"account\": \"lab\\/ml\""));
    assert!(assoc_json.contains("\"parentid\": \"\""));
    assert!(
        assoc_json.contains("\"description\": \"a \\\"b\\\"\\\\\\n\\r\\t\\u0001\\u007f\\u009b\"")
    );
    assert!(assoc_json.contains("\"cluster\": \"alpha\\/1\""));
    assert!(assoc_json.contains("\"errors\": []"));
    assert!(assoc_json.contains("\"warnings\": []"));
}

#[test]
fn resource_crud_parsing_reports_and_json_work() {
    use purr_core::acct::op::{Entity, Op};
    use purr_core::acct::{Accounts, Change, Resource, ResourceType};

    let add_items = words::items(&split(
        "name=fluent server=lic1 servertype=flexlm count=10 percentallowed=50 cluster=alpha",
    ));
    assert_eq!(
        change::add_resource_cluster(Verb::Add, Subject::Resource, &add_items).as_deref(),
        Some("alpha")
    );
    let add_op = change::operation(Verb::Add, Subject::Resource, &add_items).unwrap();
    assert_eq!(
        add_op,
        Op::AddResources {
            names: vec!["fluent".to_owned()],
            settings: purr_core::acct::op::Settings {
                server: Some("lic1".to_owned()),
                server_type: Some("flexlm".to_owned()),
                count: Some(Some(10)),
                allowed: Some(Some(50)),
                ..purr_core::acct::op::Settings::default()
            },
        }
    );

    let multi_cluster = words::items(&split("fluent clusters=alpha,beta count=5"));
    assert!(change::operation(Verb::Add, Subject::Resource, &multi_cluster).is_err());

    let bare_add = words::items(&split("matlab allowed=25"));
    assert_eq!(
        change::add_resource_cluster(Verb::Add, Subject::Resource, &bare_add),
        None
    );
    assert!(change::operation(Verb::Add, Subject::Resource, &bare_add).is_ok());

    let mod_items = words::items(&split(
        "where name=fluent server=lic1 set count=20 allowed=75",
    ));
    let mod_op = change::operation(Verb::Modify, Subject::Resource, &mod_items).unwrap();
    assert_eq!(
        mod_op,
        Op::Modify {
            entity: Entity::Resource,
            filter: Filter {
                names: vec!["fluent".to_owned()],
                servers: vec!["lic1".to_owned()],
                ..Filter::default()
            },
            settings: Box::new(purr_core::acct::op::Settings {
                count: Some(Some(20)),
                allowed: Some(Some(75)),
                ..purr_core::acct::op::Settings::default()
            }),
        }
    );

    let wild_mod = words::items(&split("where name=fluent* set count=5"));
    assert!(change::operation(Verb::Modify, Subject::Resource, &wild_mod).is_err());

    let del_items = words::items(&split("where name=fluent server=lic1"));
    let del_op = change::operation(Verb::Delete, Subject::Resource, &del_items).unwrap();
    assert_eq!(
        del_op,
        Op::Remove {
            entity: Entity::Resource,
            filter: Filter {
                names: vec!["fluent".to_owned()],
                servers: vec!["lic1".to_owned()],
                ..Filter::default()
            },
        }
    );

    // `show resource` fields, alias `allowed`, filtering, and `--json` numeric encoding.
    let cols = fields::columns("name,server,servertype,count,allowed,type,description").unwrap();
    let col_names: Vec<&str> = cols.iter().map(|c| c.field.name).collect();
    assert_eq!(
        col_names,
        [
            "name",
            "server",
            "servertype",
            "count",
            "percentallowed",
            "type",
            "description"
        ]
    );

    let mut db = Accounts::default();
    db.apply(&Change::PutResource(
        "fluent@lic1".to_owned(),
        Resource {
            kind: ResourceType::License,
            name: "fluent".to_owned(),
            server: Some("lic1".to_owned()),
            server_type: Some("flexlm".to_owned()),
            description: "cfd".to_owned(),
            count: 10,
            allowed: 50,
        },
    ))
    .unwrap();
    db.apply(&Change::PutResource(
        "matlab".to_owned(),
        Resource {
            kind: ResourceType::License,
            name: "matlab".to_owned(),
            server: None,
            server_type: None,
            description: "math".to_owned(),
            count: 4,
            allowed: 100,
        },
    ))
    .unwrap();
    let view = AccountsView {
        cluster: "alpha".to_owned(),
        accounts: Arc::new(db),
        ..AccountsView::default()
    };
    let json = list::format_json_rows(
        "resources",
        &col_names,
        &[vec![
            "fluent".to_owned(),
            "lic1".to_owned(),
            "flexlm".to_owned(),
            "10".to_owned(),
            "50".to_owned(),
            "license".to_owned(),
            "cfd".to_owned(),
        ]],
        &["sacctmgr", "show", "resource"],
        &view.cluster,
    );
    assert!(json.contains("\"resources\": ["));
    assert!(json.contains("\"name\": \"fluent\""));
    assert!(json.contains("\"server\": \"lic1\""));
    assert!(json.contains("\"servertype\": \"flexlm\""));
    assert!(json.contains("\"count\": 10"));
    assert!(json.contains("\"percentallowed\": 50"));
    assert!(json.contains("\"type\": \"license\""));
    assert!(json.contains("\"description\": \"cfd\""));
    assert!(json.contains("\"cluster\": \"alpha\""));

    // Verify `show resource` filter matching via `list::run` helper path (`rows` + `value`).
    let filter_items = words::items(&split("where server=lic1"));
    let rendered = list::render_for_test(
        &Session::default(),
        &view,
        Subject::Resource,
        &filter_items,
        &cols,
    )
    .unwrap();
    assert_eq!(
        rendered,
        [vec![
            "fluent", "lic1", "flexlm", "10", "50", "license", "cfd"
        ]]
    );
    let glob_items = words::items(&split("where name=mat*"));
    let glob_rendered = list::render_for_test(
        &Session::default(),
        &view,
        Subject::Resource,
        &glob_items,
        &cols,
    )
    .unwrap();
    assert_eq!(
        glob_rendered,
        [vec!["matlab", "", "", "4", "100", "license", "math"]]
    );
    assert_eq!(words::subject("res"), None);
    assert_eq!(words::subject("reso"), Some(Subject::Resource));
    assert_eq!(words::subject("rese"), Some(Subject::Other("reservation")));
}
