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
