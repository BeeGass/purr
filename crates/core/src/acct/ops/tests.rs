//! What `sacctmgr` does, as far as it was seen to do it against `slurmdbd`.

use std::collections::BTreeSet;

use super::{Context, Line, Outcome, Role, Running};
use crate::acct::op::{Entity, Filter, ListOp, Op, Settings};
use crate::acct::{Accounts, Admin, Amount, Count, ResourceType, Shares};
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
    let empty = BTreeSet::new();
    let cx = Context {
        cluster: "test",
        half_life: Span::from_mins(60),
        tres: &|n| matches!(n, "cpu" | "mem" | "node" | "billing" | "gres/gpu"),
        running,
        static_licenses: &empty,
        static_pools: 0,
        held_license: &|_| Vec::new(),
        pending_license: &|_| Vec::new(),
        reserved_license: &|_| Vec::new(),
        peak_reserved_license: &|_| 0,
    };
    let (changes, outcome) = db.evaluate(op, role, cx)?;
    for change in &changes {
        db.apply(change).unwrap();
    }
    Ok(outcome)
}

#[derive(Default)]
struct LicEnv {
    static_names: BTreeSet<String>,
    static_pools: usize,
    held: Vec<(String, JobId)>,
    pending: Vec<(String, JobId)>,
    reserved: Vec<(String, String, u32)>,
    peak: Vec<(String, u32)>,
}

fn run_lic(db: &mut Accounts, role: Role, op: &Op, env: &LicEnv) -> Result<Outcome, String> {
    let held = |key: &str| {
        env.held
            .iter()
            .filter(|(k, _)| k == key)
            .map(|(_, id)| *id)
            .collect()
    };
    let pending = |key: &str| {
        env.pending
            .iter()
            .filter(|(k, _)| k == key)
            .map(|(_, id)| *id)
            .collect()
    };
    let reserved = |key: &str| {
        env.reserved
            .iter()
            .filter(|(k, _, _)| k == key)
            .map(|(_, name, count)| (name.clone(), *count))
            .collect()
    };
    let peak = |key: &str| {
        env.peak
            .iter()
            .filter(|(k, _)| k == key)
            .map(|(_, count)| *count)
            .max()
            .unwrap_or(0)
    };
    let cx = Context {
        cluster: "test",
        half_life: Span::from_mins(60),
        tres: &|n| matches!(n, "cpu" | "mem" | "node" | "billing" | "gres/gpu"),
        running: &|_, _| Vec::new(),
        static_licenses: &env.static_names,
        static_pools: env.static_pools,
        held_license: &held,
        pending_license: &pending,
        reserved_license: &reserved,
        peak_reserved_license: &peak,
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
        settings: Box::new(settings),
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
        settings: Box::new(preempt("a")),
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
        settings: Box::new(admin),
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
            settings: Box::new(Settings {
                shares: Some(Some(Shares::Count(1))),
                ..Settings::default()
            }),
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

#[test]
fn resources_add_scale_reconcile_and_preserve_on_clean() {
    let mut db = Accounts::default();
    let add_fluent = Op::AddResources {
        names: names(&["fluent"]),
        settings: Settings {
            server: Some("lic1".to_owned()),
            server_type: Some("flexlm".to_owned()),
            description: Some("cfd seats".to_owned()),
            count: Some(Some(10)),
            allowed: Some(Some(50)),
            ..Settings::default()
        },
    };
    let outcome = run(&mut db, &add_fluent).unwrap();
    assert_eq!(outcome.names, ["fluent@lic1"]);
    assert!(db.has_resources());
    assert!(db.in_use());
    assert_eq!(db.effective_licenses(), [("fluent@lic1".to_owned(), 5)]);
    let stored = db.resources().get("fluent@lic1").unwrap();
    assert_eq!(stored.name, "fluent");
    assert_eq!(stored.server.as_deref(), Some("lic1"));
    assert_eq!(stored.server_type.as_deref(), Some("flexlm"));
    assert_eq!(stored.description, "cfd seats");
    assert_eq!(stored.count, 10);
    assert_eq!(stored.allowed, 50);

    // Duplicate add notes existing record and leaves it untouched.
    let dup = run(&mut db, &add_fluent).unwrap();
    assert!(dup.is_empty());
    assert_eq!(dup.notes.len(), 1);
    assert!(dup.notes[0].contains("Already existing resource fluent@lic1"));

    // Omitted `allowed` defaults to 100%; explicit 0 gives 0 effective seats.
    let add_defaults = Op::AddResources {
        names: names(&["matlab"]),
        settings: Settings {
            count: Some(Some(7)),
            ..Settings::default()
        },
    };
    run(&mut db, &add_defaults).unwrap();
    let add_zero = Op::AddResources {
        names: names(&["zero"]),
        settings: Settings {
            count: Some(Some(4)),
            allowed: Some(Some(0)),
            ..Settings::default()
        },
    };
    run(&mut db, &add_zero).unwrap();
    assert_eq!(
        db.effective_licenses(),
        [
            ("fluent@lic1".to_owned(), 5),
            ("matlab".to_owned(), 7),
            ("zero".to_owned(), 0),
        ]
    );

    // `load` reconciles existing resources and is idempotent when repeated.
    let load = Op::Load {
        ops: vec![Op::AddResources {
            names: names(&["fluent"]),
            settings: Settings {
                server: Some("lic1".to_owned()),
                count: Some(Some(20)),
                allowed: Some(Some(25)),
                ..Settings::default()
            },
        }],
        clean: false,
    };
    let changed = run(&mut db, &load).unwrap();
    assert_eq!(changed.names, ["fluent@lic1"]);
    assert_eq!(db.resources().get("fluent@lic1").unwrap().count, 20);
    assert_eq!(db.resources().get("fluent@lic1").unwrap().allowed, 25);
    assert!(run(&mut db, &load).unwrap().is_empty());

    // `load clean` removes accounts/users but preserves cluster resources.
    account(&mut db, "lab", Settings::default());
    let clean = Op::Load {
        ops: Vec::new(),
        clean: true,
    };
    run(&mut db, &clean).unwrap();
    assert!(db.account("lab").is_none());
    assert_eq!(db.resources().len(), 3);
}

#[test]
fn resources_enforce_privilege_syntax_bounds_collisions_and_pool_cap() {
    let mut db = Accounts::default();
    let env = LicEnv {
        static_names: BTreeSet::from(["static_lic".to_owned(), "shared@s1".to_owned()]),
        static_pools: 0,
        ..LicEnv::default()
    };
    let plain = |name: &str, settings| Op::AddResources {
        names: names(&[name]),
        settings,
    };
    // Non-admin rejected.
    run_lic(
        &mut db,
        Role::User(Some("alice".to_owned())),
        &plain("foo", Settings::default()),
        &env,
    )
    .unwrap_err();
    // Empty name list rejected.
    run_lic(
        &mut db,
        Role::Root,
        &Op::AddResources {
            names: Vec::new(),
            settings: Settings::default(),
        },
        &env,
    )
    .unwrap_err();
    // Reserved budget prefix and invalid characters rejected.
    for bad_name in [
        "",
        "purr.budget.power",
        "a:1",
        "a,b",
        "a;b",
        "a|b",
        "a@b",
        "a=b",
        "a*b",
        "a?b",
        "a[0]",
        "a b",
    ] {
        assert!(
            run_lic(
                &mut db,
                Role::Root,
                &plain(bad_name, Settings::default()),
                &env
            )
            .is_err(),
            "expected rejection for {bad_name:?}"
        );
    }
    // Invalid server and server_type rejected.
    let bad_server = Settings {
        server: Some("s@1".to_owned()),
        ..Settings::default()
    };
    run_lic(&mut db, Role::Root, &plain("foo", bad_server), &env).unwrap_err();
    let bad_server_type = Settings {
        server_type: Some("flex lm".to_owned()),
        ..Settings::default()
    };
    run_lic(&mut db, Role::Root, &plain("foo", bad_server_type), &env).unwrap_err();
    // Collisions with static `slurm.conf` `Licenses=` rejected.
    run_lic(
        &mut db,
        Role::Root,
        &plain("static_lic", Settings::default()),
        &env,
    )
    .unwrap_err();
    let static_srv = Settings {
        server: Some("s1".to_owned()),
        ..Settings::default()
    };
    run_lic(&mut db, Role::Root, &plain("shared", static_srv), &env).unwrap_err();
    // Distinct server does not collide with `shared@s1`.
    let other_srv = Settings {
        server: Some("s2".to_owned()),
        count: Some(Some(5)),
        ..Settings::default()
    };
    run_lic(&mut db, Role::Root, &plain("shared", other_srv), &env).unwrap();

    // Bounds: allowed > 100 and count > (1 << 31) - 1 rejected.
    let over_allowed = Settings {
        allowed: Some(Some(101)),
        ..Settings::default()
    };
    run_lic(&mut db, Role::Root, &plain("ok1", over_allowed), &env).unwrap_err();
    let over_count = Settings {
        count: Some(Some(1 << 31)),
        ..Settings::default()
    };
    run_lic(&mut db, Role::Root, &plain("ok2", over_count.clone()), &env).unwrap_err();
    // Invalid bounds rejected on modify even if no resource matches.
    let missing_mod = Op::Modify {
        entity: Entity::Resource,
        filter: named(&["nonexistent"]),
        settings: Box::new(over_count),
    };
    run_lic(&mut db, Role::Root, &missing_mod, &env).unwrap_err();
    // Single-cluster only on modify and delete.
    let other_cluster = Filter {
        clusters: names(&["other"]),
        ..named(&["shared"])
    };
    run_lic(
        &mut db,
        Role::Root,
        &Op::Modify {
            entity: Entity::Resource,
            filter: other_cluster.clone(),
            settings: Box::new(Settings {
                count: Some(Some(9)),
                ..Settings::default()
            }),
        },
        &env,
    )
    .unwrap_err();
    run_lic(
        &mut db,
        Role::Root,
        &Op::Remove {
            entity: Entity::Resource,
            filter: other_cluster,
        },
        &env,
    )
    .unwrap_err();

    // Total pool count <= u16::MAX enforced.
    let mut cap_db = Accounts::default();
    let cap_env = LicEnv {
        static_pools: usize::from(u16::MAX) - 1,
        ..LicEnv::default()
    };
    run_lic(
        &mut cap_db,
        Role::Root,
        &plain("last", Settings::default()),
        &cap_env,
    )
    .unwrap();
    let err = run_lic(
        &mut cap_db,
        Role::Root,
        &plain("overflow", Settings::default()),
        &cap_env,
    )
    .unwrap_err();
    assert!(err.contains("Too many license pools"), "{err}");

    // Renaming or changing server on modify is refused.
    let rename = Op::Modify {
        entity: Entity::Resource,
        filter: named(&["shared@s2"]),
        settings: Box::new(Settings {
            new_name: Some("renamed".to_owned()),
            ..Settings::default()
        }),
    };
    run_lic(&mut db, Role::Root, &rename, &env).unwrap_err();
    let move_srv = Op::Modify {
        entity: Entity::Resource,
        filter: named(&["shared@s2"]),
        settings: Box::new(Settings {
            server: Some("s3".to_owned()),
            ..Settings::default()
        }),
    };
    run_lic(&mut db, Role::Root, &move_srv, &env).unwrap_err();
}

#[test]
fn resources_enforce_reservation_floor_and_drop_referential_integrity() {
    let mut db = Accounts::default();
    run(
        &mut db,
        &Op::AddResources {
            names: names(&["fluent"]),
            settings: Settings {
                server: Some("lic1".to_owned()),
                server_type: Some("flexlm".to_owned()),
                count: Some(Some(10)),
                allowed: Some(Some(100)),
                ..Settings::default()
            },
        },
    )
    .unwrap();
    let key = "fluent@lic1";

    // Peak overlapping reservation demand is 6: lowering to 6 succeeds, lowering to 5 fails.
    let peak_env = LicEnv {
        peak: vec![(key.to_owned(), 6)],
        ..LicEnv::default()
    };
    let lower_ok = Op::Modify {
        entity: Entity::Resource,
        filter: Filter {
            names: names(&["fluent"]),
            servers: names(&["lic1"]),
            server_types: names(&["flexlm"]),
            resource_type: Some(ResourceType::License),
            ..Filter::default()
        },
        settings: Box::new(Settings {
            count: Some(Some(12)),
            allowed: Some(Some(50)),
            ..Settings::default()
        }),
    };
    assert_eq!(
        run_lic(&mut db, Role::Root, &lower_ok, &peak_env)
            .unwrap()
            .names,
        [key]
    );
    assert_eq!(db.effective_licenses(), [(key.to_owned(), 6)]);

    let lower_bad = Op::Modify {
        entity: Entity::Resource,
        filter: named(&[key]),
        settings: Box::new(Settings {
            count: Some(Some(11)),
            allowed: Some(Some(50)),
            ..Settings::default()
        }),
    };
    let err = run_lic(&mut db, Role::Root, &lower_bad, &peak_env).unwrap_err();
    assert!(
        err.contains("peak overlapping reservation demand (6)"),
        "{err}"
    );

    // Resetting count to -1 (0) also fails the reservation floor.
    let reset_bad = Op::Modify {
        entity: Entity::Resource,
        filter: named(&[key]),
        settings: Box::new(Settings {
            count: Some(None),
            ..Settings::default()
        }),
    };
    run_lic(&mut db, Role::Root, &reset_bad, &peak_env).unwrap_err();

    // `load` reconcile cannot lower below peak reservation demand either.
    let load_bad = Op::Load {
        ops: vec![Op::AddResources {
            names: names(&["fluent"]),
            settings: Settings {
                server: Some("lic1".to_owned()),
                count: Some(Some(4)),
                allowed: Some(Some(100)),
                ..Settings::default()
            },
        }],
        clean: false,
    };
    run_lic(&mut db, Role::Root, &load_bad, &peak_env).unwrap_err();

    // Lowering effective count below currently held seats is allowed (handled via guard_debt).
    let held_env = LicEnv {
        held: vec![(key.to_owned(), JobId(7))],
        ..LicEnv::default()
    };
    let lower_below_held = Op::Modify {
        entity: Entity::Resource,
        filter: named(&[key]),
        settings: Box::new(Settings {
            count: Some(Some(2)),
            allowed: Some(Some(100)),
            ..Settings::default()
        }),
    };
    run_lic(&mut db, Role::Root, &lower_below_held, &held_env).unwrap();
    assert_eq!(db.effective_licenses(), [(key.to_owned(), 2)]);

    // DropResource refused if held, reserved, or requested by pending job.
    let drop_op = Op::Remove {
        entity: Entity::Resource,
        filter: named(&["fluent"]),
    };
    let held_err = run_lic(&mut db, Role::Root, &drop_op, &held_env).unwrap_err();
    assert!(
        held_err.contains("Job(s) active") && held_err.contains("JobID = 7"),
        "{held_err}"
    );

    let resv_env = LicEnv {
        reserved: vec![(key.to_owned(), "maint".to_owned(), 2)],
        ..LicEnv::default()
    };
    let resv_err = run_lic(&mut db, Role::Root, &drop_op, &resv_env).unwrap_err();
    assert!(resv_err.contains("maint:2"), "{resv_err}");

    let pending_env = LicEnv {
        pending: vec![(key.to_owned(), JobId(9))],
        ..LicEnv::default()
    };
    let pending_err = run_lic(&mut db, Role::Root, &drop_op, &pending_env).unwrap_err();
    assert!(
        pending_err.contains("pending job") && pending_err.contains('9'),
        "{pending_err}"
    );

    // Once unreferenced, deletion succeeds cleanly.
    let dropped = run(&mut db, &drop_op).unwrap();
    assert_eq!(dropped.names, [key]);
    assert!(!db.has_resources());
    assert_eq!(db.effective_licenses(), []);
}
