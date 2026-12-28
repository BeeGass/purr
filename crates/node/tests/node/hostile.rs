//! What a job asks for or does is never the node's fault, however it fails: a node blamed for
//! it is drained, the job runs again elsewhere, and drains that one too.

use std::io::Read;
use std::os::fd::AsFd;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::{Duration, Instant};

use purr_core::cluster::NodeParams;
use purr_core::job::{EndCause, Exit, NodeEnd};
use purr_core::msg::{CtlMsg, Report, SignalScope};
use purr_core::spec::JobKind;
use purr_core::step::{FromStep, Knock};
use purr_core::time::Span;
use purr_net::paths;

use crate::fixture::{Client, Ctl, Job, Setup, Streams, read, request, step, wait_until};

tests!(
    what_a_job_brings_is_never_the_nodes_fault,
    a_prolog_runs_whatever_a_job_says,
    a_job_cancelled_during_its_prolog_does_not_blame_the_node,
    signals_that_come_before_the_job_has_started_are_not_lost,
    a_terminal_nobody_reads_holds_the_task_back,
    a_pipe_nobody_empties_does_not_hold_the_shepherd,
    a_long_step_name_does_not_swell_the_report,
    one_user_cannot_fill_the_waiting_room,
    who_is_not_root_learns_nothing_about_logins,
    a_mistake_in_the_arguments_keeps_all_but_root_out,
);

type Change = Box<dyn Fn(&mut Job)>;

/// `count` variables of `size` bytes each in what the job was submitted with.
fn variables(job: &mut Job, count: usize, size: usize) {
    for i in 0..count {
        job.env
            .extend(format!("BIG{i}={}\0", "x".repeat(size)).bytes());
    }
}

/// What a launch cannot be made of, and what it says of it.
fn batch_cases() -> Vec<(&'static str, &'static str, Change)> {
    fn case(
        name: &'static str,
        said: &'static str,
        change: impl Fn(&mut Job) + 'static,
    ) -> (&'static str, &'static str, Change) {
        (name, said, Box::new(change))
    }
    vec![
        case("a group that is -1", "no such user or group", |job| {
            job.spec().cred.gid = u32::MAX;
        }),
        case("a NUL in the directory", "cannot start the tasks", |job| {
            let out = job.work().join("out");
            job.spec().stdio.stdout = Some(out.to_str().unwrap().to_owned());
            job.spec().cwd.push('\0');
        }),
        case("a NUL in an argument", "cannot start the tasks", |job| {
            job.spec().argv = vec!["a\0b".into()];
        }),
        case("a NUL in a file name", "cannot start the tasks", |job| {
            job.spec().stdio.stdout = Some("out\0".into());
        }),
        case("a NUL in the job's name", "cannot start the tasks", |job| {
            job.spec().name = "a\0".into();
            job.spec().stdio.stdout = Some("%x.out".into());
        }),
        case("a variable exec refuses", "cannot execute", |job| {
            variables(job, 1, 200 << 10);
        }),
        case("too much for a small stack", "cannot execute", |job| {
            variables(job, 3, 60 << 10);
            // RLIMIT_STACK.
            job.spec().rlimits = vec![(3, 64 << 10)];
        }),
        case("a launch too big to keep", "too large", |job| {
            variables(job, 33, 1 << 20);
        }),
        case("a file name without end", "cannot open", |job| {
            job.spec().name = "n".repeat(10_000);
            job.spec().stdio.stdout = Some("%x".repeat(1000));
        }),
    ]
}

fn blamed_on_the_job(report: &Report, said: &str, what: &str) {
    assert_eq!(report.end, NodeEnd::BadJob, "{what}: {report:?}");
    let note = report.note.as_deref().unwrap_or_default();
    assert!(note.contains(said), "{what}: {note:?}");
    assert!(note.len() <= 1024, "{what}: {}", note.len());
}

fn what_a_job_brings_is_never_the_nodes_fault() {
    let ctl = Ctl::new();
    let mut node = ctl.node("n1");
    for (what, said, change) in batch_cases() {
        let mut job = Job::batch(&node, "#!/bin/sh\necho ran\n");
        change(&mut job);
        let run = job.launch(&mut node);
        blamed_on_the_job(&node.report(run), said, what);
    }
    for argv in [Vec::new(), vec!["a\0b".to_owned()]] {
        let mut job = Job::srun(&node, "true");
        job.spec().argv = argv;
        let run = job.launch(&mut node);
        let (client, _streams) = Streams::attach(&node, &Knock::Attach(run));
        let outcome = client.finish();
        assert!(outcome.ended.is_some(), "{outcome:?}");
        blamed_on_the_job(&node.report(run), "cannot start the tasks", "srun");
    }
    // The node is as well as it was.
    let job = Job::batch(&node, "#!/bin/sh\necho well\n");
    let run = job.launch(&mut node);
    assert_eq!(node.report(run).end, NodeEnd::Ended);
    assert_eq!(read(&job.out()), "well\n");
}

/// A script that leaves a mark where it ran.
fn marking(ctl: &Ctl, name: &str) -> String {
    let program = ctl.path(name);
    let mark = ctl.path(&format!("{name}.ran"));
    std::fs::write(&program, format!("#!/bin/sh\ntouch {}\n", mark.display())).unwrap();
    std::fs::set_permissions(
        &program,
        std::os::unix::fs::PermissionsExt::from_mode(0o755),
    )
    .unwrap();
    program.to_str().unwrap().to_owned()
}

fn a_prolog_runs_whatever_a_job_says() {
    let ctl = Ctl::new();
    let params = NodeParams {
        prolog: vec![marking(&ctl, "prolog")],
        epilog: vec![marking(&ctl, "epilog")],
        ..NodeParams::default()
    };
    let setup = Setup {
        params,
        ..Setup::default()
    };
    let mut node = ctl.start("n1", setup);
    let mut job = Job::batch(&node, "#!/bin/sh\necho ran\n");
    job.spec().comment = Some("c".repeat(200 << 10));
    let run = job.launch(&mut node);
    let report = node.report(run);
    assert_eq!(report.end, NodeEnd::Ended, "{report:?}");
    assert!(ctl.path("prolog.ran").exists() && ctl.path("epilog.ran").exists());
}

fn a_job_cancelled_during_its_prolog_does_not_blame_the_node() {
    let ctl = Ctl::new();
    let prolog = ctl.path("prolog");
    let mark = ctl.path("in-prolog");
    let script = format!("#!/bin/sh\ntouch {}\nexec sleep 30\n", mark.display());
    std::fs::write(&prolog, script).unwrap();
    let mode = std::os::unix::fs::PermissionsExt::from_mode(0o755);
    std::fs::set_permissions(&prolog, mode).unwrap();
    let params = NodeParams {
        prolog: vec![prolog.to_str().unwrap().to_owned()],
        ..NodeParams::default()
    };
    let setup = Setup {
        params,
        ..Setup::default()
    };
    let mut node = ctl.start("n1", setup);
    let job = Job::batch(&node, "#!/bin/sh\necho ran\n");
    let run = job.launch(&mut node);
    wait_until("the prolog", || mark.exists());
    let start = Instant::now();
    node.send(&CtlMsg::End {
        run,
        cause: EndCause::Cancelled(0),
    });
    let report = node.report(run);
    assert!(
        start.elapsed() < Duration::from_secs(5),
        "{:?}",
        start.elapsed()
    );
    assert_eq!((report.end, report.note), (NodeEnd::Ended, None));
}

fn signals_that_come_before_the_job_has_started_are_not_lost() {
    let ctl = Ctl::new();
    let (prolog, mark, go) = (ctl.path("prolog"), ctl.path("in-prolog"), ctl.path("go"));
    let wait = format!("while [ ! -e {} ]; do sleep 0.01; done", go.display());
    std::fs::write(
        &prolog,
        format!("#!/bin/sh\ntouch {}\n{wait}\n", mark.display()),
    )
    .unwrap();
    let mode = std::os::unix::fs::PermissionsExt::from_mode(0o755);
    std::fs::set_permissions(&prolog, mode).unwrap();
    let params = NodeParams {
        prolog: vec![prolog.to_str().unwrap().to_owned()],
        ..NodeParams::default()
    };
    let setup = Setup {
        params,
        ..Setup::default()
    };
    let mut node = ctl.start("n1", setup);
    let job = Job::batch(&node, "#!/bin/sh\nexec sleep 30\n");
    let run = job.launch(&mut node);
    wait_until("the prolog", || mark.exists());
    let (signal, scope) = (10, SignalScope::Batch);
    node.send(&CtlMsg::Signal { run, signal, scope });
    std::fs::write(&go, "").unwrap();
    assert_eq!(
        node.report(run).exit,
        Exit {
            code: 0,
            signal: 10
        }
    );

    // The tasks of an `srun` start when it comes for them, which is later.
    let job = Job::srun(&node, "exec sleep 30");
    let run = job.launch(&mut node);
    let (signal, scope) = (12, SignalScope::Steps);
    node.send(&CtlMsg::Signal { run, signal, scope });
    std::thread::sleep(Duration::from_millis(100));
    let null = std::fs::File::create("/dev/null").unwrap();
    let fds = [null.as_fd(), null.as_fd(), null.as_fd()];
    Client::knock(&node, &Knock::Attach(run), &fds).finish();
    assert_eq!(node.report(run).exit.signal, 12);
}

fn resident_kib(pid: u32) -> (u64, u64, u64) {
    let status = read(Path::new(&format!("/proc/{pid}/status")));
    let read = |name: &str| {
        status
            .lines()
            .find_map(|l| l.strip_prefix(name))
            .unwrap()
            .trim()
            .trim_end_matches(" kB")
            .parse::<u64>()
            .unwrap()
    };
    (read("VmRSS:"), read("RssAnon:"), read("RssFile:"))
}

fn a_terminal_nobody_reads_holds_the_task_back() {
    let ctl = Ctl::new();
    let mut node = ctl.node("n1");
    let mut job = Job::srun(
        &node,
        "while [ ! -f produce ]; do sleep 0.02; done; echo $$ > producing; exec yes",
    );
    let trigger = job.work().join("produce");
    let producer = job.work().join("producing");
    job.spec().tasks.pty = Some((24, 80));
    let run = job.launch(&mut node);
    let (mut client, _streams) = Streams::attach(&node, &Knock::Attach(run));
    client.wait_for(|m| *m == FromStep::Started);
    let pid = node.shepherd(run);
    let before = resident_kib(pid);
    std::fs::write(trigger, "").unwrap();
    wait_until("the producer to start", || producer.exists());
    // Unchecked it grows by tens of megabytes a second.
    std::thread::sleep(Duration::from_secs(2));
    let after = resident_kib(pid);
    eprintln!("unread terminal RSS, anonymous, file KiB: before {before:?}, after {after:?}");
    assert!(after.0 < 16 * 1024, "{after:?} KiB");
    assert!(
        after.1.saturating_sub(before.1) < 2048,
        "unread output retained: {before:?} to {after:?}"
    );
    drop(client);
    node.report(run);
}

fn a_pipe_nobody_empties_does_not_hold_the_shepherd() {
    let ctl = Ctl::new();
    let params = NodeParams {
        kill_wait: Span::from_secs(1),
        ..NodeParams::default()
    };
    let setup = Setup {
        params,
        ..Setup::default()
    };
    let mut node = ctl.start("n1", setup);
    let script = "#!/bin/sh\nexec dd if=/dev/zero bs=4096 status=none\n";
    let mut job = Job::batch(&node, script);
    let pipe = job.work().join("pipe");
    let mode = rustix::fs::Mode::from_raw_mode(0o600);
    let fifo = rustix::fs::FileType::Fifo;
    rustix::fs::mknodat(rustix::fs::CWD, &pipe, fifo, mode, 0).unwrap();
    job.spec().stdio.stdout = Some(pipe.to_str().unwrap().to_owned());
    // Somebody opens the other end, and reads nothing.
    let reader = std::thread::spawn(move || std::fs::File::open(pipe).unwrap());
    let run = job.launch(&mut node);
    let held = reader.join().unwrap();
    let size = rustix::pipe::fcntl_getpipe_size(&held).unwrap() as u64;
    wait_until("a full pipe", || {
        rustix::io::ioctl_fionread(&held).unwrap() == size
    });
    let start = Instant::now();
    node.send(&CtlMsg::End {
        run,
        cause: EndCause::Cancelled(0),
    });
    let report = node.report(run);
    assert!(
        start.elapsed() < Duration::from_secs(8),
        "{:?}",
        start.elapsed()
    );
    assert_eq!(report.end, NodeEnd::Ended, "{report:?}");
    drop(held);
}

fn a_long_step_name_does_not_swell_the_report() {
    let ctl = Ctl::new();
    let mut node = ctl.node("n1");
    let job = Job::new(&node, JobKind::Alloc);
    let run = job.launch(&mut node);
    let mut spec = step("true", &job.work());
    spec.name = "s".repeat(100 << 10);
    Client::knock(&node, &request(&job, spec), &[]).finish();
    node.send(&CtlMsg::End {
        run,
        cause: EndCause::Released(Exit::default()),
    });
    let report = node.report(run);
    assert_eq!(report.steps[0].name.len(), 1024);
}

fn one_user_cannot_fill_the_waiting_room() {
    if rustix::process::geteuid().is_root() {
        println!("skipped: root may fill it");
        return;
    }
    let ctl = Ctl::new();
    let node = ctl.node("n1");
    let socket = paths::node(&node.run_dir());
    let clients: Vec<UnixStream> = (0..80)
        .map(|_| {
            let client = UnixStream::connect(&socket).unwrap();
            client.set_nonblocking(true).unwrap();
            client
        })
        .collect();
    std::thread::sleep(Duration::from_millis(300));
    let turned_away = clients
        .iter()
        .filter(|&c| {
            let mut c = c;
            matches!(c.read(&mut [0]), Ok(0))
        })
        .count();
    assert_eq!(turned_away, 80 - 64);
}

/// What `purr adopt` asks is for root: who else asks learns nothing and takes nothing in.
fn who_is_not_root_learns_nothing_about_logins() {
    if rustix::process::geteuid().is_root() {
        return println!("skipped: root is told");
    }
    let ctl = Ctl::new();
    let mut node = ctl.node("n1");
    let job = Job::batch(&node, "#!/bin/sh\nsleep 30\n");
    let run = job.launch(&mut node);
    let end = "127.0.0.1:1".parse().unwrap();
    for knock in [
        Knock::Residents(rustix::process::geteuid().as_raw()),
        Knock::Holder { from: end, to: end },
        Knock::Adopt {
            job: run.job,
            pid: std::process::id(),
        },
    ] {
        let answer = Client::knock(&node, &knock, &[]).next();
        assert!(
            matches!(&answer, Some(FromStep::Refused(why)) if why.contains("denied")),
            "{knock:?}: {answer:?}"
        );
    }
    node.send(&CtlMsg::End {
        run,
        cause: EndCause::Cancelled(0),
    });
    node.report(run);
}

/// A mistake in the PAM configuration keeps everyone out, but never root.
fn a_mistake_in_the_arguments_keeps_all_but_root_out() {
    let let_in = |user: &str| {
        let adopt = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["adopt", "frob=1"])
            .env_clear()
            .env("PAM_USER", user)
            .stdin(std::process::Stdio::null())
            .output();
        adopt.unwrap().status.success()
    };
    assert!(let_in("root"));
    assert!(!let_in("nobody"));
}
