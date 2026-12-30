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
use purr_core::msg::{JobChange, Report};
use purr_core::reserve::{Period, Reservation};
use purr_core::spec::{Constraint, JobKind, JobSpec};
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
            application: None,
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
        licenses: Vec::new(),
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
            attachments: Vec::new(),
            inventory: Vec::new(),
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
fn a_v3_snapshot_wal_and_history_survive_the_first_v4_write_and_restart() {
    let fixture = fixture().with_file_name("fixture-v3");
    let dir = tempdir().unwrap();
    copy(&fixture, dir.path());
    let (mut store, state) = open(dir.path(), options(u64::MAX));
    let job = state.jobs.get(JobId(1)).unwrap();
    assert_eq!(job.spec.group, None);
    assert!(job.spec.save_and_yield);
    assert_eq!(job.spec.deadline, Some(Time(9_000_000)));
    assert_eq!(job.spec.res.time_min(), Some(Span::from_secs(300)));
    assert_eq!(
        state.jobs.get(JobId(2)).unwrap().spec.account.as_deref(),
        Some("root")
    );
    assert_eq!(stored_records(&store).unwrap().len(), 1);
    store.append(&submitted(3));
    let ticket = store.commit();
    wait(&store, ticket);
    drop(store);
    let (store, again) = open(dir.path(), options(u64::MAX));
    assert_eq!(again.jobs.get(JobId(3)).unwrap().spec.name, "model");
    assert_eq!(again.applied, state.applied + 1);
    assert_eq!(stored_records(&store).unwrap().len(), 1);
}

#[test]
fn a_v4_live_grant_and_sparse_extensions_survive_a_new_write_and_restart() {
    let dir = tempdir().unwrap();
    copy(&fixture().with_file_name("fixture-v4"), dir.path());
    let (mut store, state) = open(dir.path(), options(u64::MAX));
    let check = |s: &State| {
        let running = s.jobs.get(JobId(1)).unwrap();
        assert_eq!(running.spec.res.hardware_profile(), Some("fixture"));
        assert_eq!(running.spec.res.min_cpus(), 3);
        assert!(running.spec.res.socket_placement().unwrap().bind_cores);
        assert_eq!(running.alloc.as_deref(), Some(alloc().as_ref()));
        let ended = s.jobs.get(JobId(2)).unwrap();
        assert_eq!(ended.eligible, Time(135_000));
        assert_eq!(ended.state, JobState::Cancelled);
    };
    check(&state);
    assert_eq!(stored_records(&store).unwrap().len(), 1);
    store.append(&submitted(3));
    let ticket = store.commit();
    wait(&store, ticket);
    drop(store);
    let (store, again) = open(dir.path(), options(u64::MAX));
    check(&again);
    assert_eq!(again.applied, state.applied + 1);
    assert_eq!(stored_records(&store).unwrap().len(), 1);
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

/// Starting at the version 2 snapshot and replaying its log has to give exactly the same
/// jobs, accounts and history as writing everything in the current version.
#[test]
fn a_placement_after_an_upgrade_matches_an_ordinary_store() {
    let upgraded = tempdir().unwrap();
    copy(&fixture(), upgraded.path());
    let fresh = tempdir().unwrap();
    let (mut store, mut state) = open(fresh.path(), options(u64::MAX));
    let (before, after) = events();
    for event in before.iter().chain(&after) {
        state.apply(event).unwrap();
        store.append(event);
    }
    store.append_history(state.jobs.get(JobId(2)).unwrap());
    let ticket = store.commit();
    wait(&store, ticket);
    drop(store);

    let mut submission = submitted(3);
    let Event::Submitted { spec, .. } = &mut submission else {
        unreachable!()
    };
    Arc::make_mut(spec).deadline = Some(Time(4_000_000));
    let res = &mut Arc::make_mut(spec).res;
    res.constraint = Some(Constraint::Count(
        Box::new(Constraint::Has("gpu".into())),
        1,
    ));
    res.set_extras(|e| {
        e.licenses = Some("solver".into());
        e.time_min = Some(Span::from_mins(15));
    });
    let mut assignment = alloc();
    Arc::make_mut(&mut assignment).licenses = vec![("solver".into(), 1)];
    let placed = [
        Event::Reserved(Box::new(Reservation {
            name: "class".into(),
            period: Period {
                from: Time(500_000),
                until: Time(600_000),
                every: None,
            },
            licenses: vec![("solver".into(), 1)],
            ..Reservation::default()
        })),
        submission,
        Event::Changed {
            job: JobId(3),
            change: JobChange::Deadline(Some(Time(2_020_000))),
            parts: None,
        },
        Event::Changed {
            job: JobId(3),
            change: JobChange::Switches(Some((1, None))),
            parts: None,
        },
        Event::Started {
            attachments: Vec::new(),
            inventory: Vec::new(),
            run: run(3),
            part: PartIdx(0),
            alloc: assignment,
            eligible: Time(210_000),
            at: Time(220_000),
            cut: Some(Span::from_mins(30)),
        },
        Event::Changed {
            job: JobId(3),
            change: JobChange::Licenses(Some("solver:2".into())),
            parts: None,
        },
        Event::Relicensed {
            job: JobId(3),
            licenses: vec![("solver".into(), 2)],
        },
        Event::NodeDone {
            rank: 0,
            report: Box::new(Report {
                run: run(3),
                ..Report::default()
            }),
            at: Time(240_000),
        },
        Event::Finished {
            run: run(3),
            state: JobState::Completed,
            exit: Exit::default(),
            reason: Reason::None,
            by: None,
            at: Time(240_000),
        },
    ];
    for event in &placed {
        state.apply(event).unwrap();
    }
    let expected = [2, 3].map(|id| state.jobs.get(JobId(id)).unwrap().as_ref().clone());
    for dir in [upgraded.path(), fresh.path()] {
        let (mut store, mut restored) = open(dir, options(u64::MAX));
        for event in &placed {
            restored.apply(event).unwrap();
            store.append(event);
        }
        store.append_history(restored.jobs.get(JobId(3)).unwrap());
        let ticket = store.commit();
        wait(&store, ticket);
        drop(store);
        let (store, restored) = open(dir, options(u64::MAX));
        assert_same(&restored, &state);
        assert_eq!(restored.accounts, state.accounts);
        assert_eq!(restored.usage, state.usage);
        assert_eq!(restored.reservations, state.reservations);
        assert_eq!(stored_records(&store).unwrap(), expected);
    }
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

#[test]
#[ignore = "writes the format-5 fixture before bumping VERSION to 6"]
fn write_the_fixture_v5() {
    let dir = fixture().with_file_name("fixture-v5");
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
    let log = newest(&dir, "wal-", ".log");
    cut(&log, used(&log));
    fs::remove_file(dir.join("lock")).expect("removes");
}

#[test]
fn a_v5_snapshot_wal_and_history_survive_upgrade_and_restart() {
    let dir = tempdir().unwrap();
    copy(&fixture().with_file_name("fixture-v5"), dir.path());
    let (mut store, state) = open(dir.path(), options(u64::MAX));
    let job1 = state.jobs.get(JobId(1)).unwrap();
    assert_eq!(job1.spec.account.as_deref(), Some("physics"));
    assert_eq!(stored_records(&store).unwrap().len(), 1);
    store.append(&submitted(3));
    let ticket = store.commit();
    wait(&store, ticket);
    drop(store);
    let (store, again) = open(dir.path(), options(u64::MAX));
    assert_eq!(again.jobs.get(JobId(3)).unwrap().spec.name, "model");
    assert_eq!(again.applied, state.applied + 1);
    assert_eq!(stored_records(&store).unwrap().len(), 1);
}

fn events_v6() -> (Vec<Event>, Vec<Event>) {
    let (mut before, mut after) = events();
    let schedule = purr_core::scron::Schedule::parse("@daily").expect("valid schedule");
    before.push(Event::Crontab(purr_core::scron::ScronChange::Installed {
        uid: 1000,
        crontab: Box::new(purr_core::scron::Crontab {
            uid: 1000,
            raw: b"@daily echo v6\n".to_vec(),
            entries: vec![purr_core::scron::CrontabEntry {
                schedule,
                command: "echo v6".to_owned(),
                spec: Arc::new(JobSpec::default()),
                last_slot: Some(Time(10_000)),
                last_job: Some(JobId(1)),
                tz: None,
            }],
            updated_at: Time(10_000),
        }),
    }));
    after.push(Event::Trigger(purr_core::trigger::TriggerEvent::Set(
        Box::new(purr_core::trigger::Trigger {
            id: purr_core::trigger::TriggerId(1),
            uid: 1000,
            gid: 1000,
            spec: purr_core::trigger::TriggerSpec {
                target: purr_core::trigger::TriggerTarget::Job {
                    job: JobId(1),
                    event: purr_core::trigger::JobTrigger::Fini,
                },
                offset: Span::from_secs(0),
                program: "/usr/local/bin/notify".to_owned(),
                perm: true,
            },
            created: Time(150_000),
            pending: None,
            fired_count: 0,
        }),
    )));
    (before, after)
}

#[test]
#[ignore = "writes the format-6 fixture before bumping VERSION to 7"]
fn write_the_fixture_v6() {
    assert_eq!(
        purr_core::format::VERSION,
        6,
        "fixture-v6 must be written by format version 6"
    );
    let dir = fixture().with_file_name("fixture-v6");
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
    let (before, after) = events_v6();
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
    let log = newest(&dir, "wal-", ".log");
    cut(&log, used(&log));
    fs::remove_file(dir.join("lock")).expect("removes");
}

#[test]
fn a_v6_snapshot_wal_and_history_survive_upgrade_and_restart() {
    let dir = tempdir().unwrap();
    copy(&fixture().with_file_name("fixture-v6"), dir.path());
    let (mut store, state) = open(dir.path(), options(u64::MAX));
    let job1 = state.jobs.get(JobId(1)).unwrap();
    assert_eq!(job1.spec.account.as_deref(), Some("physics"));
    assert_eq!(
        state
            .crontabs
            .get(&1000)
            .and_then(|c| c.entries.first())
            .map(|e| e.command.as_str()),
        Some("echo v6")
    );
    assert_eq!(
        state
            .triggers
            .triggers
            .get(&purr_core::trigger::TriggerId(1))
            .map(|t| t.spec.perm),
        Some(true)
    );
    assert_eq!(stored_records(&store).unwrap().len(), 1);
    store.append(&submitted(3));
    let ticket = store.commit();
    wait(&store, ticket);
    drop(store);
    let (store, again) = open(dir.path(), options(u64::MAX));
    assert_eq!(again.jobs.get(JobId(3)).unwrap().spec.name, "model");
    assert_eq!(again.applied, state.applied + 1);
    assert_eq!(again.crontabs.get(&1000).map(|c| c.uid), Some(1000));
    assert!(
        again
            .triggers
            .triggers
            .contains_key(&purr_core::trigger::TriggerId(1))
    );
    assert_eq!(stored_records(&store).unwrap().len(), 1);
}
