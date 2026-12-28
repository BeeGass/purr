//! Histories from a real state machine with synthetic registrations and exits.
//! No process ever consumes its launch or hook effects.
use super::*;
use purr_core::acct::op::{Op, Settings};
use purr_core::acct::{Count, Enforce};
use purr_core::cluster::{DeviceConfig, NodeAdmin, NodeConfig, PartitionConfig, PartitionState};
use purr_core::ids::{ConnId, NodeIdx};
use purr_core::machine::{Caller, Core, Effect, Input};
use purr_core::msg::{JobSel, NodeHello, NodeMsg, NodeTarget, Reply, Report, Request, SignalScope};
use purr_core::outcome::Condition;
use purr_core::reserve::{Period, Reservation};
use purr_core::spec::{
    Constraint, Cred, DepTerm, Dependency, GresReq, JobKind, MemReq, Per, Resources,
};
use purr_store::timeline::Batch;

fn config(cores: u16) -> ClusterConfig {
    let mut part = PartitionConfig::simple("normal", vec!["n".into()]);
    part.default = true;
    part.priority_tier = 2;
    let mut node = NodeConfig::simple("n", cores, 1, 1000);
    node.features.push("local".into());
    ClusterConfig {
        name: "test".into(),
        nodes: vec![node],
        partitions: vec![part, PartitionConfig::simple("fast", vec!["n".into()])],
        ..ClusterConfig::default()
    }
}

fn batch(part: &str) -> JobSpec {
    JobSpec {
        kind: JobKind::Batch,
        name: "synthetic".into(),
        partitions: vec![part.into()],
        res: Resources {
            cpus_per_task: Some(1),
            ntasks: Some(1),
            mem: Some(MemReq::PerNode(32)),
            ..Resources::default()
        },
        limit: Some(Span::from_secs(50)),
        requeue: Some(false),
        ..JobSpec::default()
    }
}

fn run(id: u32) -> Run {
    Run {
        job: JobId(id),
        attempt: 0,
    }
}

struct Recorder {
    core: Core,
    trace: Timeline,
}

impl Recorder {
    fn new(cfg: &ClusterConfig) -> Self {
        let mut v = Self {
            core: Core::with_news(cfg.clone(), State::default(), Time(0)),
            trace: Timeline {
                initial: State::default(),
                batches: Vec::new(),
            },
        };
        let node = &cfg.nodes[0];
        v.core.handle(
            Time(0),
            Input::Hello {
                conn: ConnId(1),
                hello: Box::new(NodeHello {
                    name: node.name.clone(),
                    version: String::new(),
                    epoch: [4; 16],
                    hardware: super::super::super::hardware(node, Time(0)),
                    running: vec![],
                    finished: vec![],
                }),
            },
        );
        v.record(0);
        v
    }

    fn request(&mut self, sec: i64, uid: u32, req: Request) {
        let mut caller = Caller::from(Cred {
            uid,
            gid: uid,
            groups: vec![],
        });
        if uid == 1001 {
            caller.name = Some("alice".into());
        }
        self.core.handle(
            Time::from_secs(sec),
            Input::Request {
                conn: ConnId(10),
                caller,
                request: req,
            },
        );
    }

    fn submit(&mut self, sec: i64, uid: u32, spec: JobSpec) {
        self.request(sec, uid, Request::Submit(Box::new(spec)));
    }

    fn record(&mut self, sec: i64) {
        self.core.settle(Time::from_secs(sec));
        let out = self.core.take();
        assert!(out.fatal.is_none());
        for effect in out.effects {
            assert!(
                !matches!(
                    effect,
                    Effect::Reply(_, Reply::Refused(_) | Reply::Accounted(Err(_)))
                ),
                "{effect:?}"
            );
        }
        let last = self.core.state().applied - out.events.len() as u64;
        let times: BTreeMap<_, _> = out.news.iter().map(|e| (e.position, e.at)).collect();
        let events = out
            .events
            .into_iter()
            .enumerate()
            .map(|(i, event)| (times.get(&(last + i as u64 + 1)).copied(), event))
            .collect();
        let number = self.trace.batches.len() as u64 + 1;
        self.trace.batches.push(Batch {
            first: number,
            last: number,
            events,
        });
    }

    fn done(&mut self, sec: i64, id: u32, code: u8) {
        assert!(
            self.core
                .state()
                .jobs
                .get(JobId(id))
                .unwrap()
                .holds_resources()
        );
        self.core.handle(
            Time::from_secs(sec),
            Input::Node {
                conn: ConnId(1),
                node: NodeIdx(0),
                msg: NodeMsg::Report(Box::new(Report {
                    run: run(id),
                    exit: Exit { code, signal: 0 },
                    ..Report::default()
                })),
            },
        );
        self.record(sec);
    }

    fn node(&mut self, sec: i64, target: NodeTarget) {
        self.request(
            sec,
            0,
            Request::UpdateNode {
                nodes: vec!["n".into()],
                state: Some(target),
                reason: Some("maintenance".into()),
            },
        );
        self.record(sec);
    }
}

fn workload(cfg: &ClusterConfig) -> Timeline {
    let mut r = Recorder::new(cfg);
    r.submit(1, 1001, batch("normal"));
    r.submit(1, 1002, batch("fast"));
    let mut third = batch("fast");
    third.dependency = Some(Dependency {
        all: true,
        terms: vec![DepTerm::AfterIf(
            JobId(2).into(),
            vec![Condition::parse("ok.eq.1").unwrap()],
        )],
    });
    r.submit(1, 1002, third);
    r.record(1);
    r.node(2, NodeTarget::Drain);
    r.node(5, NodeTarget::Resume);
    r.done(9, 1, 0);
    r.request(
        10,
        1002,
        Request::Update {
            jobs: JobSel::job(JobId(2)),
            changes: vec![JobChange::Outcome(vec![("ok".into(), "1".into())])],
        },
    );
    r.record(10);
    r.done(11, 2, 0);
    r.done(12, 3, 0);
    r.trace
}

#[test]
fn altered_grants_change_releases_across_a_drain_and_an_outcome_dependency() {
    let cfg = config(1);
    let (a, actual) = Archive::read(workload(&cfg), &cfg).unwrap();
    let baseline = Policy::run(&a, &cfg).unwrap();
    assert_eq!(baseline.starts, actual.starts);
    assert_eq!(baseline.starts[&run(3)], Time::from_secs(11));
    let mut fast = cfg;
    fast.partitions[1].priority_tier = 3;
    let alt = Policy::run(&a, &fast).unwrap();
    assert_eq!(alt.starts[&run(2)], Time::from_secs(1));
    // The observed first job is still running at 5s. Its recorded release
    // at 9s must not free its new 6s..14s grant.
    assert_eq!(alt.starts[&run(3)], Time::from_secs(5));
    assert_eq!(alt.starts[&run(1)], Time::from_secs(6));
    assert_eq!(alt.outcomes[JobState::Completed as usize], 2);
    let mut line = String::new();
    alt.summary("fast", &fast, &a, &mut line).unwrap();
    assert!(
        line.starts_with("fast\t3\t2\t0\t1\t4000\t5000\t0.900000\t75.000"),
        "{line}"
    );
}

#[test]
fn reservation_wakes_scheduler_without_archived_starts_and_constraint_filters_candidates() {
    let mut cfg = config(1);
    let mut r = Recorder::new(&cfg);
    let mut job = batch("normal");
    job.res.constraint = Some(Constraint::Has("local".into()));
    r.submit(1, 1001, job);
    r.record(1);
    r.done(11, 1, 0);
    let reservation = Event::Reserved(Box::new(Reservation {
        name: "repair".into(),
        nodes: vec!["n".into()],
        maintenance: true,
        period: Period {
            from: Time(0),
            until: Time(4100),
            every: None,
        },
        ..Reservation::default()
    }));
    r.trace.batches[0].events.push((None, reservation));
    let (a, _) = Archive::read(r.trace, &cfg).unwrap();
    assert_eq!(a.imputed, 1);
    assert_eq!(Policy::run(&a, &cfg).unwrap().starts[&run(1)], Time(4100));
    cfg.nodes[0].features.clear();
    assert!(Policy::run(&a, &cfg).unwrap().starts.is_empty());
}

#[test]
fn saved_association_limits_and_user_charges_follow_each_new_release_once() {
    let mut cfg = config(2);
    cfg.params.accounting.enforce = Enforce {
        associations: true,
        limits: true,
        ..Enforce::default()
    };
    let mut r = Recorder::new(&cfg);
    for op in [
        Op::AddAccounts {
            names: vec!["sci".into()],
            settings: Settings::default(),
        },
        Op::AddUsers {
            names: vec!["alice".into()],
            accounts: vec!["sci".into()],
            partitions: vec![],
            settings: Settings {
                counts: vec![(Count::MaxJobs, Some(1))],
                ..Settings::default()
            },
        },
    ] {
        r.request(
            0,
            0,
            Request::Account {
                op: Box::new(op),
                commit: true,
            },
        );
        r.record(0);
    }
    r.submit(1, 1001, batch("normal"));
    r.submit(1, 1001, batch("normal"));
    r.record(1);
    r.done(5, 1, 0);
    r.done(6, 2, 1);
    let (a, recorded) = Archive::read(r.trace, &cfg).unwrap();
    let played = Policy::run(&a, &cfg).unwrap();
    assert_eq!(played.starts[&run(2)], Time::from_secs(5));
    assert_eq!(played.charges, 2);
    assert_eq!(played.charges, recorded.charges);
    assert_eq!(played.outcomes[JobState::Failed as usize], 1);
    cfg.params.accounting.enforce.limits = false;
    let free = Policy::run(&a, &cfg).unwrap();
    assert_eq!(free.starts[&run(2)], Time::from_secs(1));
    assert_eq!(free.charges, 2);
}

#[test]
fn fractional_gpu_time_uses_stable_names_even_when_reordered() {
    let mut cfg = config(2);
    cfg.nodes[0].devices = vec![DeviceConfig {
        kind: "gpu".into(),
        model: None,
        file: None,
        units: 4,
        shared_as: Some("shard".into()),
    }];
    cfg.gres_types = vec!["gpu".into(), "shard".into()];
    let mut r = Recorder::new(&cfg);
    let mut j = batch("normal");
    j.res.gres.push(GresReq {
        kind: "shard".into(),
        model: None,
        count: 1,
        per: Per::Node,
    });
    r.submit(1, 1001, j);
    r.record(1);
    r.done(5, 1, 0);
    let (a, recorded) = Archive::read(r.trace, &cfg).unwrap();
    cfg.nodes
        .insert(0, NodeConfig::simple("another", 32, 1, 1000));
    let played = Policy::run(&a, &cfg).unwrap();
    assert!((played.gpu_ms - 1000.0).abs() < f64::EPSILON);
    assert!((played.gpu_ms - recorded.gpu_ms).abs() < f64::EPSILON);
    let mut line = String::new();
    played.summary("chosen", &cfg, &a, &mut line).unwrap();
    assert!(line.contains("\t20.000\t"), "{line}");
}

#[test]
fn earlier_start_of_a_withdrawn_job_holds_to_wall_cancellation_without_a_false_success() {
    let mut cfg = config(1);
    let mut r = Recorder::new(&cfg);
    r.submit(1, 1001, batch("normal"));
    r.submit(1, 1002, batch("normal"));
    r.record(1);
    r.request(
        3,
        1002,
        Request::Cancel {
            jobs: vec![JobSel::job(JobId(2))],
            signal: None,
            scope: SignalScope::Full,
        },
    );
    r.record(3);
    r.done(6, 1, 0);
    let (a, _) = Archive::read(r.trace, &cfg).unwrap();
    cfg.nodes[0].cores_per_socket = 2;
    let played = Policy::run(&a, &cfg).unwrap();
    assert_eq!(played.starts[&run(2)], Time::from_secs(1));
    assert_eq!(played.outcomes[JobState::Cancelled as usize], 1);
    let mut line = String::new();
    played.summary("wide", &cfg, &a, &mut line).unwrap();
    assert!(line.contains("\t0.844828\t58.333\t"), "{line}");
}

#[test]
fn unresolved_demand_is_visible_and_pending_until_horizon_is_distinct_from_running() {
    let mut cfg = config(1);
    let mut r = Recorder::new(&cfg);
    r.submit(1, 1001, batch("normal"));
    r.submit(1, 1002, batch("normal"));
    r.record(1);
    r.node(5, NodeTarget::Drain);
    let mut blocked = cfg.clone();
    blocked.partitions[0].state = PartitionState::Down;
    let out = compare(
        r.trace,
        &[("one".into(), cfg.clone()), ("blocked".into(), blocked)],
    )
    .unwrap();
    assert!(
        out.contains("one\t1\t0\t1\t1\t0\t0\t0.500000\t80.000\t-\t1"),
        "{out}"
    );
    assert!(out.contains("blocked\t0\t0\t2\t0"), "{out}");
    cfg.params.first_job = 42;
    let mut trace = workload(&config(1));
    trace.batches.last_mut().unwrap().events.push((
        Some(Time::from_secs(13)),
        Event::Suspended {
            job: JobId(1),
            at: Time::from_secs(13),
            cause: None,
        },
    ));
    assert!(
        compare(trace, &[("candidate".into(), cfg)])
            .unwrap_err()
            .contains("unsupported suspension")
    );
}

#[test]
fn a_prefix_owner_keeps_the_slot_and_charges_only_the_retained_interval() {
    let mut cfg = config(1);
    let mut trace = workload(&cfg);
    for batch in trace.batches.drain(..2) {
        for (_, e) in batch.events {
            trace.initial.apply(&e).unwrap();
        }
    }
    cfg.partitions[1].priority_tier = 3;
    let (a, recorded) = Archive::read(trace, &cfg).unwrap();
    assert_eq!(a.from, Time::from_secs(2));
    let played = Policy::run(&a, &cfg).unwrap();
    assert_eq!(played.starts, recorded.starts);
    assert_eq!(played.starts[&run(2)], Time::from_secs(9));
    assert!(!played.starts.contains_key(&run(1)));
    let mut line = String::new();
    played.summary("prefix", &cfg, &a, &mut line).unwrap();
    assert!(
        line.starts_with("prefix\t2\t3\t0\t0\t8000\t10000\t0.862069\t100.000"),
        "{line}"
    );
}

#[test]
fn a_down_during_an_alternative_grant_finishes_it_once_and_invalidates_its_report() {
    let mut cfg = config(1);
    let mut r = Recorder::new(&cfg);
    r.submit(1, 1001, batch("normal"));
    r.submit(1, 1002, batch("fast"));
    r.record(1);
    r.done(3, 1, 0);
    r.done(10, 2, 0);
    let mut trace = r.trace;
    let changes = |s, admin| {
        (
            Some(Time::from_secs(s)),
            Event::NodeSet {
                node: NodeIdx(0),
                status: purr_core::msg::NodeStatus {
                    admin,
                    reason: None,
                },
                at: None,
            },
        )
    };
    trace.batches[1].events.push(changes(2, NodeAdmin::Down));
    trace.batches[2].events.push(changes(4, NodeAdmin::Up));
    cfg.partitions[1].priority_tier = 3;
    let (a, _) = Archive::read(trace, &cfg).unwrap();
    let played = Policy::run(&a, &cfg).unwrap();
    assert_eq!(played.starts[&run(2)], Time::from_secs(1));
    assert_eq!(played.starts[&run(1)], Time::from_secs(4));
    assert_eq!(played.outcomes[JobState::NodeFail as usize], 1);
    assert_eq!(played.outcomes[JobState::Completed as usize], 1);
}

#[test]
fn a_zero_runtime_wakes_its_dependent_in_the_same_millisecond() {
    let cfg = config(1);
    let mut r = Recorder::new(&cfg);
    let mut j = batch("normal");
    j.hold = true;
    r.submit(1, 1001, j);
    let mut child = batch("fast");
    child.dependency = Some(Dependency {
        all: true,
        terms: vec![DepTerm::AfterOk(JobId(1).into())],
    });
    r.submit(1, 1002, child);
    r.record(1);
    r.request(3, 1001, Request::Release(vec![JobSel::job(JobId(1))]));
    r.record(3);
    r.done(3, 1, 0);
    r.done(4, 2, 0);
    let (a, recorded) = Archive::read(r.trace, &cfg).unwrap();
    let played = Policy::run(&a, &cfg).unwrap();
    assert_eq!(played.starts[&run(2)], Time::from_secs(3));
    assert_eq!(played.starts, recorded.starts);
    assert_eq!(played.outcomes[JobState::Completed as usize], 2);
}

#[test]
fn a_closed_private_wal_supports_both_commands_and_a_torn_copy_stays_torn() {
    use purr_core::news::{News, What};
    use purr_store::{Options, Store};
    use std::{fs, sync::Arc};

    // This fixture owns a fresh writer only while creating the fake archive.
    let root = std::env::temp_dir().join(format!("purr-archived-timeline-{}", std::process::id()));
    fs::create_dir(&root).unwrap();
    let archive = root.join("saved");
    fs::create_dir(&archive).unwrap();
    let (mut store, mut state) = Store::open(&archive, Options::default(), || ()).unwrap();
    store.put_blob(b"private-payload-must-not-be-executed-or-reported");
    for batch in workload(&config(1)).batches {
        let mut projected = vec![];
        let mut events = vec![];
        for (at, event) in batch.events {
            state.apply(&event).unwrap();
            if let Some((what, _)) = What::of(&event, &state) {
                projected.push(Arc::new(News {
                    position: state.applied,
                    at: at.unwrap(),
                    what,
                }));
            }
            store.append(&event);
            events.push(event);
        }
        store.append_news(&events, &state, &projected);
        store.commit();
    }
    drop(store);
    let wal = fs::read_dir(&archive)
        .unwrap()
        .filter_map(Result::ok)
        .find(|e| e.file_name().to_string_lossy().starts_with("wal-"))
        .unwrap()
        .path();
    let before = fs::read(&wal).unwrap();
    let write = |name: &str, tier: u16| {
        let path = root.join(name);
        fs::write(&path,format!("ClusterName=test\nSlurmctldHost=localhost\nNodeName=n CPUs=1 RealMemory=1000\nPartitionName=normal Nodes=n Default=YES PriorityTier=2\nPartitionName=fast Nodes=n PriorityTier={tier}\n")).unwrap();
        path.display().to_string()
    };
    let mut args = vec![
        "--events".into(),
        archive.display().to_string(),
        write("old.conf", 1),
        write("fast.conf", 3),
    ];
    let paired = crate::whatif::command("purr replay", &args).unwrap();
    assert!(paired.contains("same_run_nodes"), "{paired}");
    args.insert(2, "--continuous".into());
    let report = crate::whatif::command("purr replay", &args).unwrap();
    assert!(
        report.contains("old.conf\t3\t3\t0\t0\t8000\t10000"),
        "{report}"
    );
    assert!(
        report.contains("fast.conf\t3\t2\t0\t1\t4000\t5000"),
        "{report}"
    );
    assert!(!report.contains("private-payload"));
    assert_eq!(fs::read(&wal).unwrap(), before);
    // Segments may end in a full MiB of zero fill. Cut into a real frame.
    let damaged = &before[..before.iter().rposition(|byte| *byte != 0).unwrap()];
    fs::write(&wal, damaged).unwrap();
    assert!(crate::whatif::command("purr replay", &args).is_err());
    assert_eq!(fs::read(&wal).unwrap(), damaged);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn sustained_replay_advances_hundreds_of_releases_without_a_factual_reset() {
    const JOBS: u32 = 512;
    let cfg = config(1);
    let mut r = Recorder::new(&cfg);
    for i in 0..JOBS {
        r.submit(1, 1001 + i % 2, batch("normal"));
    }
    r.record(1);
    for id in 1..=JOBS {
        r.done(1 + i64::from(id), id, 0);
    }
    let (a, recorded) = Archive::read(r.trace, &cfg).unwrap();
    let played = Policy::run(&a, &config(2)).unwrap();
    assert_eq!(played.starts.len(), JOBS as usize);
    for id in 1..=JOBS {
        assert_eq!(recorded.starts[&run(id)], Time::from_secs(i64::from(id)));
        assert_eq!(
            played.starts[&run(id)],
            Time::from_secs(i64::from(id.div_ceil(2)))
        );
    }
    assert_eq!(
        played.outcomes[JobState::Completed as usize],
        u64::from(JOBS)
    );
}

#[test]
fn unknown_demand_expires_at_the_grant_and_cannot_satisfy_afterok() {
    let mut cfg = config(1);
    let mut r = Recorder::new(&cfg);
    r.submit(1, 1001, batch("normal"));
    let mut short = batch("normal");
    short.limit = Some(Span::from_secs(2));
    r.submit(1, 1002, short);
    let mut child = batch("normal");
    child.kill_on_invalid_dep = Some(true);
    child.dependency = Some(Dependency {
        all: true,
        terms: vec![DepTerm::AfterOk(JobId(2).into())],
    });
    r.submit(1, 1002, child);
    r.record(1);
    r.done(5, 1, 0);
    let (a, _) = Archive::read(r.trace, &cfg).unwrap();
    cfg.nodes[0].cores_per_socket = 2;
    let played = Policy::run(&a, &cfg).unwrap();
    assert_eq!(played.starts[&run(2)], Time::from_secs(1));
    assert!(!played.starts.contains_key(&run(3)));
    assert_eq!(played.outcomes[JobState::Timeout as usize], 1);
    assert_eq!(played.outcomes[JobState::Cancelled as usize], 1);
}
