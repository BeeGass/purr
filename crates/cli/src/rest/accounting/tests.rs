#![allow(clippy::unwrap_used)]

use purr_core::acct::{Account, Accounts, Change, Qos};

use super::*;

fn fixture() -> AccountsView {
    let mut db = Accounts::default();
    let mut account = Account::default();
    account.coordinators.insert("coordinator".into());
    db.apply(&Change::PutAccount("lab".into(), account))
        .unwrap();
    db.apply(&Change::PutQos(2, Qos::new("lab-only"))).unwrap();
    for (id, user) in [(3, None), (4, Some("alice")), (5, Some("bob"))] {
        let assoc = Assoc {
            account: "lab".into(),
            parent: if id == 3 { 1 } else { 3 },
            user: user.map(str::to_owned),
            qos: if id == 5 {
                vec!["lab-only".into()]
            } else {
                vec![]
            },
            ..Assoc::default()
        };
        db.apply(&Change::PutAssoc(id, assoc)).unwrap();
    }
    AccountsView {
        reader: Some("alice".into()),
        accounts: db.into(),
        may_coordinate: true,
        ..AccountsView::default()
    }
}

#[test]
fn a_user_cannot_list_siblings_or_their_qos() {
    let view = fixture();
    let access = Access::new(&view);
    assert!(access.account("lab") && !access.manages("lab"));
    assert!(!access.account("root"));
    let ids: Vec<_> = view
        .accounts
        .assocs()
        .filter_map(|(i, a)| access.assoc(a).then_some(i))
        .collect();
    assert_eq!(ids, [3, 4]);
    assert!(access.qos("normal") && !access.qos("lab-only"));
}

#[test]
fn coordinator_authority_is_local_and_operator_authority_comes_from_the_controller() {
    let mut view = fixture();
    view.reader = Some("coordinator".into());
    let access = Access::new(&view);
    assert!(access.manages("lab") && !access.manages("root"));
    assert!(access.assoc(view.accounts.assoc(5).unwrap()));
    view.may_coordinate = false;
    let peer = Access::new(&view);
    assert!(!peer.account("lab") && !peer.qos("lab-only"));
    view.reader = Some("root".into());
    assert!(!Access::new(&view).account("lab"));
    view.operator = true;
    let operator = Access::new(&view);
    assert!(operator.manages("root") && operator.manages("lab"));
    assert!(operator.qos("lab-only"));
}

#[test]
fn rest_yaml_and_slurmdb_mutations_verified() {
    use crate::rest::yaml::{Format, json_to_yaml, negotiate, parse_yaml};

    assert_eq!(
        negotiate(Some("application/x-yaml"), None).unwrap(),
        Format::Yaml
    );
    let parsed = parse_yaml(
        b"accounts:\n  - name: Research\n    description: \"Core R&D\"\n    parent: root\n",
    )
    .unwrap();
    let items = body_items(parsed.as_object().unwrap(), "accounts", "name").unwrap();
    assert_eq!(items.len(), 1);
    let name = normalized_name(member_str(&items[0], "name").unwrap().unwrap(), "name").unwrap();
    assert_eq!(name, "research");

    let mut settings = Settings::default();
    parse_assoc_settings(&items[0], &mut settings).unwrap();
    assert_eq!(settings.parent.as_deref(), Some("root"));

    // Reject wildcards in mutation targets.
    assert!(normalized_name("lab*", "name").is_err());

    // QOS flags and preempt modes parse cleanly from YAML/JSON objects.
    let qos_doc = parse_yaml(
        b"qos:\n  - name: gold\n    priority: 500\n    flags:\n      - DENY_ON_LIMIT\n    preempt:\n      mode:\n        - REQUEUE\n      exempt_time: 120\n",
    )
    .unwrap();
    let qos_items = body_items(qos_doc.as_object().unwrap(), "qos", "name").unwrap();
    let flags_val = &qos_items[0].iter().find(|(k, _)| k == "flags").unwrap().1;
    assert_eq!(
        parse_qos_flag_bits(flags_val).unwrap(),
        QosFlags::DENY_ON_LIMIT.0
    );
    let preempt_obj = qos_items[0]
        .iter()
        .find(|(k, _)| k == "preempt")
        .unwrap()
        .1
        .as_object()
        .unwrap();
    let mode_val = &preempt_obj.iter().find(|(k, _)| k == "mode").unwrap().1;
    assert_eq!(
        parse_preempt_mode(mode_val).unwrap().action,
        Preempted::Requeue
    );

    // JSON-to-YAML round-trip preserves structure and quotes reserved words.
    let yaml = json_to_yaml(r#"{"accounts":[{"name":"research","flags":[]}],"ok":true}"#).unwrap();
    assert!(yaml.contains("accounts:\n  - name: research\n    flags: []\n"));
    assert!(yaml.contains("ok: true\n"));
}
