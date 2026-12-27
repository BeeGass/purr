//! Input and output on their way between the tasks and `srun`, and what is said when some of
//! it cannot arrive.

use std::io::{Read, Write};
use std::process::Stdio;
use std::thread;
use std::time::{Duration, Instant};

use purr_core::job::{JobState, NodeEnd};
use purr_core::msg::JobEvent;
use purr_core::step::{FromStep, Knock, ToStep};
use rustix::process::{Pid, Signal};

use crate::{
    HERE, OK, PATIENCE, Running, Site, exit_code, grant, killed, read_fd, record, run_info,
    started, step_command,
};

/// What still waits for a reader goes with a signal that ends `srun`, which is no success.
fn a_signal_that_drops_output_is_said_and_counts() {
    let site = Site::new();
    // Nobody reads it, so most of what comes stays in `srun`.
    let (unread, into) = std::io::pipe().unwrap();
    let mut command = site.command("srun", &["true"]);
    command
        .stdin(Stdio::null())
        .stdout(into)
        .stderr(Stdio::piped());
    let child = command.spawn().unwrap();
    drop(command);
    let mut ctl = site.controller();
    let mut node = started(&site, &mut ctl);
    node.send(&FromStep::Started);
    for _ in 0..8 {
        node.output(0, &vec![b'x'; 64 << 10]);
    }
    node.task(0, OK);
    node.ended(OK, NodeEnd::Ended);
    // It hangs up once it has heard the end.
    assert!(node.0.recv::<ToStep>().unwrap().is_none());
    let pid = Pid::from_raw(child.id() as i32).unwrap();
    rustix::process::kill_process(pid, Signal::TERM).unwrap();
    let done = child.wait_with_output().unwrap();
    let said = "srun: error: interrupted before all of the output was written\n";
    let got = (done.status.code(), String::from_utf8_lossy(&done.stderr));
    assert_eq!(got, (Some(1), said.into()));
    drop(unread);
}

/// All went well as far as the controller knows, but not everything may have come here.
fn srun_says_when_output_may_be_missing() {
    let site = Site::new();
    let srun = Running::quiet(site.command("srun", &["true"]));
    let mut ctl = site.controller();
    let mut node = started(&site, &mut ctl);
    node.send(&FromStep::Started);
    drop(node);
    ctl.event(JobEvent::Finished(record(8, JobState::Completed, OK)));
    let done = srun.finish();
    assert_eq!(done.err, "srun: error: Lost connection to node n1\n");
    assert_eq!(done.code, 1);
}

/// What the nodes have still to say when the job ends is waited for, however slowly it is
/// taken from `srun`.
fn a_slow_reader_gets_everything_after_the_job_has_ended() {
    let site = Site::new();
    let (mut out, into) = std::io::pipe().unwrap();
    let mut command = site.command("srun", &["true"]);
    command
        .stdin(Stdio::null())
        .stdout(into)
        .stderr(Stdio::piped());
    let child = command.spawn().unwrap();
    // The end to write to, which we hold as well, would keep the pipe open.
    drop(command);
    let mut ctl = site.controller();
    let mut node = started(&site, &mut ctl);
    // More than `srun`, the pipe and the socket hold, so the node has to wait as well.
    let speaker = thread::spawn(move || {
        node.send(&FromStep::Started);
        for _ in 0..48 {
            node.output(0, &vec![b'x'; 64 << 10]);
        }
        node.task(0, OK);
        node.ended(OK, NodeEnd::Ended);
        node
    });
    ctl.event(JobEvent::Finished(record(8, JobState::Completed, OK)));
    // Longer than a node may be silent.
    thread::sleep(Duration::from_secs(12));
    let mut all = Vec::new();
    out.read_to_end(&mut all).unwrap();
    assert_eq!(all.len(), 48 * (64 << 10));
    let done = child.wait_with_output().unwrap();
    let said = String::from_utf8_lossy(&done.stderr);
    assert_eq!((done.status.code(), &*said), (Some(0), ""));
    drop(speaker.join().unwrap());
}

/// A node that is still delivering is not given up, though it takes longer than a node may be
/// silent.
fn a_node_that_is_still_delivering_is_waited_for() {
    let site = Site::new();
    let srun = Running::quiet(site.command("srun", &["true"]));
    let mut ctl = site.controller();
    let mut node = started(&site, &mut ctl);
    node.send(&FromStep::Started);
    ctl.event(JobEvent::Finished(record(8, JobState::Completed, OK)));
    for piece in ["one ", "two ", "three"] {
        thread::sleep(Duration::from_secs(4));
        node.output(0, piece.as_bytes());
    }
    node.task(0, OK);
    node.ended(OK, NodeEnd::Ended);
    let done = srun.finish();
    let got = (done.code, done.out.as_str(), done.err.as_str());
    assert_eq!(got, (0, "one two three", ""));
}

/// One that falls silent is given up in the end, and that is said: what it had to say is
/// missing, whatever the record says.
fn a_silent_node_is_given_up_and_that_is_said() {
    let site = Site::new();
    let srun = Running::quiet(site.command("srun", &["true"]));
    let mut ctl = site.controller();
    let mut node = started(&site, &mut ctl);
    node.send(&FromStep::Started);
    ctl.event(JobEvent::Finished(record(8, JobState::Completed, OK)));
    let done = srun.finish();
    assert_eq!(done.err, "srun: error: Lost connection to node n1\n");
    assert_eq!(done.code, 1);
}

fn input_from_a_pipe_reaches_the_task_itself() {
    let site = Site::new();
    let mut command = site.command("srun", &["cat"]);
    command.stdin(Stdio::piped());
    let mut srun = Running::start(command);
    let mut input = srun.child.stdin.take().unwrap();
    let mut ctl = site.controller();
    ctl.submitted(8);
    ctl.event(JobEvent::Started(run_info(8, &[HERE], 1)));
    let mut node = site.node();
    let (_, mut fds) = node.knock();
    input.write_all(b"data\n").unwrap();
    drop(input);
    assert_eq!(read_fd(fds.remove(0)), b"data\n");
    drop(fds);
    node.ended(OK, NodeEnd::Ended);
    ctl.event(JobEvent::Finished(record(8, JobState::Completed, OK)));
    assert_eq!(srun.finish().code, 0);
}

fn closed_input_is_empty_input() {
    let site = Site::new();
    let srun = Running::start(site.shell("exec \"$0\" \"$@\" <&-", "srun", &["cat"]));
    let mut ctl = site.controller();
    ctl.submitted(8);
    ctl.event(JobEvent::Started(run_info(8, &[HERE], 1)));
    let mut node = site.node();
    let (_, mut fds) = node.knock();
    assert_eq!(read_fd(fds.remove(0)), b"");
    drop(fds);
    node.ended(OK, NodeEnd::Ended);
    ctl.event(JobEvent::Finished(record(8, JobState::Completed, OK)));
    assert_eq!(srun.finish().code, 0);
}

/// Output that cannot be written must not go missing with nothing said about it.
fn srun_says_when_it_cannot_write_the_output() {
    // macOS has no device that is always full.
    if cfg!(target_os = "macos") {
        return;
    }
    let site = Site::new();
    let script = "exec \"$0\" \"$@\" > /dev/full";
    let srun = Running::quiet(site.shell(script, "srun", &["true"]));
    let mut ctl = site.controller();
    let mut node = started(&site, &mut ctl);
    node.send(&FromStep::Started);
    node.output(0, b"x\n");
    node.task(0, OK);
    node.ended(OK, NodeEnd::Ended);
    ctl.event(JobEvent::Finished(record(8, JobState::Completed, OK)));
    let done = srun.finish();
    let said = "srun: error: cannot write standard output: No space left on device (os error 28)\n";
    assert_eq!((done.code, done.err.as_str()), (1, said));
}

fn output_comes_as_the_node_wrote_it_and_failures_are_grouped() {
    let site = Site::new();
    let srun = Running::quiet(step_command(&site, &["-l", "-n", "12", "x"]));
    let mut node = site.node();
    let (knock, fds) = node.knock();
    assert!(
        matches!(knock, Knock::Step(ref r) if r.spec.tasks.label),
        "{knock:?}"
    );
    drop(fds);
    grant(&mut node, 2, 12);
    // Labels are the node's to add: it has them on output that does not pass srun too.
    node.output(1, b" 1: one\n 1: two\n");
    node.output(11, b"11: half");
    node.output(11, b" line\n");
    for task in 0..12 {
        node.task(task, if task < 2 { exit_code(2) } else { OK });
    }
    node.ended(exit_code(2), NodeEnd::Ended);
    let done = srun.finish();
    assert_eq!(done.code, 2);
    assert_eq!(done.out, " 1: one\n 1: two\n11: half line\n");
    assert_eq!(
        done.err,
        "srun: error: n1: tasks 0-1: Exited with exit code 2\n"
    );
}

fn more_output_than_a_pipe_holds_arrives_in_order() {
    let site = Site::new();
    let srun = Running::quiet(step_command(&site, &["-n2", "x"]));
    let mut node = site.node();
    let (_, fds) = node.knock();
    drop(fds);
    grant(&mut node, 0, 2);
    let line = |i: usize| format!("{i:06} {}\n", "-".repeat(1000));
    let mut all = String::new();
    for i in 0..4000 {
        node.output((i % 2) as u32, line(i).as_bytes());
        all.push_str(&line(i));
    }
    node.ended(OK, NodeEnd::Ended);
    let done = srun.finish();
    assert_eq!(done.code, 0);
    assert!(done.out == all, "{} of {} bytes", done.out.len(), all.len());
}

fn a_closed_pipe_ends_the_tasks_with_sigpipe() {
    let site = Site::new();
    let script = "(\"$0\" \"$@\"; echo \"rc=$?\" >&2) | head -c 5";
    let mut command = site.shell(script, "srun", &["yes"]);
    command
        .env("SLURM_JOB_ID", "5")
        .env("SLURM_JOB_NUM_NODES", "1");
    let srun = Running::quiet(command);
    let mut node = site.node();
    let (_, fds) = node.knock();
    drop(fds);
    grant(&mut node, 0, 2);
    let mut output = vec![b'y'; 1000];
    output.push(b'\n');
    node.0.stream().set_nonblocking(true).unwrap();
    let until = Instant::now() + PATIENCE;
    let signal = loop {
        assert!(Instant::now() < until, "no signal came");
        node.0.stream().set_nonblocking(false).unwrap();
        node.output(0, &output);
        node.0.stream().set_nonblocking(true).unwrap();
        match node.0.recv::<ToStep>() {
            Ok(Some(message)) => break message,
            Ok(None) => panic!("srun hung up"),
            Err(_) => {}
        }
    };
    assert_eq!(signal, ToStep::Signal(13));
    node.0.stream().set_nonblocking(false).unwrap();
    node.task(0, killed(13));
    node.task(1, killed(13));
    node.ended(killed(13), NodeEnd::Ended);
    let done = srun.finish();
    assert_eq!(done.out, "yyyyy");
    assert_eq!(done.err, "rc=141\n");
}

tests![
    a_signal_that_drops_output_is_said_and_counts,
    srun_says_when_output_may_be_missing,
    a_slow_reader_gets_everything_after_the_job_has_ended,
    a_node_that_is_still_delivering_is_waited_for,
    a_silent_node_is_given_up_and_that_is_said,
    input_from_a_pipe_reaches_the_task_itself,
    closed_input_is_empty_input,
    srun_says_when_it_cannot_write_the_output,
    output_comes_as_the_node_wrote_it_and_failures_are_grouped,
    more_output_than_a_pipe_holds_arrives_in_order,
    a_closed_pipe_ends_the_tasks_with_sigpipe,
];
