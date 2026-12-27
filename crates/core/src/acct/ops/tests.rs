//! What `sacctmgr` does, as far as it was seen to do it against `slurmdbd`.

use std::collections::BTreeSet;

use super::{Context, Line, Outcome, Role, Running};
use crate::acct::op::{Entity, Filter, ListOp, Op, Settings};
use crate::acct::{Accounts, Admin, Amount, Count, Shares};
use crate::ids::JobId;
use crate::time::Span;

/// The database with what `op` does to it, which must be what its changes say.
fn run_as(db: &mut Accounts, role: Role, op: &Op) -> Result<Outcome, String> {
    run_with(db, role, op, &|_, _| Vec::new())
}

fn run_with(
    db: &mut Accounts,
    role: Role,
    op: &Op,
    running: &Running<'_>,
) -> Result<Outcome, String> {
    let cx = Context {
        cluster: "test",
        half_life: Span::from_mins(60),
        tres: &|n| matches!(n, "cpu" | "mem" | "node" | "billing" | "gres/gpu"),
        running,
    };
    let (changes, outcome) = db.evaluate(op, role, cx)?;
    for change in &changes {
        db.apply(change).unwrap();
    }
    Ok(outcome)
}

fn run(db: &mut Accounts, op: &Op) -> Result<Outcome, String> {
    run_as(db, Role::Root, op)
}

fn names(list: &[&str]) -> Vec<String> {
    list.iter().map(|s| (*s).to_owned()).collect()
}

fn qos(db: &mut Accounts, list: &[&str]) {
    let op = Op::AddQos {
        names: names(list),
        settings: Settings::default(),
    };
    run(db, &op).unwrap();
}

fn account(db: &mut Accounts, name: &str, settings: Settings) -> Outcome {
    let op = Op::AddAccounts {
        names: names(&[name]),
        settings,
    };
    run(db, &op).unwrap()
}

fn under(parent: &str) -> Settings {
    Settings {
        parent: Some(parent.to_owned()),
        ..Settings::default()
    }
}

fn user(db: &mut Accounts, name: &str, accounts: &[&str]) -> Result<Outcome, String> {
    let op = Op::AddUsers {
        names: names(&[name]),
        accounts: names(accounts),
        partitions: Vec::new(),
        settings: Settings::default(),
    };
    run(db, &op)
}

fn named(list: &[&str]) -> Filter {
    Filter {
        names: names(list),
        ..Filter::default()
    }
}

fn modify(db: &mut Accounts, entity: Entity, name: &str, settings: Settings) -> Outcome {
    let op = Op::Modify {
        entity,
        filter: named(&[name]),
        settings,
    };
    run(db, &op).unwrap()
}

fn remove(db: &mut Accounts, entity: Entity, filter: Filter) -> Result<Outcome, String> {
    run(db, &Op::Remove { entity, filter })
}

fn qos_list(op: ListOp, list: &[&str]) -> Settings {
    Settings {
        qos: vec![(op, names(list))],
        ..Settings::default()
    }
}

fn may(db: &Accounts, account: &str) -> Vec<String> {
    let id = db.account_assoc(account).unwrap();
    db.allowed_qos(id).into_iter().map(str::to_owned).collect()
}

#[test]
fn a_list_of_qos_takes_over_the_parents_and_notes_what_differs() {
    let mut db = Accounts::default();
    qos(&mut db, &["a", "b", "c"]);
    account(&mut db, "top", qos_list(ListOp::Set, &["a"]));
    account(&mut db, "low", under("top"));
    // The only name of its own goes: the list is empty again, and takes over the root's.
    modify(
        &mut db,
        Entity::Account,
        "top",
        qos_list(ListOp::Remove, &["a"]),
    );
    assert_eq!(may(&db, "top"), ["normal"]);
    modify(
        &mut db,
        Entity::Account,
        "low",
        qos_list(ListOp::Add, &["b"]),
    );
    assert_eq!(may(&db, "low"), ["b", "normal"]);
    modify(
        &mut db,
        Entity::Account,
        "top",
        qos_list(ListOp::Set, &["a", "c"]),
    );
    assert_eq!(may(&db, "low"), ["a", "b", "c"]);
    modify(
        &mut db,
        Entity::Account,
        "low",
        qos_list(ListOp::Remove, &["a"]),
    );
    assert_eq!(may(&db, "low"), ["b", "c"]);
    modify(&mut db, Entity::Account, "low", qos_list(ListOp::Set, &[]));
    assert_eq!(may(&db, "low"), ["a", "c"]);
}

#[test]
fn what_is_modified_is_listed_with_those_that_take_it_over() {
    let mut db = Accounts::default();
    account(&mut db, "top", Settings::default());
    account(&mut db, "low", under("top"));
    user(&mut db, "ann", &["low"]).unwrap();
    let max = |n, kind| Settings {
        counts: vec![(kind, Some(n))],
        ..Settings::default()
    };
    modify(&mut db, Entity::User, "ann", max(2, Count::MaxSubmit));
    let listed = modify(&mut db, Entity::Account, "top", max(5, Count::MaxSubmit)).assocs;
    let accounts: Vec<&str> = listed.iter().map(|l| l.account.as_str()).collect();
    // The user has a value of its own.
    assert_eq!(accounts, ["top", "low"]);
    assert!(listed.iter().all(|l| l.user.is_empty()));
    assert_eq!(listed[0].parent, "root");
    // A limit on the group holds where it is written and nowhere else.
    let listed = modify(&mut db, Entity::Account, "top", max(5, Count::GrpJobs)).assocs;
    assert_eq!(listed.len(), 1);
    let id = db.find("low", "ann", "").unwrap();
    assert_eq!(db.inherited(id).count(Count::GrpJobs), None);
    assert_eq!(db.inherited(id).count(Count::MaxSubmit), Some(2));
}

#[test]
fn a_default_account_stays_while_there_are_others() {
    let mut db = Accounts::default();
    for name in ["a", "b"] {
        account(&mut db, name, Settings::default());
    }
    user(&mut db, "ann", &["a", "b"]).unwrap();
    user(&mut db, "bob", &["a"]).unwrap();
    let refused = remove(&mut db, Entity::Account, named(&["a"])).unwrap_err();
    assert!(refused.starts_with("You can not remove the default account of a user"));
    assert!(
        refused.contains("U = ann") && !refused.contains("U = bob"),
        "{refused}"
    );
    let from = Filter {
        accounts: names(&["a"]),
        ..named(&["ann"])
    };
    remove(&mut db, Entity::User, from).unwrap_err();
    // Without another account it may go, and the user keeps no default.
    remove(&mut db, Entity::Account, named(&["a", "b"])).unwrap();
    assert_eq!(db.user("bob").unwrap().default_account, None);
    user(&mut db, "bob", &["root"]).unwrap();
    let default = db.user("bob").unwrap().default_account.clone();
    assert_eq!(default.as_deref(), Some("root"));
}

#[test]
fn the_last_association_takes_the_user_along() {
    let mut db = Accounts::default();
    account(&mut db, "a", Settings::default());
    user(&mut db, "ann", &["a"]).unwrap();
    let from = Filter {
        accounts: names(&["a"]),
        ..named(&["ann"])
    };
    let gone = remove(&mut db, Entity::User, from).unwrap();
    assert_eq!(gone.orphans, ["ann"]);
    let line = Line {
        account: "a".to_owned(),
        user: "ann".to_owned(),
        ..Line::default()
    };
    assert_eq!(gone.assocs, [line]);
    assert!(db.user("ann").is_none());
}

#[test]
fn what_running_jobs_are_charged_to_stays() {
    let mut db = Accounts::default();
    account(&mut db, "a", Settings::default());
    user(&mut db, "ann", &["a"]).unwrap();
    let id = db.find("a", "ann", "").unwrap();
    let running = move |assocs: &BTreeSet<u32>, _: &BTreeSet<u32>| {
        let held = assocs.contains(&id).then_some((JobId(7), id));
        held.into_iter().collect()
    };
    let op = Op::Remove {
        entity: Entity::Account,
        filter: named(&["a"]),
    };
    let refused = run_with(&mut db, Role::Root, &op, &running).unwrap_err();
    assert!(refused.contains("cancel job(s) before remove"), "{refused}");
    assert!(refused.contains("JobID = 7"), "{refused}");
    assert!(db.account("a").is_some());
}

#[test]
fn a_qos_in_use_as_a_default_or_in_a_loop_is_refused() {
    let mut db = Accounts::default();
    qos(&mut db, &["a", "b"]);
    let default = Settings {
        default_qos: Some(Some("a".to_owned())),
        ..qos_list(ListOp::Set, &["a", "b"])
    };
    account(&mut db, "x", default);
    let refused = remove(&mut db, Entity::Qos, named(&["a"])).unwrap_err();
    assert!(refused.contains("DefQOS = a"), "{refused}");
    remove(&mut db, Entity::Qos, named(&["b"])).unwrap();
    assert_eq!(may(&db, "x"), ["a"]);
    remove(&mut db, Entity::Qos, named(&["normal"])).unwrap_err();

    qos(&mut db, &["c"]);
    let preempt = |other: &str| Settings {
        preempt: vec![(ListOp::Set, names(&[other]))],
        ..Settings::default()
    };
    modify(&mut db, Entity::Qos, "a", preempt("c"));
    let back = Op::Modify {
        entity: Entity::Qos,
        filter: named(&["c"]),
        settings: preempt("a"),
    };
    assert_eq!(
        run(&mut db, &back).unwrap_err(),
        "QOS Preemption loop detected"
    );
    let c = db.qos_id("c").unwrap();
    let a = db.qos_id("a").unwrap();
    assert!(db.may_preempt(a, c) && !db.may_preempt(c, a));
}

#[test]
fn a_coordinator_acts_below_its_account_and_within_its_limits() {
    let mut db = Accounts::default();
    let jobs = |n| Settings {
        counts: vec![(Count::GrpJobs, Some(n))],
        tres: vec![(Amount::GrpTres, "cpu".to_owned(), ListOp::Set, Some(n))],
        ..Settings::default()
    };
    account(&mut db, "mine", jobs(4));
    account(&mut db, "other", Settings::default());
    account(&mut db, "below", under("mine"));
    user(&mut db, "carl", &["mine"]).unwrap();
    let coordinate = Op::AddCoordinators {
        accounts: names(&["mine"]),
        users: names(&["carl"]),
    };
    run(&mut db, &coordinate).unwrap();
    let carl = || Role::User(Some("carl".to_owned()));
    let add = |account: &str, settings| Op::AddUsers {
        names: names(&["dora"]),
        accounts: names(&[account]),
        partitions: Vec::new(),
        settings,
    };
    run_as(&mut db, carl(), &add("below", jobs(2))).unwrap();
    run_as(&mut db, carl(), &add("other", jobs(2))).unwrap_err();
    let more = run_as(&mut db, carl(), &add("mine", jobs(9))).unwrap_err();
    assert!(more.contains("above the parent"), "{more}");
    run_as(
        &mut db,
        Role::User(Some("dora".to_owned())),
        &add("mine", jobs(1)),
    )
    .unwrap_err();
    let admin = Settings {
        admin: Some(Admin::Operator),
        ..Settings::default()
    };
    let op = Op::Modify {
        entity: Entity::User,
        filter: named(&["carl"]),
        settings: admin,
    };
    run_as(&mut db, carl(), &op).unwrap_err();
    run_as(&mut db, Role::Operator, &op).unwrap_err();
    run(&mut db, &op).unwrap();
}

#[test]
fn a_file_may_speak_of_a_default_account_before_it_adds_it() {
    let mut db = Accounts::default();
    let ops = vec![
        Op::AddQos {
            names: names(&["a"]),
            settings: Settings {
                preempt: vec![(ListOp::Set, names(&["b"]))],
                ..Settings::default()
            },
        },
        Op::AddQos {
            names: names(&["b"]),
            settings: Settings::default(),
        },
        Op::AddAccounts {
            names: names(&["first", "second"]),
            settings: under("root"),
        },
        Op::AddUsers {
            names: names(&["ann"]),
            accounts: names(&["first"]),
            partitions: Vec::new(),
            settings: Settings {
                default_account: Some("second".to_owned()),
                ..Settings::default()
            },
        },
        Op::AddUsers {
            names: names(&["ann"]),
            accounts: names(&["second"]),
            partitions: Vec::new(),
            settings: Settings::default(),
        },
        // What a file says of the cluster is its root association.
        Op::Modify {
            entity: Entity::Cluster,
            filter: Filter::default(),
            settings: Settings {
                shares: Some(Some(Shares::Count(1))),
                ..Settings::default()
            },
        },
    ];
    let load = Op::Load { ops, clean: false };
    let first = run(&mut db, &load).unwrap();
    assert!(!first.is_empty());
    let default = db.user("ann").unwrap().default_account.clone();
    assert_eq!(default.as_deref(), Some("second"));
    // Loading the same again changes nothing, and `clean` starts over.
    assert!(run(&mut db, &load).unwrap().is_empty());
    let cleared = Op::Load {
        ops: Vec::new(),
        clean: true,
    };
    run(&mut db, &cleared).unwrap();
    assert_eq!(db.assocs().count(), 2);
    assert!(db.user("ann").is_none() && db.account("first").is_none());
}

#[test]
fn a_user_is_renamed_with_what_is_theirs() {
    let mut db = Accounts::default();
    account(&mut db, "a", Settings::default());
    user(&mut db, "ann", &["a"]).unwrap();
    let settings = Settings {
        new_name: Some("anna".to_owned()),
        ..Settings::default()
    };
    modify(&mut db, Entity::User, "ann", settings);
    assert!(db.user("ann").is_none());
    assert!(db.find("a", "anna", "").is_some());
}
