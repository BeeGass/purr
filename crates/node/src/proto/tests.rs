//! Tests that what is written today, in the spool and to shepherds, can be read later.

use super::*;
use purr_core::job::{Step, StepId, Tail, Usage};
use purr_core::time::Time;

const RUN: Run = Run {
    job: JobId(7),
    attempt: 1,
};

fn report() -> Report {
    Report {
        run: RUN,
        trace: None,
        end: NodeEnd::TimeLimit,
        exit: Exit {
            code: 0,
            signal: 15,
        },
        note: Some("n".into()),
        usage: Usage {
            user_us: 1,
            sys_us: 2,
            max_rss_kb: 3,
            mem_peak_kb: 4,
            read_bytes: 5,
            write_bytes: 6,
            gpu_mem_mb: 300,
            gpu_us: 9,
            ..Usage::default()
        },
        steps: vec![Step {
            id: StepId::Num(2),
            name: "s".into(),
            start: Time(1000),
            end: Time(2000),
            exit: Exit { code: 3, signal: 0 },
            state: purr_core::job::JobState::Failed,
            tasks: 4,
            cpus: 8,
            nodes: 1,
            usage: Usage::default(),
        }],
        tail: Some(Tail {
            text: b"t".to_vec(),
            bytes: 9,
        }),
    }
}

/// What shepherds from before protocol 4 leave in the spool. Fixed bytes also
/// cover a nested step, its usage, and an output tail after the new fields.
#[rustfmt::skip]
const REPORT: &[u8] = &[
    b'p', b'u', b'r', b'r', 1, 7, 0, 0, 0, 1, 0, 0, 0, 1, 0, 15,
    7, 1, 1, 0, 15, 1, 1, b'n', 1, 2, 3, 4, 5, 6, 172, 2, 9, 0, 0,
    1, 1, 2, 1, b's', 208, 15, 160, 31, 3, 0, 5, 4, 8, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    1, 1, b't', 9,
];

#[test]
fn a_report_written_today_can_always_be_read() {
    assert_eq!(decode_report(REPORT), Some(report()));
    let current = encode_report(&report());
    assert_eq!(current[4], 2);
    assert_eq!(decode_report(&current), Some(report()));
    for (bytes, version) in [(REPORT, 2), (&current[..], 1), (&current[..], 99)] {
        let mut broken = bytes.to_vec();
        broken[4] = version;
        let read = decode_report(&broken).unwrap();
        assert_eq!(
            (read.run, read.end, read.exit.signal),
            (RUN, NodeEnd::TimeLimit, 15)
        );
        assert_eq!(read.steps, []);
    }
}

#[test]
fn a_report_of_another_version_keeps_its_result() {
    // A longer report than this version knows, and a damaged one.
    let longer = [REPORT, &[9, 9, 9]].concat();
    let cut = &REPORT[..20];
    for bytes in [&longer[..], cut] {
        let got = decode_report(bytes).unwrap();
        assert_eq!((got.run, got.end), (RUN, NodeEnd::TimeLimit), "{got:?}");
        assert_eq!(got.exit.signal, 15);
    }
    assert_eq!(decode_report(b"nonsense"), None);
    assert_eq!(decode_report(b""), None);
}

#[test]
fn every_end_has_a_code_of_its_own() {
    for code in 0..=9 {
        assert_eq!(end_code(end_of(code)), code);
    }
    assert_eq!(end_of(200), NodeEnd::Ended);
}

/// Orders in the present format, as a shepherd of this version receives them.
#[test]
fn orders_written_today_can_always_be_read() {
    let end = [0, 3, 7, 1, 2, 232, 7];
    let order = ToShepherd::Control(CtlMsg::End {
        run: RUN,
        cause: purr_core::job::EndCause::Cancelled(1000),
    });
    let envelope = Envelope {
        fds: 0,
        body: end.to_vec(),
    };
    assert_eq!(envelope.open(), Some(order));
    let client = ToShepherd::Client {
        knock: Box::new(Knock::Attach(RUN)),
        cred: Cred {
            uid: 1000,
            gid: 100,
            groups: vec![100],
        },
        vouched: true,
        received: vec![5],
    };
    let bytes = [1, 0, 7, 1, 232, 7, 100, 1, 100, 1, 1, 5];
    assert_eq!(client.envelope(3).body, bytes);
    assert_eq!(client.envelope(3).fds, 3);
    let used = ToShepherd::GpuUse(vec![CardUse {
        device: 1,
        mem_mb: 1000,
        used_mb: 10,
        busy: Some(5),
        slowed: true,
        clock: 300,
    }]);
    assert_eq!(
        used.envelope(0).body,
        [2, 1, 1, 232, 7, 10, 1, 5, 1, 172, 2]
    );
    assert_eq!(ToShepherd::Pause(true).envelope(0).body, [3, 1]);
    assert_eq!(ToShepherd::Leave.envelope(0).body, [4]);
    let unknown = Envelope {
        fds: 1,
        body: vec![200, 1],
    };
    assert_eq!(unknown.open(), None);
}

#[test]
fn facts_and_the_shepherd_file_read_back() {
    let facts = Facts {
        owner: 1000,
        gpu_policy: Some("config-1".into()),
        guest: true,
        cooperative: true,
        came: 1_700_000_000_000,
        cards: vec![HeldCard {
            device: 1,
            units: 24,
            of: 96,
            file: "/dev/nvidia0".into(),
        }],
        nodes: vec![
            ("n1".into(), "10.0.0.1".into()),
            ("n2".into(), "node two".into()),
        ],
    };
    assert_eq!(Facts::read(&facts.write()), Some(facts.clone()));
    let newer = format!("{}colour blue\n", facts.write());
    assert_eq!(Facts::read(&newer), Some(facts));
    assert_eq!(Facts::read("colour blue\n"), None);
    // What an earlier version wrote.
    let old = Facts::read("owner 7\n").unwrap();
    assert!(!old.cooperative);
    assert_eq!((old.owner, old.guest, old.cards.len()), (7, false, 0));
    let mut watching = Watching {
        pid: 42,
        group: Some("/sys/fs/cgroup/job_1".into()),
        ending: false,
        measured: true,
    };
    assert_eq!(Watching::read(&watching.write()), watching);
    watching.ending = true;
    assert_eq!(Watching::read(&watching.write()), watching);
    assert_eq!(Watching::read(""), Watching::default());
}
