//! `srun` jobs: tasks that talk to a client.

use std::io::Write;
use std::os::fd::{AsFd, OwnedFd};
use std::time::{Duration, Instant};

use purr_core::cluster::NodeParams;
use purr_core::job::{EndCause, Exit, JobState, NodeEnd, StepId};
use purr_core::msg::CtlMsg;
use purr_core::spec::JobKind;
use purr_core::step::{FromStep, Knock, ToStep};
use purr_core::time::Span;

use crate::fixture::{
    Client, Ctl, Job, MARK, Node, Setup, Streams, alive, cpu_time, line_of, read, read_all,
    request, step, wait_until,
};

tests!(
    a_single_task_gets_the_clients_descriptors,
    several_tasks_are_labelled_and_share_the_input,
    labels_go_into_files_as_well,
    tasks_that_share_a_descriptor_each_get_all_of_it,
    lines_stay_whole_and_the_last_one_arrives,
    the_client_going_away_ends_the_job,
    a_client_that_leaves_later_does_not_end_the_job,
    a_client_may_come_before_the_launch,
    signals_from_the_client_reach_the_tasks,
    the_time_limit_is_told_to_the_client,
    a_terminal_has_the_clients_size_and_follows_it,
    files_named_by_task_and_files_shared_by_tasks,
    a_failed_task_can_end_the_others,
    a_slow_client_holds_the_output_back_without_losing_any,
    a_shepherd_rests_while_a_slow_client_takes_the_last_output,
    slow_tasks_hold_the_input_back_without_losing_any,
    a_job_whose_srun_never_comes_is_ended,
);

/// Sets the number of tasks of a job on its node.
fn tasks(job: &mut Job, n: u32) {
    job.alloc()[0].tasks = n;
    job.spec().res.ntasks = Some(n);
}

fn attach(node: &Node, job: &Job) -> (Client, Streams) {
    Streams::attach(node, &Knock::Attach(job.run()))
}

fn a_single_task_gets_the_clients_descriptors() {
    let ctl = Ctl::new();
    let mut node = ctl.node("n1");
    let job = Job::srun(
        &node,
        "echo $SLURM_PROCID $SLURM_STEP_ID $SLURM_NTASKS $MARK; readlink /proc/$$/fd/1; \
         echo err >&2; cat",
    );
    let run = job.launch(&mut node);
    let (mut client, mut streams) = attach(&node, &job);
    let pipe = rustix::fs::fstat(streams.stdout.as_fd()).unwrap().st_ino;
    streams.stdin.write_all(b"hello\n").unwrap();
    drop(streams.stdin);
    client.wait_for(|m| *m == FromStep::Started);
    let out = read_all(streams.stdout);
    assert_eq!(
        out,
        format!("0 0 1 {MARK}\npipe:[{pipe}]\nhello\n"),
        "nothing is copied"
    );
    assert_eq!(read_all(streams.stderr), "err\n");
    let outcome = client.finish();
    assert_eq!(outcome.exits, [(0, Exit::default())].into());
    assert_eq!(outcome.ended, Some((Exit::default(), NodeEnd::Ended)));
    assert!(outcome.output.is_empty());
    let report = node.report(run);
    assert_eq!((report.end, report.exit), (NodeEnd::Ended, Exit::default()));
    let [step] = &report.steps[..] else {
        panic!("{report:?}")
    };
    assert_eq!(
        (step.id, step.name.as_str(), step.state, step.tasks),
        (StepId::Num(0), "t", JobState::Completed, 1)
    );
}

fn several_tasks_are_labelled_and_share_the_input() {
    let ctl = Ctl::new();
    let mut node = ctl.node("n1");
    let mut job = Job::srun(
        &node,
        "read x; echo \"$x $SLURM_PROCID/$SLURM_NTASKS $SLURM_LOCALID\"; echo e$SLURM_PROCID >&2; \
         exit $SLURM_PROCID",
    );
    tasks(&mut job, 3);
    job.spec().tasks.label = true;
    let run = job.launch(&mut node);
    let (mut client, streams) = attach(&node, &job);
    client.send(&ToStep::Stdin(b"hi\n".to_vec()));
    client.send(&ToStep::StdinEnd);
    let outcome = client.finish();
    for task in 0..3 {
        let out = &outcome.output[&(false, task)];
        assert_eq!(out, format!("{task}: hi {task}/3 {task}\n").as_bytes());
        let err = &outcome.output[&(true, task)];
        assert_eq!(err, format!("{task}: e{task}\n").as_bytes());
        assert_eq!(outcome.exits[&task].code, task as u8);
    }
    assert_eq!(
        outcome.ended.map(|e| e.0),
        Some(Exit { code: 2, signal: 0 })
    );
    // Output does not come through the descriptors of a step with several tasks.
    drop(streams.stdin);
    assert_eq!(read_all(streams.stdout), "");
    assert_eq!(node.report(run).exit, Exit { code: 2, signal: 0 });
}

/// As under Slurm, labels also go into files, whether tasks share one or not.
fn labels_go_into_files_as_well() {
    let ctl = Ctl::new();
    let mut node = ctl.node("n1");
    let lines = |job: &Job, name: &str| {
        let text = read(&job.work().join(name));
        let mut lines: Vec<String> = text.lines().map(str::to_owned).collect();
        lines.sort();
        lines
    };
    let run = |node: &mut Node, out: &str, err: Option<&str>| {
        let script = "echo a$SLURM_PROCID; printf 'b\\nc' >&2";
        let mut job = Job::srun(node, script);
        tasks(&mut job, 11);
        job.spec().tasks.label = true;
        job.spec().stdio.stdout = Some(out.into());
        job.spec().stdio.stderr = err.map(Into::into);
        let run = job.launch(node);
        let outcome = attach(node, &job).0.finish();
        assert!(outcome.output.is_empty(), "{:?}", outcome.output);
        assert_eq!(node.report(run).exit, Exit::default());
        job
    };
    let each = |f: &dyn Fn(u32) -> Vec<String>| {
        let mut all: Vec<String> = (0..11).flat_map(f).collect();
        all.sort();
        all
    };
    let job = run(&mut node, "both", None);
    // The last line of each has no end of its own, so it gets one.
    let of = |t: u32| ["b".to_owned(), "c".to_owned()].map(|l| format!("{t:>2}: {l}"));
    let out = |t: u32| vec![format!("{t:>2}: a{t}")];
    let both = each(&|t| [out(t), of(t).to_vec()].concat());
    assert_eq!(lines(&job, "both"), both);
    let job = run(&mut node, "out", Some("err-%t"));
    assert_eq!(lines(&job, "out"), each(&out));
    for t in 0..11 {
        assert_eq!(lines(&job, &format!("err-{t}")), of(t));
    }
}

/// `srun` on the node's host passes its standard input. Where no single task can have it, the
/// node reads it: a file, or a pipe that the tasks take slowly.
fn tasks_that_share_a_descriptor_each_get_all_of_it() {
    let ctl = Ctl::new();
    let mut node = ctl.node("n1");
    let input = ctl.path("input");
    std::fs::write(&input, vec![b'x'; 3_000_000]).unwrap();
    let (reader, mut writer) = std::io::pipe().unwrap();
    let feeding = std::thread::spawn(move || writer.write_all(&vec![b'y'; 3_000_000]));
    let sources = [
        OwnedFd::from(std::fs::File::open(&input).unwrap()),
        OwnedFd::from(reader),
    ];
    for source in sources {
        let mut job = Job::srun(&node, "sleep 0.2; wc -c");
        tasks(&mut job, 2);
        let run = job.launch(&mut node);
        let null = std::fs::File::create("/dev/null").unwrap();
        let fds = [source.as_fd(), null.as_fd(), null.as_fd()];
        let outcome = Client::knock(&node, &Knock::Attach(run), &fds).finish();
        for task in 0..2 {
            assert_eq!(outcome.output[&(false, task)], b"3000000\n", "{outcome:?}");
        }
        node.report(run);
    }
    feeding.join().unwrap().unwrap();

    let mut job = Job::srun(&node, "read x; echo got $x");
    job.spec().tasks.pty = Some((24, 80));
    let run = job.launch(&mut node);
    let (mut client, mut streams) = attach(&node, &job);
    streams.stdin.write_all(b"typed\n").unwrap();
    while !client.outcome.text(false).contains("got typed") {
        client.next().unwrap();
    }
    client.finish();
    node.report(run);
}

fn lines_stay_whole_and_the_last_one_arrives() {
    let ctl = Ctl::new();
    let mut node = ctl.node("n1");
    let mut job = Job::srun(
        &node,
        "printf 'a'; sleep 0.1; printf 'b\\nc'; sleep 0.1; printf 'd'",
    );
    tasks(&mut job, 2);
    let run = job.launch(&mut node);
    let (mut client, _streams) = attach(&node, &job);
    let mut pieces = Vec::new();
    while client.outcome.ended.is_none() {
        if let FromStep::Output { task: 0, data, .. } = client.next().unwrap() {
            pieces.push(String::from_utf8(data).unwrap());
        }
    }
    assert_eq!(pieces, ["ab\n", "cd"]);
    node.report(run);
}

fn the_client_going_away_ends_the_job() {
    let ctl = Ctl::new();
    let mut node = ctl.node("n1");
    let job = Job::srun(&node, "echo $$ > pid; exec sleep 30");
    let run = job.launch(&mut node);
    let (client, _streams) = attach(&node, &job);
    let pid: u32 = line_of(&job.work().join("pid")).parse().unwrap();
    drop(client);
    let report = node.report(run);
    assert_eq!(report.end, NodeEnd::ClientGone, "{report:?}");
    assert_eq!(report.steps[0].state, JobState::Cancelled);
    assert!(!alive(pid));
}

/// The controller hears of a client that left only now: after a cut connection, say.
fn a_client_that_leaves_later_does_not_end_the_job() {
    let ctl = Ctl::new();
    let params = NodeParams {
        kill_wait: Span::from_secs(2),
        ..NodeParams::default()
    };
    let mut node = ctl.start(
        "n1",
        Setup {
            params,
            ..Setup::default()
        },
    );
    let job = Job::srun(&node, "cat; exit 5");
    let run = job.launch(&mut node);
    let (client, streams) = attach(&node, &job);
    // A step that outstays the job keeps it open for a while.
    let mut spec = step("trap '' TERM; echo up; exec sleep 30", &job.work());
    spec.overlap = true;
    let mut other = Client::knock(&node, &request(&job, spec), &[]);
    other.wait_for(|m| matches!(m, FromStep::Output { .. }));
    drop(streams.stdin);
    assert_eq!(client.finish().ended.unwrap().0.code, 5);
    let gone = |run| CtlMsg::End {
        run,
        cause: EndCause::ClientGone,
    };
    node.send(&gone(run));
    let report = node.report(run);
    assert_eq!(
        (report.end, report.exit.code),
        (NodeEnd::Ended, 5),
        "{report:?}"
    );
    // An allocation is over only when `salloc` says so.
    let job = Job::new(&node, JobKind::Alloc);
    let run = job.launch(&mut node);
    node.send(&gone(run));
    assert_eq!(node.report(run).end, NodeEnd::ClientGone);
}

fn a_client_may_come_before_the_launch() {
    let ctl = Ctl::new();
    let mut node = ctl.node("n1");
    let job = Job::srun(&node, "echo here");
    let (client, streams) = attach(&node, &job);
    std::thread::sleep(Duration::from_millis(100));
    let run = job.launch(&mut node);
    assert_eq!(read_all(streams.stdout), "here\n");
    client.finish();
    node.report(run);
}

fn signals_from_the_client_reach_the_tasks() {
    let ctl = Ctl::new();
    let mut node = ctl.node("n1");
    let job = Job::srun(
        &node,
        "trap 'echo interrupted; exit 9' INT; echo ready; sleep 30 & wait",
    );
    let run = job.launch(&mut node);
    let (mut client, streams) = attach(&node, &job);
    let mut out = std::io::BufReader::new(streams.stdout);
    let mut line = String::new();
    std::io::BufRead::read_line(&mut out, &mut line).unwrap();
    client.send(&ToStep::Signal(libc::SIGINT));
    let outcome = client.finish();
    assert_eq!(
        outcome.ended.map(|e| e.0),
        Some(Exit { code: 9, signal: 0 })
    );
    assert_eq!(read_all(out), "interrupted\n");
    node.report(run);
}

fn the_time_limit_is_told_to_the_client() {
    let ctl = Ctl::new();
    let mut node = ctl.node("n1");
    let mut job = Job::srun(&node, "sleep 30");
    job.info.limit = Span::from_secs(1);
    let run = job.launch(&mut node);
    let (client, _streams) = attach(&node, &job);
    let outcome = client.finish();
    assert_eq!(outcome.ended.map(|e| e.1), Some(NodeEnd::TimeLimit));
    let err = outcome.text(true);
    assert!(
        err.contains(&format!("*** STEP {}.0 ON n1 CANCELLED AT ", run.job)),
        "{err}"
    );
    assert!(err.ends_with(" DUE TO TIME LIMIT ***\n"), "{err}");
    assert_eq!(node.report(run).end, NodeEnd::TimeLimit);
}

fn a_terminal_has_the_clients_size_and_follows_it() {
    let ctl = Ctl::new();
    let mut node = ctl.node("n1");
    let mut job = Job::srun(
        &node,
        "stty size; test -t 0 && test -t 1 && echo tty; read x; echo got $x; stty size",
    );
    job.spec().tasks.pty = Some((24, 80));
    let run = job.launch(&mut node);
    let (mut client, _streams) = attach(&node, &job);
    while !client.outcome.text(false).contains("tty") {
        client.next().unwrap();
    }
    assert!(
        client.outcome.text(false).starts_with("24 80\r\n"),
        "{:?}",
        client.outcome
    );
    client.send(&ToStep::Resize(30, 100));
    client.send(&ToStep::Stdin(b"abc\n".to_vec()));
    let outcome = client.finish();
    let out = outcome.text(false);
    assert!(out.contains("got abc\r\n30 100\r\n"), "{out:?}");
    assert_eq!(outcome.ended.map(|e| e.0), Some(Exit::default()));
    node.report(run);
}

fn files_named_by_task_and_files_shared_by_tasks() {
    let ctl = Ctl::new();
    let mut node = ctl.node("n1");
    let mut job = Job::srun(
        &node,
        "echo task $SLURM_PROCID; echo oops $SLURM_PROCID >&2",
    );
    tasks(&mut job, 4);
    job.spec().stdio.stdout = Some("o.%t".into());
    job.spec().stdio.stderr = Some("errors".into());
    let run = job.launch(&mut node);
    let (client, _streams) = attach(&node, &job);
    client.finish();
    node.report(run);
    let work = job.work();
    for task in 0..4 {
        assert_eq!(
            read(&work.join(format!("o.{task}"))),
            format!("task {task}\n")
        );
    }
    let errors = read(&work.join("errors"));
    let mut errors: Vec<&str> = errors.lines().collect();
    errors.sort_unstable();
    assert_eq!(
        errors,
        ["oops 0", "oops 1", "oops 2", "oops 3"],
        "none emptied the others"
    );

    // A number names the one task whose stream is wanted.
    let mut job = Job::srun(&node, "echo $SLURM_PROCID");
    tasks(&mut job, 3);
    job.spec().stdio.stdout = Some("1".into());
    let run = job.launch(&mut node);
    let (client, _streams) = attach(&node, &job);
    let outcome = client.finish();
    assert_eq!(outcome.text(false), "1\n");
    node.report(run);
}

fn a_failed_task_can_end_the_others() {
    let ctl = Ctl::new();
    let mut node = ctl.node("n1");
    let mut job = Job::srun(
        &node,
        "if [ $SLURM_PROCID = 1 ]; then sleep 0.2; exit 1; fi; exec sleep 30",
    );
    tasks(&mut job, 2);
    job.spec().tasks.kill_on_bad_exit = true;
    let start = Instant::now();
    let run = job.launch(&mut node);
    let (client, _streams) = attach(&node, &job);
    let outcome = client.finish();
    assert!(
        start.elapsed() < Duration::from_secs(4),
        "the other was not waited for"
    );
    assert_eq!(outcome.exits[&1], Exit { code: 1, signal: 0 });
    assert_eq!(outcome.exits[&0].signal, 15, "{outcome:?}");
    assert_eq!(node.report(run).steps[0].state, JobState::Failed);
}

fn a_slow_client_holds_the_output_back_without_losing_any() {
    let ctl = Ctl::new();
    let mut node = ctl.node("n1");
    let mut job = Job::srun(
        &node,
        "head -c 20000000 /dev/zero | tr '\\0' x | fold -w 99; echo; echo end",
    );
    job.spec().tasks.label = true;
    let run = job.launch(&mut node);
    let (mut client, _streams) = attach(&node, &job);
    std::thread::sleep(Duration::from_millis(500));
    let mut xs = 0_usize;
    while client.outcome.ended.is_none() {
        if let FromStep::Output { data, .. } = client.next().unwrap() {
            xs += data.split(|&b| b == b'x').count() - 1;
            // Keep memory flat on this side too.
            client.outcome.output.clear();
        }
    }
    assert_eq!(xs, 20_000_000);
    node.report(run);
}

fn a_shepherd_rests_while_a_slow_client_takes_the_last_output() {
    let ctl = Ctl::new();
    let mut node = ctl.node("n1");
    // Too much for the socket, and little enough that the task can end.
    let mut job = Job::srun(&node, "head -c 800000 /dev/zero | tr '\\0' x | fold -w 99");
    job.spec().tasks.label = true;
    let run = job.launch(&mut node);
    let (mut client, _streams) = attach(&node, &job);
    let shepherd = node.shepherd(run);
    node.report(run);
    assert!(alive(shepherd), "it has output left");
    // From now on nobody listens to anything but the client, so this must not wake it for ever.
    let pid = rustix::process::Pid::from_raw(shepherd.cast_signed()).unwrap();
    rustix::process::kill_process(pid, rustix::process::Signal::USR1).unwrap();
    let before = cpu_time(shepherd);
    std::thread::sleep(Duration::from_secs(1));
    let spent = cpu_time(shepherd) - before;
    assert!(spent < 20, "{spent} hundredths of a second");
    let mut xs = 0;
    while client.outcome.ended.is_none() {
        if let FromStep::Output { data, .. } = client.next().unwrap() {
            xs += data.split(|&b| b == b'x').count() - 1;
        }
    }
    assert_eq!(xs, 800_000);
    wait_until("the shepherd to leave", || !alive(shepherd));
}

fn slow_tasks_hold_the_input_back_without_losing_any() {
    let ctl = Ctl::new();
    let mut node = ctl.node("n1");
    let mut job = Job::srun(&node, "sleep 0.3; wc -c");
    tasks(&mut job, 2);
    let run = job.launch(&mut node);
    let (client, _streams) = attach(&node, &job);
    let mut sender = client.conn.stream().try_clone().unwrap();
    let feeding = std::thread::spawn(move || {
        let piece = purr_net::encode;
        for _ in 0..200 {
            let mut frame = Vec::new();
            piece(&ToStep::Stdin(vec![7; 50_000]), &mut frame);
            sender.write_all(&frame).unwrap();
        }
        let mut frame = Vec::new();
        piece(&ToStep::StdinEnd, &mut frame);
        sender.write_all(&frame).unwrap();
    });
    let outcome = client.finish();
    feeding.join().unwrap();
    for task in 0..2 {
        assert_eq!(outcome.output[&(false, task)], b"10000000\n");
    }
    node.report(run);
}

fn a_job_whose_srun_never_comes_is_ended() {
    if !crate::slow_tests() {
        println!("skipped: set PURR_SLOW_TESTS=1 (it takes a minute)");
        return;
    }
    let ctl = Ctl::new();
    let mut node = ctl.node("n1");
    let job = Job::srun(&node, "true");
    let start = Instant::now();
    let run = job.launch(&mut node);
    let report = loop {
        if !node.quiet(Duration::from_secs(5)) {
            break node.report(run);
        }
        assert!(start.elapsed() < Duration::from_secs(90));
    };
    let took = start.elapsed();
    assert!(
        took >= Duration::from_secs(59) && took < Duration::from_secs(70),
        "{took:?}"
    );
    assert_eq!(report.end, NodeEnd::ClientGone);
}
