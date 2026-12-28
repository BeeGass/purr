use std::sync::Arc;

use purr_core::cluster::NodeAdmin;
use purr_core::ids::JobId;
use purr_core::job::{DeviceAlloc, Job, JobState, Reason};
use purr_core::msg::{
    FoundGpu, GpuMem, GpuReport, GpuState, GpuUse, JobSel, NodeReason, NodeStatus,
};
use purr_core::spec::TaskRange;
use purr_core::time::{Span, Time};
use purr_core::view::ClusterView;

use super::data::shot;
use super::draw::screen;
use super::keys::{Key, read};
use super::model::{Action, Ask, Command, Detail, Model, Screen, Used};
use super::output;
use crate::facts::People;
use crate::facts::fixture::{self, NOW};
use crate::nodes::fixture as node_fixture;

/// A running job of alice with a GPU on `n2`, a waiting one of bob's with an expected start,
/// three tasks of an array, and `n1` drained.
fn scene() -> Model {
    let mut train = fixture::job(1, JobState::Running);
    fixture::start(&mut train, 1, NOW - 1000);
    let alloc = Arc::make_mut(train.alloc.as_mut().expect("an allocation"));
    alloc.nodes[0].devices = vec![DeviceAlloc {
        kind: purr_core::ids::GresIdx(0),
        device: 0,
        units: 96,
    }];
    let mut sweep = fixture::job(2, JobState::Pending);
    let spec = Arc::make_mut(&mut sweep.spec);
    spec.name = "sweep".into();
    spec.cred.uid = 1001;
    sweep.reason = Reason::Resources;
    let tasks: Vec<Job> = (1..=3).map(|t| fixture::task(10, t)).collect();
    let mut jobs = vec![train.clone(), sweep];
    jobs.extend(tasks);
    let mut view = fixture::view(jobs);
    view.planned = vec![(JobId(2), Time::from_secs(NOW + 1500))];

    let mut n1 = node_fixture::node(0, 0);
    n1.status = NodeStatus {
        admin: NodeAdmin::Drain,
        reason: Some(NodeReason {
            text: "bad fan".into(),
            uid: 0,
            at: Time::from_secs(NOW - 3600),
            silent: false,
        }),
    };
    let mut n2 = node_fixture::node(1, 4);
    n2.alloc_devices = vec![96];
    let hardware = Arc::make_mut(n2.hardware.as_mut().expect("hardware"));
    hardware.gpus = vec![FoundGpu {
        file: "/dev/nvidia0".into(),
        mem_mb: 40_960,
        ..FoundGpu::default()
    }];
    n2.gpus = Some(Box::new(GpuReport {
        devices: vec![Some(GpuState {
            mem_mb: 40_960,
            used_mb: 20_480,
            owners: 52,
            guests: 0,
            ..GpuState::default()
        })],
        runs: vec![GpuUse {
            run: train.run(),
            memory: vec![GpuMem {
                device: 0,
                used_mb: 20_480,
                peak_mb: 20_480,
            }],
            busy: 98,
            idle: Span(0),
            frozen: false,
        }],
    }));
    let cluster = ClusterView {
        name: "test".into(),
        nodes: vec![n1, n2],
        ..ClusterView::default()
    };
    let people = People::of(&[(0, "root"), (1000, "alice"), (1001, "bob")]);
    let mut model = Model {
        shot: shot(&view, &cluster, Some(&fixture::config()), &people),
        ..Model::default()
    };
    model.used.insert(
        train.run(),
        Used {
            cores: Some(3.4),
            mem_mb: 5 * 1024,
        },
    );
    model.settle();
    model
}

fn lines(model: &Model, width: usize, height: usize) -> Vec<String> {
    let drawn = screen(model, width, height, Time::from_secs(NOW));
    assert_eq!(drawn.len(), height);
    let texts: Vec<String> = drawn.iter().map(super::draw::Line::text).collect();
    for line in &texts {
        assert!(line.chars().count() <= width, "too wide: {line:?}");
    }
    texts
}

fn clock(at: i64) -> String {
    let local = purr_sys::localtime::local(at);
    format!("{:02}:{:02}:{:02}", local.hour, local.minute, local.second)
}

#[test]
fn the_queue_the_gpus_and_the_nodes_fit_in_80_by_24() {
    let drawn = lines(&scene(), 80, 24);
    let title = &drawn[0];
    let counts = " purr top  test  1 running  4 waiting  cpus 4/32  mem 4G/64G  gpus 1/1";
    assert!(title.starts_with(counts), "{title}");
    assert!(title.ends_with(&clock(NOW)), "{title}");
    let queue = [
        "       JOB USER  NAME  ST      TIME     CPU      MEMORY",
        ">        1 alice train R      43:20   3.4/4       5G/8G  n2 gpu 98% 20G",
        "         2 bob   sweep PD  in 25:00       4          8G  (Resources)",
        "  10_[1-3] alice train PD                 4          8G  (None)",
    ];
    assert_eq!(&drawn[1..5], queue);
    let since = clock(NOW - 3600);
    let below = [
        "GPUs".to_owned(),
        " n2:0  [############............]  52%  [######......] 20/40G  alice:train".to_owned(),
        "Out of service".to_owned(),
        format!(" n1  drained: bad fan  (root, {since})"),
    ];
    assert_eq!(&drawn[19..23], below);
    let keys = "q quit  enter job  c cancel  h hold  r release  / filter  m mine  g gpus";
    assert!(drawn[23].starts_with(keys), "{}", drawn[23]);
}

#[test]
fn it_narrows_and_it_does_not_break_when_small() {
    let model = scene();
    for (width, height) in [(40, 8), (60, 12), (120, 40), (39, 24), (80, 7), (1, 1)] {
        lines(&model, width, height);
    }
    assert_eq!(lines(&model, 30, 4)[0], "the window is too small");
}

#[test]
fn the_keys_move_filter_and_ask_before_they_act() {
    let mut model = scene();
    let press = |model: &mut Model, key| model.key(key, 1000);
    assert_eq!(model.current().expect("a job").id, JobId(1));
    press(&mut model, Key::Down);
    press(&mut model, Key::Char('j'));
    press(&mut model, Key::Down);
    assert_eq!(model.current().expect("a job").id, JobId(11), "the last");
    // The same job stays chosen when lines change.
    press(&mut model, Key::Up);
    assert_eq!(model.current().expect("a job").id, JobId(2));
    model.shot.rows.remove(0);
    model.settle();
    assert_eq!(model.current().expect("a job").id, JobId(2));

    // Only what passes the filter is shown, and the choice stays within it.
    press(&mut model, Key::Char('/'));
    for c in "u:al".chars() {
        press(&mut model, Key::Char(c));
    }
    assert_eq!(model.ask, Some(Ask::Filter("u:al".into())));
    assert_eq!(model.visible().len(), 1);
    press(&mut model, Key::Enter);
    assert!(model.ask.is_none());
    assert_eq!(model.filter, "u:al");
    assert_eq!(model.current().expect("a job").label, "10_[1-3]");
    press(&mut model, Key::Esc);
    assert_eq!(model.visible().len(), 2);
    // Everybody's, or only the own.
    press(&mut model, Key::Char('m'));
    assert_eq!(model.visible().len(), 1);
    press(&mut model, Key::Char('m'));

    // Nothing happens without a yes.
    press(&mut model, Key::Home);
    assert_eq!(press(&mut model, Key::Char('c')), None);
    let asked = model.ask.clone();
    let Some(Ask::Confirm(_, question)) = asked else {
        panic!("{asked:?}");
    };
    assert_eq!(question, "Cancel job 2 (sweep)? [y/N]");
    assert_eq!(press(&mut model, Key::Char('n')), None);
    assert!(model.ask.is_none());
    press(&mut model, Key::Char('h'));
    assert_eq!(
        press(&mut model, Key::Char('y')),
        Some(Command::Act(Action::Hold(JobSel::job(JobId(2)))))
    );
    // Tasks of an array that are shown together are one thing to do something to.
    press(&mut model, Key::Down);
    press(&mut model, Key::Char('r'));
    let tasks = JobSel {
        job: JobId(10),
        tasks: Some(vec![TaskRange {
            first: 1,
            last: 3,
            step: 1,
        }]),
    };
    assert_eq!(
        press(&mut model, Key::Char('y')),
        Some(Command::Act(Action::Release(tasks)))
    );

    assert_eq!(
        press(&mut model, Key::Enter),
        Some(Command::Open(JobId(11)))
    );
    assert_eq!(model.screen, Screen::Job);
    assert_eq!(press(&mut model, Key::Char('q')), None, "back, not out");
    assert_eq!(model.screen, Screen::Queue);
    assert_eq!(press(&mut model, Key::Char('q')), Some(Command::Quit));
    assert_eq!(press(&mut model, Key::Ctrl('c')), Some(Command::Quit));
}

#[test]
fn a_job_is_shown_with_why_and_the_end_of_its_output() {
    let mut model = scene();
    assert_eq!(model.key(Key::Enter, 1000), Some(Command::Open(JobId(1))));
    let waiting = lines(&model, 80, 16);
    assert_eq!(waiting[3], "asking...", "{waiting:#?}");
    model.detail = Some(Detail {
        why: vec!["Job 1 (train, alice) has been running on n2 since long ago; it may run until later, and this sentence goes on beyond the width of the screen.".into()],
        directory: "/home/alice/work".into(),
        path: "/home/alice/work/slurm-1.out".into(),
        output: Ok((1..=20).map(|i| format!("step {i}")).collect()),
    });
    let drawn = lines(&model, 80, 16);
    assert_eq!(drawn[1], "job 1  train  alice  RUNNING  on n2");
    assert_eq!(
        drawn[2],
        "43:20 left of 1:00:00   cpus 3.4/4   memory 5G/8G   gpu 98% 20G"
    );
    assert_eq!(drawn[3], "directory /home/alice/work");
    assert_eq!(drawn[4], "output    /home/alice/work/slurm-1.out");
    assert_eq!(drawn[5], "why");
    assert_eq!(
        drawn[7],
        "  later, and this sentence goes on beyond the width of the screen."
    );
    assert_eq!(drawn[8], "output");
    // The end of the output, and earlier lines on the way up.
    assert_eq!(
        &drawn[9..15],
        [
            "step 15", "step 16", "step 17", "step 18", "step 19", "step 20"
        ]
    );
    model.key(Key::Up, 1000);
    model.key(Key::Up, 1000);
    let scrolled = lines(&model, 80, 16);
    assert_eq!(
        &scrolled[9..15],
        [
            "step 13", "step 14", "step 15", "step 16", "step 17", "step 18"
        ]
    );

    // A job that is over is said to be.
    model.shot.rows.retain(|r| r.id != JobId(1));
    let gone = lines(&model, 80, 16);
    assert_eq!(gone[1], "job 1 is over, or gone from memory");
}

#[test]
fn other_peoples_text_cannot_move_the_cursor() {
    let mut model = scene();
    model.shot.rows[1].name = "a\x1b[2J\rb".into();
    let drawn = lines(&model, 80, 24);
    assert!(drawn.iter().all(|l| !l.chars().any(char::is_control)));
    assert!(drawn[3].contains("a?[2J?b"), "{}", drawn[3]);
}

#[test]
fn keys_are_read_from_what_the_terminal_sends() {
    let keys = |bytes: &[u8]| read(bytes, false);
    assert_eq!(keys(b"q"), (vec![Key::Char('q')], 1));
    assert_eq!(
        keys(b"\x1b[A\x1b[B\r"),
        (vec![Key::Up, Key::Down, Key::Enter], 7)
    );
    assert_eq!(
        keys(b"\x1b[5~\x1bOH\x7f\x03"),
        (
            vec![Key::PageUp, Key::Home, Key::Backspace, Key::Ctrl('c')],
            9
        )
    );
    assert_eq!(keys("é".as_bytes()), (vec![Key::Char('é')], 2));
    // What may still go on is left for later.
    assert_eq!(keys(b"x\x1b["), (vec![Key::Char('x')], 1));
    assert_eq!(keys(b"\x1b"), (vec![], 0));
    assert_eq!(read(b"\x1b", true), (vec![Key::Esc], 1));
    assert_eq!(keys(b"\x1bx"), (vec![Key::Esc, Key::Char('x')], 2));
    // Sequences that mean nothing here are passed over whole.
    assert_eq!(keys(b"\x1b[1;5Cq"), (vec![Key::Char('q')], 7));
    assert_eq!(keys(&[0xc3]), (vec![], 0));
}

#[test]
fn output_is_shown_as_a_terminal_would_have_left_it() {
    assert_eq!(output::shown("plain"), "plain");
    assert_eq!(output::shown("10%\r55%\r100%"), "100%");
    assert_eq!(output::shown("windows\r"), "windows");
    assert_eq!(output::shown("\x1b[1;32mgreen\x1b[0m"), "green");
    assert_eq!(output::shown("\x1b]0;title\x07after"), "after");
    assert_eq!(output::shown("a\tb\tc"), "a       b       c");

    let dir = tempfile::tempdir().expect("a directory");
    let path = dir.path().join("out");
    let mut many = String::new();
    for i in 1..=40_000 {
        many.push_str("line ");
        many.push_str(&i.to_string());
        many.push('\n');
    }
    std::fs::write(&path, many).expect("written");
    let tail = output::tail(path.to_str().expect("a path")).expect("read");
    assert_eq!(tail.last().map(String::as_str), Some("line 40000"));
    // Only the end is read, and no broken line with it.
    assert!(
        tail.len() < 10_000 && tail[0].starts_with("line "),
        "{}",
        tail[0]
    );
    assert!(output::tail("/nonexistent").is_err());
    assert!(output::tail(dir.path().to_str().expect("a path")).is_err());
}
