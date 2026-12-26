//! With a terminal: typed input, `--pty` and Ctrl-C.

use std::fs::File;
use std::io::Write;
use std::os::fd::OwnedFd;
use std::os::unix::fs::OpenOptionsExt;
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

use purr_core::ids::JobId;
use purr_core::job::{JobState, NodeEnd};
use purr_core::msg::{JobEvent, Reply, Request};
use purr_core::step::FromStep;

use crate::{HERE, OK, PATIENCE, Running, Scripted, Site, exit_code, read_fd, record, run_info};

/// A pseudo terminal: the side of the person and the side of the programs.
fn terminal() -> (File, File) {
    use rustix::pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt};
    let master = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY | OpenptFlags::CLOEXEC).unwrap();
    grantpt(&master).unwrap();
    unlockpt(&master).unwrap();
    let name = ptsname(&master, Vec::new()).unwrap().into_string().unwrap();
    let slave = File::options()
        .read(true)
        .write(true)
        .custom_flags(rustix::fs::OFlags::NOCTTY.bits() as i32)
        .open(name)
        .unwrap();
    (File::from(master), slave)
}

/// The command as the leader of a new session whose terminal is `slave`.
fn on_terminal(site: &Site, slave: &File, script: &str, name: &str, args: &[&str]) -> Command {
    let mut command = Command::new("setsid");
    command.arg("--ctty").args(["sh", "-c", script]);
    command.arg(std::env::current_exe().unwrap()).args(args);
    site.prepare(&mut command, name);
    command.stdin(slave.try_clone().unwrap());
    command
}

fn canonical(tty: &File) -> bool {
    use rustix::termios::{LocalModes, tcgetattr};
    tcgetattr(tty)
        .unwrap()
        .local_modes
        .contains(LocalModes::ICANON)
}

fn typed_input_is_copied_while_srun_is_in_front() {
    let site = Site::new();
    let (mut person, slave) = terminal();
    let command = on_terminal(&site, &slave, "exec \"$0\" \"$@\"", "srun", &["cat"]);
    let srun = Running::start(command);
    let mut ctl = site.controller();
    let mut node = started_keeping(&site, &mut ctl);
    node.0.send(&FromStep::Started);
    let input = node.1.remove(0);
    person.write_all(b"typed\n\x04").unwrap();
    assert_eq!(read_fd(input), b"typed\n");
    // The other descriptors are the outputs of srun.
    drop(node.1);
    node.0.ended(OK, NodeEnd::Ended);
    ctl.event(JobEvent::Finished(record(8, JobState::Completed, OK)));
    assert_eq!(srun.finish().code, 0);
}

fn typed_input_is_left_alone_by_a_background_srun() {
    let site = Site::new();
    let (mut person, slave) = terminal();
    let command = on_terminal(
        &site,
        &slave,
        "set -m; \"$0\" \"$@\" & wait $!",
        "srun",
        &["cat"],
    );
    let srun = Running::start(command);
    let mut ctl = site.controller();
    let mut node = started_keeping(&site, &mut ctl);
    node.0.send(&FromStep::Started);
    let input = node.1.remove(0);
    person.write_all(b"not for you\n").unwrap();
    thread::sleep(Duration::from_millis(300));
    let flags = rustix::fs::fcntl_getfl(&input).unwrap();
    rustix::fs::fcntl_setfl(&input, flags | rustix::fs::OFlags::NONBLOCK).unwrap();
    let got = rustix::io::read(&input, &mut [0; 64]);
    assert_eq!(got, Err(rustix::io::Errno::AGAIN), "read in the background");
    drop((input, node.1));
    node.0.ended(OK, NodeEnd::Ended);
    ctl.event(JobEvent::Finished(record(8, JobState::Completed, OK)));
    assert_eq!(srun.finish().code, 0);
}

/// As `started`, keeping the descriptors.
fn started_keeping(site: &Site, ctl: &mut Scripted) -> (Scripted, Vec<OwnedFd>) {
    ctl.submitted(8);
    ctl.event(JobEvent::Started(run_info(8, &[HERE], 1)));
    let mut node = site.node();
    let (_, fds) = node.knock();
    (node, fds)
}

fn a_pty_step_has_the_terminal_raw_and_puts_it_back() {
    let site = Site::new();
    let (_person, slave) = terminal();
    let command = on_terminal(
        &site,
        &slave,
        "exec \"$0\" \"$@\"",
        "srun",
        &["--pty", "bash"],
    );
    assert!(canonical(&slave));
    let srun = Running::start(command);
    let mut ctl = site.controller();
    let (spec, ..) = ctl.submitted(8);
    assert!(spec.tasks.pty.is_some());
    ctl.event(JobEvent::Started(run_info(8, &[HERE], 1)));
    let mut node = site.node();
    let (_, fds) = node.knock();
    node.send(&FromStep::Started);
    let until = Instant::now() + PATIENCE;
    while canonical(&slave) {
        assert!(Instant::now() < until, "the terminal never became raw");
        thread::sleep(Duration::from_millis(5));
    }
    drop(fds);
    node.ended(OK, NodeEnd::Ended);
    ctl.event(JobEvent::Finished(record(8, JobState::Completed, OK)));
    assert_eq!(srun.finish().code, 0);
    assert!(canonical(&slave), "the terminal stayed raw");
}

fn ctrl_c_reaches_the_command_of_salloc() {
    let site = Site::new();
    let (mut person, slave) = terminal();
    let inner = "trap 'echo interrupted; exit 5' INT; echo ready; sleep 10";
    let command = on_terminal(
        &site,
        &slave,
        "exec \"$0\" \"$@\"",
        "salloc",
        &["sh", "-c", inner],
    );
    let salloc = Running::start(command);
    let mut ctl = site.controller();
    ctl.submitted(9);
    ctl.event(JobEvent::Started(run_info(9, &[HERE], 1)));
    salloc.shows(false, "ready");
    thread::sleep(Duration::from_millis(100));
    person.write_all(b"\x03").unwrap();
    assert_eq!(
        ctl.request(),
        Request::Relinquish {
            job: JobId(9),
            exit: exit_code(5),
        }
    );
    ctl.reply(Reply::Failed(Vec::new()));
    ctl.event(JobEvent::Finished(record(
        9,
        JobState::Failed,
        exit_code(5),
    )));
    let done = salloc.finish();
    assert_eq!((done.code, done.out.as_str()), (5, "ready\ninterrupted\n"));
}

tests![
    typed_input_is_copied_while_srun_is_in_front,
    typed_input_is_left_alone_by_a_background_srun,
    a_pty_step_has_the_terminal_raw_and_puts_it_back,
    ctrl_c_reaches_the_command_of_salloc,
];
