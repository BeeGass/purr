//! A store written by the first version of the format, committed beside this file. Whatever
//! changes, it has to keep decoding to exactly this: a snapshot, the log after it and the
//! history. Between them they hold every kind of event and of job change. Everything compared
//! exactly here is copied unchanged from what was written, so only a change of encoding can
//! make a difference.

use std::fs;
use std::path::PathBuf;
use std::sync::Arc;

use purr_core::bits::BitSet;
use purr_core::cluster::{NodeAdmin, PartitionState};
use purr_core::event::{Event, NameKind};
use purr_core::ids::{BlobId, GresIdx, JobId, NodeIdx, PartIdx, Run};
use purr_core::job::{
    Alloc, ArrayTask, CountAlloc, DeviceAlloc, EndCause, Ending, Exit, Hold, Job, JobState,
    Machine, NodeAlloc, NodeEnd, Reason, Step, StepId, Tail, Usage,
};
use purr_core::msg::{FoundGpu, Hardware, JobChange, NodeReason, NodeStatus, Report};
use purr_core::reserve::{Period, Reservation};
use purr_core::scope::{Cost, End, Limits};
use purr_core::spec::{
    ArraySpec, Constraint, Cred, DepTerm, Dependency, GresReq, JobKind, JobSpec, MemReq, Per,
    Resources, Stdio, TaskOptions, TaskRange, WarnSignal,
};
use purr_core::state::State;
use purr_core::time::{Span, Time};
use purr_store::{Options, Store};
use tempfile::tempdir;

use crate::history::job;
use crate::world::*;

const SCRIPT: &[u8] = b"#!/bin/sh\necho fixture\n";
const ENV_A: &[u8] = b"PATH=/usr/bin\0LANG=C\0";
const ENV_B: &[u8] = b"PATH=/bin\0";
const LAYOUT: &str = "cores=8 gpu=a,b";

fn fixture() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/store/fixture-v1")
}

#[test]
fn the_committed_fixture_still_decodes() {
    let dir = tempdir().expect("a directory");
    copy(&fixture(), dir.path());
    assert_eq!(files(dir.path(), "snap-", ".bin").len(), 1);
    assert_eq!(files(dir.path(), "wal-", ".log").len(), 1);
    assert_eq!(files(dir.path(), "history-", ".idx").len(), 1);
    let (store, state) = open(dir.path(), options(u64::MAX));
    let versions = file_versions(dir.path(), "wal-", ".log");
    assert!(
        versions.contains(&1),
        "the earlier log is kept for recovery"
    );
    assert!(versions.contains(&6), "new events go to a format 6 log");
    assert_eq!(versions.len(), 2);
    assert_eq!(state.applied, 50);
    assert_eq!(state.node_names, ["n1", "n2"]);
    assert_eq!(state.part_names, ["batch"]);
    assert_eq!(state.gres_names, ["gpu"]);
    assert_eq!(state.nodes[0].epoch, [7; 16]);
    assert_eq!(state.nodes[0].layout, LAYOUT);
    assert_eq!(state.nodes[0].hardware.as_deref(), Some(&hardware()));
    assert_eq!(state.nodes[1].status, drained());
    assert_eq!(state.part_states, [Some(PartitionState::Down)]);
    assert_eq!(state.next_job, 7);
    assert_eq!(state.arrays[&JobId(1)].max_running, Some(1));
    assert_eq!(state.outcomes[&JobId(4)].state, JobState::Cancelled);
    let reservations: Vec<&Reservation> = state.reservations.values().collect();
    assert_eq!(reservations, [&reservation("kept")]);

    let ids: Vec<u32> = state.jobs.iter().map(|j| j.id.0).collect();
    assert_eq!(ids, [1, 2, 3, 5, 6]);
    let get = |id| state.jobs.get(JobId(id)).expect("a job");
    let first = get(1);
    assert_eq!((first.state, first.attempt), (JobState::Pending, 1));
    assert_eq!(first.hold, Some(Hold::User));
    let script = first.spec.script.expect("a script");
    assert_eq!(*first.spec, *spec("array", Some(script), first.spec.env));
    assert_eq!(store.blob(script).expect("kept"), SCRIPT);
    assert_eq!(store.blob(first.spec.env).expect("kept"), ENV_A);
    assert_eq!((get(2).hold, get(2).priority), (Some(Hold::Admin), 5));
    let third = get(3);
    assert_eq!(third.state, JobState::Running);
    assert_eq!(third.alloc, Some(alloc()));
    assert_eq!(third.limit, Span::from_mins(120));
    assert_eq!((third.priority, third.priority_fixed), (77, true));
    assert_eq!(third.spec.name, "renamed");
    assert_eq!(third.spec.nice, 5);
    assert_eq!(third.spec.comment.as_deref(), Some("why"));
    assert_eq!(third.spec.begin, Some(Time(99_000)));
    assert_eq!(third.spec.dependency, Some(dependency()));
    assert_eq!(third.spec.requeue, Some(true));
    assert_eq!(third.spec.res.reservation.as_deref(), Some("kept"));
    assert_eq!(store.blob(get(5).spec.env).expect("kept"), ENV_B);
    let sixth = get(6);
    assert_eq!(*sixth.spec, everything(sixth.spec.env));
    assert_eq!(
        (sixth.limit, sixth.uncut),
        (Span::from_mins(30), Some(Span::from_mins(60)))
    );
    assert_eq!(sixth.tail.as_deref(), Some(&tail()));
    assert_eq!(sixth.machines, [Arc::new(machine())]);
    let keys: Vec<(u32, JobId, &str)> = state.keys.iter().collect();
    assert_eq!(keys, [(1000, JobId(6), "key")]);

    let outer = state.scopes.get(1000, "a").expect("a scope");
    assert_eq!((outer.opened, &outer.limits), (Time(500), &limits()));
    assert_eq!((outer.spent, outer.failed), (cost(), 1));
    assert_eq!((outer.in_a_row, outer.stopped), (0, false));
    let inner = state.scopes.get(1000, "a/b").expect("a scope");
    assert_eq!(inner.ended, Some((End::Won(JobId(6)), Time(21_000))));
    let failure = inner.last_failure.as_ref().expect("it failed");
    let failed = Exit { code: 3, signal: 0 };
    assert_eq!(
        (failure.job, failure.state, failure.exit),
        (JobId(6), JobState::Failed, failed)
    );
    assert!(state.scopes.get(1000, "c").is_none());

    let mut expected = vec![requeued_record(), full_record()];
    expected.extend((100..130).map(filler));
    assert_eq!(stored_records(&store).expect("history"), expected);

    // Whoever reads the old files must also be able to go on from them.
    let mut store = store;
    store.append(&Event::Held {
        job: JobId(2),
        hold: None,
    });
    store.append_history(get(2));
    let ticket = store.commit();
    wait(&store, ticket);
    drop(store);
    assert_eq!(file_versions(dir.path(), "history-", ".log"), [1, 6]);
    let (store, after) = open(dir.path(), options(u64::MAX));
    assert_eq!(after.applied, 51);
    assert_eq!(after.jobs.get(JobId(2)).expect("job 2").hold, None);
    assert_eq!(stored_records(&store).expect("history").len(), 33);
}

#[test]
fn each_earlier_format_can_be_recovered_and_continued() {
    for version in 2..6 {
        let dir = tempdir().expect("a directory");
        copy(&fixture(), dir.path());
        set_file_version(dir.path(), version);
        let (mut store, before) = open(dir.path(), options(u64::MAX));
        assert_eq!(before.applied, 50, "format {version}");
        store.append(&Event::Held {
            job: JobId(2),
            hold: None,
        });
        let ticket = store.commit();
        wait(&store, ticket);
        drop(store);
        let (_, after) = open(dir.path(), options(u64::MAX));
        assert_eq!(after.applied, 51, "format {version}");
        assert!(file_versions(dir.path(), "wal-", ".log").contains(&6));
    }
}

fn set_file_version(dir: &std::path::Path, version: u32) {
    for path in [
        files(dir, "snap-", ".bin"),
        files(dir, "wal-", ".log"),
        files(dir, "history-", ".log"),
        files(dir, "history-", ".idx"),
    ]
    .concat()
    {
        let mut bytes = fs::read(&path).expect("store file");
        bytes[4..8].copy_from_slice(&version.to_le_bytes());
        let crc = crc32c::crc32c(&bytes[..20]);
        bytes[20..24].copy_from_slice(&crc.to_le_bytes());
        fs::write(path, bytes).expect("changed fixture version");
    }
}

fn file_versions(dir: &std::path::Path, prefix: &str, suffix: &str) -> Vec<u32> {
    let mut versions: Vec<u32> = files(dir, prefix, suffix)
        .iter()
        .map(|path| {
            let bytes = fs::read(path).expect("store file");
            u32::from_le_bytes(bytes[4..8].try_into().expect("format version"))
        })
        .collect();
    versions.sort_unstable();
    versions
}

// --- what was written --------------------------------------------------------------------

fn spec(name: &str, script: Option<BlobId>, env: BlobId) -> Arc<JobSpec> {
    Arc::new(JobSpec {
        kind: script.map_or(JobKind::Run, |_| JobKind::Batch),
        name: name.into(),
        cred: Cred {
            uid: 1000,
            gid: 100,
            groups: vec![100, 27],
        },
        script,
        env,
        argv: vec!["job".into()],
        script_path: script.map_or_else(String::new, |_| "/home/user/array.sh".into()),
        cwd: "/home/user".into(),
        array: script.map(|_| ArraySpec {
            ranges: vec![TaskRange {
                first: 0,
                last: 2,
                step: 1,
            }],
            max_running: Some(2),
        }),
        ..JobSpec::default()
    })
}

/// A job that says everything there is to say.
fn everything(env: BlobId) -> JobSpec {
    let gres = GresReq {
        kind: "gpu".into(),
        model: Some("a".into()),
        count: 2,
        per: Per::Task,
    };
    let has = |feature: &str| Constraint::Has(feature.into());
    let either = Constraint::Any(vec![has("x"), Constraint::Not(Box::new(has("y")))]);
    JobSpec {
        partitions: vec!["batch".into()],
        res: Resources {
            min_nodes: 1,
            max_nodes: Some(3),
            ntasks: Some(4),
            ntasks_per_node: Some(5),
            cpus_per_task: Some(6),
            one_thread_per_core: true,
            mem: Some(MemReq::PerGpu(7)),
            gres: vec![gres],
            exclusive: true,
            constraint: Some(Constraint::All(vec![either, has("z")])),
            nodelist: vec!["n1".into()],
            exclude: vec!["n2".into()],
            reservation: Some("kept".into()),
        },
        limit: Some(Span::from_mins(60)),
        stdio: Stdio {
            stdin: Some("in".into()),
            stdout: Some("out".into()),
            stderr: Some("err".into()),
            append: Some(true),
        },
        tasks: TaskOptions {
            label: true,
            unbuffered: true,
            pty: Some((24, 80)),
            kill_on_bad_exit: true,
            overcommit: true,
        },
        umask: 0o027,
        rlimits: vec![(7, 1024)],
        begin: Some(Time(3)),
        dependency: Some(dependency()),
        kill_on_invalid_dep: Some(true),
        requeue: Some(false),
        nice: -3,
        warn: Some(WarnSignal {
            signal: 10,
            before: Span::from_secs(60),
            batch_only: true,
        }),
        comment: Some("all of it".into()),
        account: Some("physics".into()),
        submit_line: "sbatch everything".into(),
        submit_host: "login".into(),
        scope: Some("a/b".into()),
        key: Some("key".into()),
        labels: vec![("commit".into(), "1f3a".into())],
        tail: 100,
        tied: true,
        throwaway: true,
        ..JobSpec::clone(&spec("everything", None, env))
    }
}

fn limits() -> Limits {
    Limits {
        gpu: Some(Span::from_mins(1)),
        cpu: Some(Span::from_mins(2)),
        jobs: Some(3),
        rate: Some(4),
        failures: Some(1),
        lease: Some(Span::from_mins(6)),
        first_wins: true,
        partitions: vec!["batch".into()],
    }
}

fn cost() -> Cost {
    Cost {
        gpu: Span(70),
        cpu: Span(80),
    }
}

fn reservation(name: &str) -> Reservation {
    Reservation {
        name: name.into(),
        period: Period {
            from: Time(1_000_000),
            until: Time(2_000_000),
            every: Some(Span::from_mins(60)),
        },
        nodes: vec!["n1".into(), "n2".into()],
        uids: vec![1000],
        gids: vec![100],
        maintenance: true,
    }
}

fn tail() -> Tail {
    Tail {
        text: b"bye\n".to_vec(),
        bytes: 100,
    }
}

/// What the records of jobs say about [`hardware`].
fn machine() -> Machine {
    Machine {
        cpu: "Some CPU".into(),
        gpus: vec!["A100".into()],
        driver: "1.2".into(),
        kernel: "6.0".into(),
    }
}

fn hardware() -> Hardware {
    Hardware {
        sockets: 1,
        cores_per_socket: 8,
        threads_per_core: 2,
        mem_mb: 32_000,
        tmp_mb: 500,
        caches: vec![BitSet::first(8)],
        gpus: vec![FoundGpu {
            file: "/dev/nvidia0".into(),
            model: "A100".into(),
            mem_mb: 40_960,
            cores: BitSet::first(8),
            links: vec![0, 3],
        }],
        os: "6.0".into(),
        arch: "x86_64".into(),
        booted: Time(1),
        cpu: "Some CPU".into(),
        gpu_driver: "1.2".into(),
        ..Hardware::default()
    }
}

fn drained() -> NodeStatus {
    NodeStatus {
        admin: NodeAdmin::Drain,
        reason: Some(NodeReason {
            text: "disk".into(),
            uid: 3,
            at: Time(2000),
            silent: true,
        }),
    }
}

fn alloc() -> Arc<Alloc> {
    Arc::new(Alloc {
        nodes: vec![NodeAlloc {
            node: NodeIdx(0),
            cores: BitSet::first(2),
            cpus: 4,
            mem_mb: 1000,
            tasks: 1,
            devices: vec![DeviceAlloc {
                kind: GresIdx(0),
                device: 1,
                units: 2,
            }],
            counts: vec![CountAlloc {
                kind: GresIdx(0),
                item: 1,
                units: 3,
            }],
        }],
        guest: true,
        grace: Span(25_000),
    })
}

fn usage() -> Usage {
    Usage {
        user_us: 5,
        sys_us: 6,
        max_rss_kb: 7,
        mem_peak_kb: 8,
        read_bytes: 9,
        write_bytes: 10,
        gpu_mem_mb: 11,
        gpu_us: 12,
        gpu_slowed_us: 13,
        gpu_mhz: 14,
    }
}

fn step() -> Step {
    Step {
        id: StepId::Num(2),
        name: "step".into(),
        start: Time(12_000),
        end: Time(16_000),
        exit: Exit {
            code: 1,
            signal: 15,
        },
        state: JobState::Cancelled,
        tasks: 3,
        cpus: 4,
        nodes: 1,
        usage: usage(),
    }
}

fn dependency() -> Dependency {
    Dependency {
        all: true,
        terms: vec![DepTerm::AfterOk(JobId(1).into()), DepTerm::Singleton],
    }
}

/// A record with every field away from its default.
fn full_record() -> Job {
    Job {
        array: Some(ArrayTask {
            base: JobId(3),
            task: 7,
        }),
        state: JobState::Cancelled,
        ending: Some(Ending {
            cause: EndCause::Released(Exit { code: 4, signal: 0 }),
            since: Time(13),
        }),
        reason: Reason::ClientGone,
        note: Some("bye".into()),
        hold: Some(Hold::User),
        priority: 14,
        priority_fixed: true,
        eligible: Time(15),
        launch_failures: 2,
        alloc: Some(alloc()),
        active: BitSet::first(1),
        exit: Exit {
            code: 0,
            signal: 15,
        },
        cancelled_by: Some(1000),
        usage: usage(),
        steps: vec![step()],
        node_end: NodeEnd::ShardLimit,
        suspended: Some(Time(16)),
        suspended_for: Span(17),
        spec: Arc::new(everything(BlobId([9; 16]))),
        uncut: Some(Span(18)),
        tail: Some(Arc::new(tail())),
        machines: vec![Arc::new(machine())],
        ..job(4, 0, 1000, "interactive", 16_000)
    }
}

fn requeued_record() -> Job {
    Job {
        state: JobState::NodeFail,
        ..job(1, 0, 1000, "array", 20_000)
    }
}

/// Enough of these fill a history segment.
fn filler(id: u32) -> Job {
    job(id, 0, 1001, "filler", 17_000)
}

/// The store being written, and the state that goes with it.
struct Writer {
    store: Store,
    state: State,
}

impl Writer {
    fn event(&mut self, event: Event) {
        self.state.apply(&event).expect("applies");
        self.store.append(&event);
    }

    fn commit(&mut self) {
        let ticket = self.store.commit();
        wait(&self.store, ticket);
    }
}

fn started(job: u32, cut: Option<Span>) -> Event {
    Event::Started {
        run: Run {
            job: JobId(job),
            attempt: 0,
        },
        part: PartIdx(0),
        alloc: alloc(),
        eligible: Time(10_000),
        at: Time(12_000),
        cut,
    }
}

fn done(job: u32) -> Event {
    Event::NodeDone {
        rank: 0,
        report: Box::new(Report {
            run: Run {
                job: JobId(job),
                attempt: 0,
            },
            end: NodeEnd::Ended,
            exit: Exit {
                code: 0,
                signal: 15,
            },
            note: Some("bye".into()),
            usage: usage(),
            steps: vec![step()],
            tail: Some(tail()),
        }),
        at: Time(16_000),
    }
}

/// Writes the fixture. It refuses to touch one that is there: a new format gets a new one.
#[test]
#[ignore = "writes the fixture of a new format version"]
fn write_the_fixture() {
    let dir = fixture();
    assert!(
        !dir.exists(),
        "{} exists and must not change",
        dir.display()
    );
    // One byte of log is enough for a snapshot, and history segments are small.
    let open = Options {
        sync: false,
        snapshot_after: 1,
    };
    let (store, state) = Store::open(&dir, open, || ()).expect("opens");
    let mut w = Writer { store, state };
    w.event(Event::Named(NameKind::Node, vec!["n1".into(), "n2".into()]));
    w.event(Event::Named(NameKind::Partition, vec!["batch".into()]));
    w.event(Event::Named(NameKind::Gres, vec!["gpu".into()]));
    w.event(Event::NodeSeen {
        node: NodeIdx(0),
        hardware: Arc::new(hardware()),
        epoch: [7; 16],
        at: Time(1000),
    });
    w.event(Event::NodeSet {
        node: NodeIdx(1),
        status: drained(),
    });
    w.event(Event::PartitionSet {
        part: PartIdx(0),
        state: PartitionState::Down,
    });
    w.event(Event::Layouts(vec![(NodeIdx(0), LAYOUT.into())]));
    for (path, limits) in [("a", limits()), ("a/b", Limits::default()), ("c", limits())] {
        w.event(Event::ScopeOpened {
            uid: 1000,
            path: path.into(),
            limits: Box::new(limits),
            at: Time(500),
        });
    }
    for name in ["kept", "gone"] {
        w.event(Event::Reserved(Box::new(reservation(name))));
    }
    w.commit();
    let script = w.store.put_blob(SCRIPT);
    let env = w.store.put_blob(ENV_A);
    let submitted = |first, spec, tasks: &[u32]| Event::Submitted {
        first: JobId(first),
        spec,
        tasks: tasks.to_vec(),
        parts: vec![PartIdx(0)],
        limit: Span::from_mins(60),
        priority: 100,
        at: Time(10_000),
    };
    w.event(submitted(1, spec("array", Some(script), env), &[0, 1, 2]));
    w.event(submitted(4, spec("interactive", None, env), &[]));
    w.commit();
    w.event(started(1, None));
    // Still running at the end, with its counted resources.
    w.event(started(3, None));
    w.event(started(4, None));
    w.event(Event::Suspended {
        job: JobId(4),
        at: Time(13_000),
    });
    w.event(Event::Resumed {
        job: JobId(4),
        at: Time(14_000),
    });
    w.commit();
    let run = Run {
        job: JobId(4),
        attempt: 0,
    };
    w.event(Event::Ending {
        run,
        cause: EndCause::Cancelled(1000),
        at: Time(15_000),
    });
    w.event(done(4));
    w.event(Event::Finished {
        run,
        state: JobState::Cancelled,
        exit: Exit::default(),
        reason: Reason::None,
        by: Some(1000),
        at: Time(16_000),
    });
    w.store.append_history(&full_record());
    w.commit();
    w.event(Event::Held {
        job: JobId(2),
        hold: Some(Hold::Admin),
    });
    w.event(Event::Reprioritized(vec![(JobId(2), 5), (JobId(3), 6)]));
    for id in 100..130 {
        w.store.append_history(&filler(id));
    }
    w.commit();
    w.store.maybe_snapshot(&w.state);

    let changes = [
        JobChange::Name("renamed".into()),
        JobChange::Limit(Span::from_mins(120)),
        JobChange::Priority(77),
        JobChange::Nice(5),
        JobChange::Comment(Some("why".into())),
        JobChange::Begin(Time(99_000)),
        JobChange::Dependency(Some(dependency())),
        JobChange::Partitions(vec!["batch".into()]),
        JobChange::Requeue(true),
        JobChange::Throttle(1),
        JobChange::Reservation(Some("kept".into())),
    ];
    for change in changes {
        let parts = matches!(change, JobChange::Partitions(_)).then(|| vec![PartIdx(0)]);
        w.event(Event::Changed {
            job: JobId(3),
            change,
            parts,
        });
    }
    w.commit();
    let run = Run {
        job: JobId(1),
        attempt: 0,
    };
    let cause = EndCause::Requeue { hold: true };
    w.event(Event::Ending {
        run,
        cause,
        at: Time(18_000),
    });
    w.event(done(1));
    w.store.append_history(&requeued_record());
    w.event(Event::Requeued {
        run,
        hold: Some(Hold::User),
        reason: Reason::None,
        launch_failures: 0,
        at: Time(20_000),
    });
    w.commit();
    w.event(Event::Purged(vec![JobId(4)]));
    let env_b = w.store.put_blob(ENV_B);
    w.event(submitted(5, spec("late", None, env_b), &[]));
    w.commit();
    // One that fails in a scope, and what becomes of the scopes.
    w.event(submitted(6, Arc::new(everything(env_b)), &[]));
    w.event(started(6, Some(Span::from_mins(30))));
    w.event(done(6));
    w.event(Event::ScopeSpent {
        job: JobId(6),
        cost: cost(),
    });
    w.event(Event::Finished {
        run: Run {
            job: JobId(6),
            attempt: 0,
        },
        state: JobState::Failed,
        exit: Exit { code: 3, signal: 0 },
        reason: Reason::NonZeroExitCode,
        by: None,
        at: Time(20_500),
    });
    w.event(Event::ScopeResumed {
        uid: 1000,
        path: "a".into(),
    });
    for (path, why) in [("a/b", End::Won(JobId(6))), ("c", End::Stopped(1000))] {
        w.event(Event::ScopeEnded {
            uid: 1000,
            path: path.into(),
            why,
            at: Time(21_000),
        });
    }
    w.event(Event::ScopesForgotten {
        uid: 1000,
        paths: vec!["c".into()],
    });
    w.event(Event::Unreserved("gone".into()));
    w.commit();
    drop(w);
    // Without the zeros that make room for what would follow.
    let log = newest(&dir, "wal-", ".log");
    cut(&log, used(&log));
    fs::remove_file(dir.join("lock")).expect("removes");
}
