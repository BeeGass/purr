//! A store written by version 2 of the format, the first with accounts, committed beside this
//! file. Whatever changes, it has to keep decoding to exactly this.

use std::collections::BTreeSet;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;

use purr_core::acct::{
    Account, Accounts, Admin, Amount, Assoc, Books, Bound, Change, Charge, Count, Exceeded,
    PreemptMode, Preempted, Qos, QosFlags, Shares, TresClass, User,
};
use purr_core::bits::BitSet;
use purr_core::event::{Event, NameKind};
use purr_core::ids::{JobId, NodeIdx, PartIdx, Run};
use purr_core::job::{Alloc, EndCause, Exit, JobState, NodeAlloc, Reason};
use purr_core::msg::JobChange;
use purr_core::spec::{JobKind, JobSpec};
use purr_core::state::State;
use purr_core::time::{Span, Time};
use purr_store::Store;
use tempfile::tempdir;

use crate::world::*;

fn fixture() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/store/fixture-v2")
}

const HALF: Span = Span::from_mins(60);

fn account() -> Account {
    Account {
        description: "physics".into(),
        organization: "science".into(),
        users_are_coords: true,
        coordinators: BTreeSet::from(["ann".to_owned()]),
    }
}

fn assoc(user: Option<&str>, parent: u32) -> Assoc {
    let mut assoc = Assoc {
        account: "physics".into(),
        user: user.map(str::to_owned),
        partition: user.map(|_| "batch".to_owned()),
        parent,
        shares: if user.is_some() {
            Shares::Parent
        } else {
            Shares::Count(7)
        },
        priority: Some(3),
        default_qos: Some("high".into()),
        qos: vec!["high".into(), "+normal".into()],
        ..Assoc::default()
    };
    assoc.limits.set_count(Count::GrpJobs, Some(4));
    assoc.limits.set_amount(Amount::GrpTres, "cpu", Some(64));
    assoc
        .limits
        .set_amount(Amount::MaxTresMinsPj, "gres/gpu", Some(600));
    assoc
}

fn qos() -> Qos {
    let mut qos = Qos::new("high");
    qos.description = "urgent".into();
    qos.priority = 100;
    qos.flags = QosFlags(QosFlags::DENY_ON_LIMIT.0 | QosFlags::NO_DECAY.0);
    qos.limits.set_count(Count::MaxWall, Some(90));
    qos.limits.set_amount(Amount::MaxTresPu, "node", Some(2));
    qos.usage_factor = 1_500_000;
    qos.usage_threshold = Some(250_000);
    qos.limit_factor = Some(2_000_000);
    qos.grace_secs = 60;
    qos.preempt = BTreeSet::from(["normal".to_owned()]);
    qos.preempt_mode = PreemptMode {
        action: Preempted::Requeue,
        gang: true,
        within: false,
    };
    qos.preempt_exempt_secs = Some(30);
    qos
}

fn alloc() -> Arc<Alloc> {
    Arc::new(Alloc {
        nodes: vec![NodeAlloc {
            node: NodeIdx(0),
            cores: BitSet::first(2),
            cpus: 4,
            mem_mb: 100,
            tasks: 1,
            devices: Vec::new(),
            counts: Vec::new(),
        }],
        guest: false,
        grace: Span(0),
        billing: 9,
        assoc: 4,
    })
}

fn charge(at: i64) -> Change {
    Change::Used(Box::new(Charge {
        at: Time(at),
        ran: Span::from_secs(120),
        half_life: HALF,
        billing: 9,
        tres: vec![("cpu".into(), 4), ("node".into(), 1)],
        factor: 1_500_000,
        assocs: vec![4, 3, 1],
        qos: vec![(2, false)],
    }))
}

fn submitted(first: u32) -> Event {
    let spec = JobSpec {
        kind: JobKind::Batch,
        name: "model".into(),
        account: Some("physics".into()),
        qos: Some("high".into()),
        assoc: 4,
        ..JobSpec::default()
    };
    Event::Submitted {
        first: JobId(first),
        spec: Arc::new(spec),
        tasks: Vec::new(),
        parts: vec![PartIdx(0)],
        limit: Span::from_mins(60),
        priority: 100,
        at: Time(10_000),
    }
}

fn run(job: u32) -> Run {
    Run {
        job: JobId(job),
        attempt: 0,
    }
}

/// The events behind the snapshot and, after it, in the log.
fn events() -> (Vec<Event>, Vec<Event>) {
    let held = |change| Event::Accounts(Box::new(change));
    let before = vec![
        Event::Named(NameKind::Node, vec!["n1".into()]),
        Event::Named(NameKind::Partition, vec!["batch".into()]),
        held(Change::PutAccount("physics".into(), account())),
        held(Change::PutQos(2, qos())),
        held(Change::PutAssoc(3, assoc(None, 1))),
        held(Change::PutUser(
            "ann".into(),
            User {
                default_account: Some("physics".into()),
                admin: Admin::Operator,
            },
        )),
        held(Change::PutAssoc(4, assoc(Some("ann"), 3))),
        submitted(1),
        submitted(2),
        Event::Started {
            run: run(1),
            part: PartIdx(0),
            alloc: alloc(),
            eligible: Time(10_000),
            at: Time(12_000),
            cut: None,
        },
        held(charge(132_000)),
    ];
    let after = vec![
        Event::Changed {
            job: JobId(2),
            change: JobChange::Account {
                name: "root".into(),
                assoc: 2,
            },
            parts: None,
        },
        Event::Changed {
            job: JobId(2),
            change: JobChange::Qos("normal".into()),
            parts: None,
        },
        Event::Ending {
            run: run(1),
            cause: EndCause::UsageLimit,
            at: Time(140_000),
        },
        Event::Finished {
            run: run(2),
            state: JobState::Cancelled,
            exit: Exit::default(),
            reason: Reason::Limit(Exceeded {
                bound: Bound::GrpTresMins,
                tres: TresClass::Gres,
                qos: true,
            }),
            by: None,
            at: Time(141_000),
        },
        held(Change::Reset {
            assocs: vec![4],
            qos: vec![2],
            half_life: HALF,
        }),
        held(charge(200_000)),
        held(Change::PutUser("bob".into(), User::default())),
        held(Change::DropUser("bob".into())),
        held(Change::PutQos(3, Qos::new("gone"))),
        held(Change::DropQos(3)),
        held(Change::PutAccount("gone".into(), Account::default())),
        held(Change::DropAccount("gone".into())),
        held(Change::PutAssoc(5, assoc(None, 1))),
        held(Change::DropAssoc(5)),
    ];
    (before, after)
}

/// What the accounts and the usage come to after all of them.
fn expected() -> State {
    let mut state = State::default();
    let (before, after) = events();
    for event in before.iter().chain(&after) {
        state.apply(event).expect("applies");
    }
    state
}

#[test]
fn the_committed_fixture_of_accounts_still_decodes() {
    let dir = tempdir().expect("a directory");
    copy(&fixture(), dir.path());
    assert_eq!(files(dir.path(), "snap-", ".bin").len(), 1);
    let (store, state) = open(dir.path(), options(u64::MAX));
    let want = expected();
    assert_eq!(state.accounts, want.accounts);
    assert_eq!(state.usage, want.usage);
    assert_eq!(state.applied, want.applied);
    let first = state.jobs.get(JobId(1)).expect("job 1");
    assert_eq!(first.alloc, Some(alloc()));
    assert_eq!(
        (first.spec.assoc, first.spec.qos.as_deref()),
        (4, Some("high"))
    );
    let second = state.jobs.get(JobId(2)).expect("job 2");
    assert_eq!(second.spec.account.as_deref(), Some("root"));
    assert_eq!(
        (second.spec.assoc, second.spec.qos.as_deref()),
        (2, Some("normal"))
    );
    let books: &Books = &state.usage;
    assert!(books.assocs.contains_key(&1));
    let accounts: &Accounts = &state.accounts;
    assert_eq!(accounts.assoc(4), Some(&assoc(Some("ann"), 3)));
    assert_eq!(stored_records(&store).expect("history").len(), 1);
}

/// A store that 0.1.0 wrote goes on: what comes now is written beside it, and both are read.
#[test]
fn a_store_of_the_older_version_goes_on() {
    let dir = tempdir().expect("a directory");
    let old = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/store/fixture-v1");
    copy(&old, dir.path());
    let (mut store, mut state) = open(dir.path(), options(u64::MAX));
    let jobs = state.jobs.iter().count();
    let records = stored_records(&store).expect("history").len();
    let change = Change::PutAccount("physics".into(), account());
    let event = Event::Accounts(Box::new(change));
    state.apply(&event).expect("applies");
    store.append(&event);
    let record = state.jobs.get(JobId(1)).expect("job 1").clone();
    store.append_history(&record);
    let ticket = store.commit();
    wait(&store, ticket);
    drop(store);
    let (store, again) = open(dir.path(), options(u64::MAX));
    assert_eq!(again.accounts.account("physics"), Some(&account()));
    assert_eq!(again.jobs.iter().count(), jobs);
    assert_eq!(again.applied, state.applied);
    assert!(stored_records(&store).expect("history").len() >= records);
}

/// Writes the fixture. It refuses to touch one that is there: a new format gets a new one.
#[test]
#[ignore = "writes the fixture of a new format version"]
fn write_the_fixture_of_accounts() {
    let dir = fixture();
    assert!(
        !dir.exists(),
        "{} exists and must not change",
        dir.display()
    );
    let open = purr_store::Options {
        sync: false,
        snapshot_after: 1,
    };
    let (mut store, mut state) = Store::open(&dir, open, || ()).expect("opens");
    let (before, after) = events();
    let write = |store: &mut Store, state: &mut State, events: &[Event]| {
        for event in events {
            state.apply(event).expect("applies");
            store.append(event);
        }
        let ticket = store.commit();
        wait(store, ticket);
    };
    write(&mut store, &mut state, &before);
    store.maybe_snapshot(&state);
    write(&mut store, &mut state, &after);
    let record = state.jobs.get(JobId(2)).expect("job 2").clone();
    store.append_history(&record);
    let ticket = store.commit();
    wait(&store, ticket);
    drop(store);
    // Without the zeros that make room for what would follow.
    let log = newest(&dir, "wal-", ".log");
    cut(&log, used(&log));
    fs::remove_file(dir.join("lock")).expect("removes");
}

#[test]
fn a_fixture_is_not_written_twice() {
    assert!(fs::metadata(fixture()).is_ok(), "run the ignored test once");
}
