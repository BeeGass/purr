use std::collections::BTreeMap;

use super::*;
use crate::cluster::PartitionConfig;
use crate::job::Reason;
use crate::time::{Span, Time};

/// Puts an association below the account's, or an account below another.
fn put(db: &mut Accounts, account: &str, user: Option<&str>, parent: &str, shares: Shares) -> u32 {
    let above = db.account_assoc(parent).unwrap();
    if user.is_none() {
        let change = Change::PutAccount(account.to_owned(), Account::default());
        db.apply(&change).unwrap();
    }
    let assoc = Assoc {
        account: account.to_owned(),
        user: user.map(str::to_owned),
        parent: above,
        shares,
        ..Assoc::default()
    };
    let id = db.assocs().map(|(id, _)| id).max().unwrap() + 1;
    db.apply(&Change::PutAssoc(id, assoc)).unwrap();
    if let Some(user) = user
        && db.user(user).is_none()
    {
        let record = User {
            default_account: Some(account.to_owned()),
            ..User::default()
        };
        db.apply(&Change::PutUser(user.to_owned(), record)).unwrap();
    }
    id
}

fn limit(db: &mut Accounts, id: u32, kind: Amount, tres: &str, max: u64) {
    let mut assoc = db.assoc(id).unwrap().clone();
    assoc.limits.set_amount(kind, tres, Some(max));
    db.apply(&Change::PutAssoc(id, assoc)).unwrap();
}

fn add_qos(db: &mut Accounts, name: &str, set: impl FnOnce(&mut Qos)) -> u32 {
    let mut qos = Qos::new(name);
    set(&mut qos);
    let id = db.all_qos().map(|(id, _)| id).max().unwrap() + 1;
    db.apply(&Change::PutQos(id, qos)).unwrap();
    id
}

/// The tree that `sshare` was looked at with, and the usage it showed.
fn tree() -> (Accounts, BTreeMap<u32, u128>, [u32; 6]) {
    let mut db = Accounts::default();
    let count = Shares::Count;
    put(&mut db, "other", None, "root", count(30));
    let other = put(&mut db, "other", Some("me"), "other", count(5));
    let guest = put(&mut db, "other", Some("guest"), "other", count(1));
    put(&mut db, "deep", None, "other", count(2));
    let deep = put(&mut db, "deep", Some("guest"), "deep", count(1));
    put(&mut db, "proj", None, "root", count(10));
    let proj = put(&mut db, "proj", Some("me"), "proj", count(1));
    put(&mut db, "sub", None, "proj", Shares::Parent);
    let sub = put(&mut db, "sub", Some("me"), "sub", count(1));
    let mut usage = BTreeMap::new();
    for (id, used) in [(other, 100_769_u128), (proj, 899_231)] {
        for (above, _) in db.path(id) {
            *usage.entry(above).or_insert(0) += used;
        }
    }
    (db, usage, [2, other, guest, deep, proj, sub])
}

fn near(a: Option<f64>, b: f64) -> bool {
    a.is_some_and(|a| (a - b).abs() < 5e-6 * b.abs().max(1.0))
}

#[test]
fn the_fair_tree_ranks_as_slurm_does() {
    let (db, usage, users) = tree();
    let used = |id| usage.get(&id).copied().unwrap_or(0);
    let shares = FairShare::compute(&db, &used, &Policy::default());
    let factors = users.map(|u| shares[&u].factor.unwrap() * 6.0);
    // root, other/me, other/guest, deep/guest, proj/me, sub/me
    let want = [6.0, 3.0, 5.0, 5.0, 1.0, 2.0];
    assert!(
        factors.iter().zip(want).all(|(f, w)| (f - w).abs() < 1e-9),
        "{factors:?}"
    );
    let row = |name: &str| &shares[&db.account_assoc(name).unwrap()];
    assert!(near(Some(row("other").norm_shares), 0.731_707));
    assert!(near(row("other").level_fs, 7.261_210));
    assert!(near(row("proj").level_fs, 0.271_235));
    assert!(near(Some(row("proj").effective_usage), 0.899_231));
    // Its users share with those of the account above it.
    assert_eq!(row("sub").raw_shares, None);
    assert_eq!(row("sub").level_fs, None);
    assert!(near(Some(row("sub").norm_shares), 0.243_902));
    assert!(near(Some(shares[&users[4]].norm_shares), 0.5));
    assert!(near(shares[&users[4]].level_fs, 0.5));
    assert!(near(Some(shares[&users[1]].norm_shares), 0.625));
}

#[test]
fn the_classic_formula_counts_the_parents_usage() {
    let (db, usage, users) = tree();
    let used = |id| usage.get(&id).copied().unwrap_or(0);
    let mut policy = Policy::default();
    policy.flags.classic_fair_share = true;
    let shares = FairShare::compute(&db, &used, &policy);
    let other = &shares[&db.account_assoc("other").unwrap()];
    assert!(near(Some(other.effective_usage), 0.100_769));
    let me = &shares[&users[1]];
    // Its own usage, and its part of what the others below the account used.
    assert!(near(Some(me.effective_usage), 0.100_769));
    assert!(near(Some(me.norm_shares), 0.731_707 * 0.625));
    let guest = &shares[&users[2]];
    assert!(near(Some(guest.effective_usage), 0.100_769 * 0.125));
    let want = classic_factor(guest.effective_usage, guest.norm_shares, 1);
    assert_eq!(guest.factor, Some(want));
    assert!(near(Some(classic_factor(0.5, 0.25, 2)), 0.5));
    assert_eq!(classic_factor(0.5, 0.0, 1), 0.0);
}

#[test]
fn a_job_is_given_account_and_qos_as_slurm_gives_them() {
    let mut db = Accounts::default();
    let a = put(&mut db, "a", None, "root", Shares::Count(1));
    let ann = put(&mut db, "a", Some("ann"), "a", Shares::Count(1));
    let low = add_qos(&mut db, "low", |_| {});
    let asked = Asked {
        user: Some("ann"),
        ..Asked::default()
    };
    let mut policy = Policy::default();
    let grant = db.grant(asked, "p", &policy).unwrap();
    let normal = Some(NORMAL_QOS);
    assert_eq!(grant.account.as_deref(), Some("a"));
    assert_eq!((grant.assoc, grant.qos), (ann, normal));
    // The only one allowed is the default; `DefaultQOS` before that.
    let mut account = db.assoc(a).unwrap().clone();
    account.qos = vec!["low".to_owned()];
    db.apply(&Change::PutAssoc(a, account.clone())).unwrap();
    assert_eq!(db.grant(asked, "p", &policy).unwrap().qos, Some(low));
    account.qos.push("normal".to_owned());
    account.default_qos = Some("low".to_owned());
    db.apply(&Change::PutAssoc(a, account)).unwrap();
    assert_eq!(db.grant(asked, "p", &policy).unwrap().qos, Some(low));
    // Nobody is refused for want of an association unless the configuration says so.
    let elsewhere = Asked {
        account: Some("nowhere"),
        ..asked
    };
    assert_eq!(db.grant(elsewhere, "p", &policy).unwrap().assoc, 0);
    let unknown = Asked {
        qos: Some("nosuch"),
        ..asked
    };
    assert_eq!(db.grant(unknown, "p", &policy), Err(Refusal::Qos));
    policy.enforce.associations = true;
    assert_eq!(db.grant(elsewhere, "p", &policy), Err(Refusal::Account));
    let high = add_qos(&mut db, "high", |_| {});
    let asked_high = Asked {
        qos: Some("high"),
        ..asked
    };
    assert_eq!(db.grant(asked_high, "p", &policy).unwrap().qos, Some(high));
    policy.enforce.qos = true;
    assert_eq!(db.grant(asked_high, "p", &policy), Err(Refusal::Qos));
}

#[test]
fn a_partition_takes_its_accounts_and_those_below_them() {
    let mut db = Accounts::default();
    put(&mut db, "a", None, "root", Shares::Count(1));
    put(&mut db, "b", None, "a", Shares::Count(1));
    let mut part = PartitionConfig::simple("p", Vec::new());
    let refuses = |db: &Accounts, part: &PartitionConfig, account, root| {
        db.partition_refuses(part, account, Some(NORMAL_QOS), root)
    };
    assert_eq!(refuses(&db, &part, None, false), None);
    part.deny_accounts = vec!["a".to_owned()];
    let no = Some(Reason::AccountNotAllowed);
    assert_eq!(refuses(&db, &part, Some("b"), false), no);
    // `AllowAccounts` silences `DenyAccounts`.
    part.allow_accounts = vec!["a".to_owned()];
    assert_eq!(refuses(&db, &part, Some("b"), false), None);
    assert_eq!(refuses(&db, &part, Some("root"), false), no);
    assert_eq!(refuses(&db, &part, None, false), no);
    part.allow_accounts.clear();
    part.deny_accounts.clear();
    part.allow_qos = vec!["high".to_owned()];
    assert_eq!(
        refuses(&db, &part, None, false),
        Some(Reason::QosNotAllowed)
    );
    // Root may use any QOS.
    assert_eq!(refuses(&db, &part, None, true), None);
}

#[test]
fn what_a_qos_says_stands_before_what_the_associations_say() {
    let mut db = Accounts::default();
    let a = put(&mut db, "a", None, "root", Shares::Count(1));
    let ann = put(&mut db, "a", Some("ann"), "a", Shares::Count(1));
    limit(&mut db, a, Amount::GrpTres, "cpu", 4);
    limit(&mut db, a, Amount::GrpTres, "mem", 100);
    limit(&mut db, ann, Amount::MaxTresPj, "cpu", 2);
    let job = add_qos(&mut db, "job", |q| {
        q.limits.set_amount(Amount::GrpTres, "cpu", Some(64));
        q.limits.set_count(Count::MaxJobsPu, Some(3));
        q.limit_factor = Some(2 * ONE);
    });
    let part = add_qos(&mut db, "part", |q| {
        q.limits.set_amount(Amount::GrpTres, "cpu", Some(16));
    });
    let subject = Subject {
        assoc: ann,
        qos: Some(job),
        uid: 1000,
        ..Subject::default()
    };
    let mut partition = PartitionConfig::simple("p", Vec::new());
    partition.qos = Some("part".to_owned());
    let mut policy = Policy::default();
    policy.enforce.limits = true;
    let profile = |db: &Accounts| Profile::new(db, &subject, &partition, &policy);
    let of = |db: &Accounts, bound, tres: &str| {
        (profile(db).caps.iter())
            .filter(|c| c.bound == bound && c.tres.as_deref() == Some(tres))
            .map(|c| (c.whose.unwrap_or(Whose::Qos(0)), c.max))
            .collect::<Vec<_>>()
    };
    // The partition's QOS first; the association's limit on processors is silenced, the one
    // on memory holds, doubled by the job's `LimitFactor`.
    assert_eq!(of(&db, Bound::GrpTres, "cpu"), [(Whose::Qos(part), 16)]);
    assert_eq!(of(&db, Bound::GrpTres, "mem"), [(Whose::Assoc(a), 200)]);
    assert_eq!(of(&db, Bound::MaxTresPj, "cpu"), [(Whose::Qos(0), 4)]);
    let profile = profile(&db);
    let jobs = profile.caps.iter().find(|c| c.bound == Bound::MaxJobsPu);
    assert_eq!(jobs.unwrap().whose, Some(Whose::QosUser(job, 1000)));
    let account = Whose::QosAccount(part, a);
    for group in [Whose::Assoc(ann), Whose::Assoc(a), Whose::Qos(job), account] {
        assert!(profile.charged.contains(&group), "{group:?}");
    }
    // `OverPartQOS` turns the two around.
    let mut over = db.qos(job).unwrap().clone();
    over.flags = QosFlags::OVER_PART_QOS;
    db.apply(&Change::PutQos(job, over)).unwrap();
    assert_eq!(of(&db, Bound::GrpTres, "cpu"), [(Whose::Qos(job), 64)]);
}

#[test]
fn a_reset_takes_from_above_what_it_takes_from_below() {
    let mut db = Accounts::default();
    let a = put(&mut db, "a", None, "root", Shares::Count(1));
    let ann = put(&mut db, "a", Some("ann"), "a", Shares::Count(1));
    let bob = put(&mut db, "a", Some("bob"), "a", Shares::Count(1));
    let half = Span::from_mins(60);
    let mut books = Books::default();
    for (user, at) in [(ann, 0), (bob, 60)] {
        let charge = Charge {
            at: Time(0) + Span::from_mins(at),
            ran: Span::from_secs(10),
            half_life: half,
            billing: 4,
            factor: ONE,
            assocs: vec![user, a, ROOT_ASSOC],
            qos: vec![(NORMAL_QOS, true)],
            ..Charge::default()
        };
        books.apply(&db, &Change::Used(Box::new(charge)));
    }
    let later = Time(0) + Span::from_mins(120);
    let used = |books: &Books, id| {
        let at = books.assocs.get(&id).map(|u| u.at(later, half).billing);
        at.unwrap_or(0)
    };
    let both = used(&books, ann) + used(&books, bob);
    assert!(used(&books, a).abs_diff(both) < 16);
    let reset = Change::Reset {
        assocs: vec![ann],
        qos: Vec::new(),
        half_life: half,
    };
    books.apply(&db, &reset);
    assert_eq!(used(&books, ann), 0);
    for above in [a, ROOT_ASSOC] {
        assert!(used(&books, above).abs_diff(used(&books, bob)) < 16);
    }
    books.apply(&db, &Change::ResetAll(later));
    assert_eq!((books.assocs.len(), books.reset), (0, later));
}
