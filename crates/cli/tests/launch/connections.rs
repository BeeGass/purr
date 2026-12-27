//! The way to the controller and the nodes, and what a command does when one of them is lost,
//! comes back or is upgraded.

use std::io::Write;
use std::process::Stdio;
use std::thread;
use std::time::{Duration, Instant};

use purr_core::ids::JobId;
use purr_core::job::{JobState, NodeEnd};
use purr_core::msg::{JobEvent, Request};
use purr_core::step::{FromStep, Knock, ToStep};
use purr_net::{Conn, Role, ServerMsg};
use rustix::process::Signal;

use crate::{
    AWAY, HERE, OK, Running, Scripted, Site, accept, exit_code, greeted, listen, read_fd, record,
    run_info, started, step_command, tunnel,
};

/// Another node with an address of this host: one host can be several nodes.
const TWIN: (&str, &str) = ("n2", "127.0.0.1");

fn the_gate_of_this_host_leads_to_the_other_nodes() {
    let site = Site::new();
    let gate = listen(&site.path().join("gate.sock"));
    let srun = Running::quiet(site.command("srun", &["-N2", "true"]));
    let mut ctl = site.controller();
    ctl.submitted(8);
    ctl.event(JobEvent::Started(run_info(8, &[HERE, TWIN], 1)));
    let mut here = site.node();
    let (_, fds) = here.knock();
    assert_eq!(fds.len(), 3);
    drop(fds);
    let mut there = Scripted(Conn::new(accept(&gate)));
    assert_eq!(there.receive::<String>(), "n2");
    let (knock, fds) = there.knock();
    assert!(matches!(knock, Knock::Attach(_)), "{knock:?}");
    assert!(fds.is_empty());
    for node in [&mut here, &mut there] {
        node.ended(OK, NodeEnd::Ended);
    }
    ctl.event(JobEvent::Finished(record(8, JobState::Completed, OK)));
    let done = srun.finish();
    assert_eq!((done.code, done.err.as_str()), (0, ""));
}

/// The first node empties a file that all of them write to, so the others are told only once
/// it has started, and then hear what it was told meanwhile.
fn srun_holds_nodes_back_that_share_the_output_file() {
    let site = Site::new();
    let srun = Running::quiet(site.command("srun", &["-N2", "-o", "out", "true"]));
    let mut ctl = site.controller();
    ctl.submitted(8);
    ctl.event(JobEvent::Started(run_info(8, &[HERE, AWAY], 1)));
    let mut first = site.node();
    let (knock, fds) = first.knock();
    assert!(matches!(knock, Knock::Attach(_)));
    drop(fds);
    srun.signal(Signal::USR1);
    // Under the number that it has where the tasks run.
    let usr1 = ToStep::Signal(10);
    assert_eq!(first.receive::<ToStep>(), usr1);
    thread::sleep(Duration::from_millis(100));
    assert!(site.ctl.accept().is_err(), "the second was told too early");
    first.send(&FromStep::Started);
    let mut second = tunnel(&site.ctl, "n2");
    let (knock, _) = second.knock();
    assert!(matches!(knock, Knock::Attach(_)));
    assert_eq!(second.receive::<ToStep>(), usr1);
    first.ended(OK, NodeEnd::Ended);
    second.ended(OK, NodeEnd::Ended);
    ctl.event(JobEvent::Finished(record(8, JobState::Completed, OK)));
    let done = srun.finish();
    assert_eq!((done.code, done.err.as_str()), (0, ""));
}

fn a_login_host_reaches_the_nodes_through_the_controller() {
    let site = Site::new();
    site.without_node();
    let srun = Running::quiet(site.command("srun", &["true"]));
    let mut ctl = site.controller();
    ctl.submitted(8);
    ctl.event(JobEvent::Started(run_info(8, &[HERE, AWAY], 1)));
    let mut first = tunnel(&site.ctl, "n1");
    let mut second = tunnel(&site.ctl, "n2");
    for node in [&mut first, &mut second] {
        let (knock, fds) = node.knock();
        assert!(matches!(knock, Knock::Attach(_)), "{knock:?}");
        assert!(fds.is_empty());
        node.ended(OK, NodeEnd::Ended);
    }
    ctl.event(JobEvent::Finished(record(8, JobState::Completed, OK)));
    let done = srun.finish();
    assert_eq!((done.code, done.err.as_str()), (0, ""));
}

fn a_step_on_a_login_host_asks_where_its_job_runs() {
    let site = Site::new();
    site.without_node();
    let srun = Running::quiet(step_command(&site, &["true"]));
    let mut ctl = site.controller();
    assert_eq!(ctl.request(), Request::Watch(JobId(5)));
    ctl.event(JobEvent::Started(run_info(5, &[HERE], 1)));
    let mut node = tunnel(&site.ctl, "n1");
    let (knock, fds) = node.knock();
    assert!(matches!(knock, Knock::Step(_)), "{knock:?}");
    assert!(fds.is_empty());
    node.send(&FromStep::Refused("no".into()));
    let done = srun.finish();
    let said = "srun: error: Unable to create step for job 5: no\n";
    assert_eq!((done.code, done.err.as_str()), (1, said));
    // It was asked through the controller already: there is nowhere else to look.
    assert!(site.ctl.accept().is_err(), "asked again");
}

/// Loses the controller, which comes back as a newer one, and returns the connection that the
/// command then holds the job with.
fn upgrade_controller(site: &Site, ctl: Scripted, job: u32) -> Scripted {
    drop(ctl);
    let mut newer = site.controller();
    assert_eq!(newer.request(), Request::Reattach(JobId(job)));
    newer.send(&ServerMsg::WrongVersion {
        protocol: purr_core::msg::PROTOCOL + 1,
        version: "99".into(),
    });
    let (mut holder, role) = greeted(&site.ctl);
    assert_eq!(role, Role::Holder(JobId(job)));
    holder.send(&true);
    holder
}

fn srun_keeps_its_tasks_when_the_controller_is_upgraded() {
    let site = Site::new();
    let srun = Running::quiet(site.command("srun", &["true"]));
    let mut ctl = site.controller();
    let mut node = started(&site, &mut ctl);
    let mut holder = upgrade_controller(&site, ctl, 8);
    node.task(0, exit_code(6));
    node.ended(exit_code(6), NodeEnd::Ended);
    // The end of the job is still the controller's to say.
    thread::sleep(Duration::from_millis(100));
    holder.send(&false);
    let done = srun.finish();
    let said = "srun: error: n1: task 0: Exited with exit code 6\n";
    assert_eq!((done.code, done.err.as_str()), (6, said));
}

fn salloc_hears_the_end_from_an_upgraded_controller() {
    let site = Site::new();
    let salloc = Running::quiet(site.command("salloc", &["-K", "sleep", "30"]));
    let mut ctl = site.controller();
    ctl.submitted(9);
    ctl.event(JobEvent::Started(run_info(9, &[HERE], 1)));
    salloc.shows(true, "ready for job");
    let mut holder = upgrade_controller(&site, ctl, 9);
    thread::sleep(Duration::from_millis(100));
    holder.send(&false);
    let done = salloc.finish();
    assert_eq!(done.code, 1, "{}", done.err);
    assert!(
        done.err
            .ends_with("salloc: Job allocation 9 has been revoked.\n")
    );
}

fn srun_keeps_its_job_when_the_controller_goes() {
    let site = Site::new();
    let srun = Running::quiet(site.command("srun", &["true"]));
    let mut ctl = site.controller();
    let mut node = started(&site, &mut ctl);
    drop(ctl);
    let mut ctl = site.controller();
    assert_eq!(ctl.request(), Request::Reattach(JobId(8)));
    ctl.event(JobEvent::Started(run_info(8, &[HERE], 1)));
    node.ended(OK, NodeEnd::Ended);
    ctl.event(JobEvent::Finished(record(8, JobState::Completed, OK)));
    let done = srun.finish();
    assert_eq!((done.code, done.err.as_str()), (0, ""));
    site.nobody_else_knocks();
}

/// The controller comes back and never confirms what the node said, as after a crash that
/// lost the node's report.
fn a_lost_controller_is_not_waited_for_long() {
    let site = Site::new();
    let srun = Running::quiet(site.command("srun", &["true"]));
    let mut ctl = site.controller();
    let mut node = started(&site, &mut ctl);
    drop(ctl);
    let mut ctl = site.controller();
    assert_eq!(ctl.request(), Request::Reattach(JobId(8)));
    ctl.event(JobEvent::Started(run_info(8, &[HERE], 1)));
    node.task(0, exit_code(6));
    let told = Instant::now();
    node.ended(exit_code(6), NodeEnd::Ended);
    let done = srun.finish();
    let waited = told.elapsed();
    let said = "srun: error: n1: task 0: Exited with exit code 6\n";
    assert_eq!((done.code, done.err.as_str()), (6, said));
    assert!(
        waited > Duration::from_secs(8) && waited < Duration::from_secs(15),
        "{waited:?}"
    );
}

/// A node daemon that restarts takes the knocks it has not passed on yet with it.
fn srun_knocks_again_when_a_node_loses_its_knock() {
    let site = Site::new();
    let mut command = site.command("srun", &["-N2", "cat"]);
    command.stdin(Stdio::piped());
    let mut srun = Running::start(command);
    let mut input = srun.child.stdin.take().unwrap();
    let mut ctl = site.controller();
    ctl.submitted(8);
    ctl.event(JobEvent::Started(run_info(8, &[HERE, AWAY], 1)));
    let mut here = site.node();
    let (_, fds) = here.knock();
    let mut away = tunnel(&site.ctl, "n2");
    away.knock();
    away.send(&FromStep::Started);
    // Typed before the task here exists.
    input.write_all(b"data\n").unwrap();
    drop(input);
    thread::sleep(Duration::from_millis(100));
    // The daemon goes, and it takes a moment until it is back.
    let socket = site.path().join("node.sock");
    std::fs::remove_file(&socket).unwrap();
    drop((here, fds));
    thread::sleep(Duration::from_millis(700));
    let back = listen(&socket);
    let mut here = Scripted(Conn::new(accept(&back)));
    let (knock, mut fds) = here.knock();
    assert!(matches!(knock, Knock::Attach(_)), "{knock:?}");
    assert_eq!(fds.len(), 3);
    here.send(&FromStep::Started);
    // Nothing of the input was lost on the way.
    assert_eq!(read_fd(fds.remove(0)), b"data\n");
    assert_eq!(away.receive::<ToStep>(), ToStep::Stdin(b"data\n".to_vec()));
    assert_eq!(away.receive::<ToStep>(), ToStep::StdinEnd);
    drop(fds);
    for node in [&mut here, &mut away] {
        node.ended(OK, NodeEnd::Ended);
    }
    ctl.event(JobEvent::Finished(record(8, JobState::Completed, OK)));
    let done = srun.finish();
    assert_eq!((done.code, done.err.as_str()), (0, ""));
}

tests![
    the_gate_of_this_host_leads_to_the_other_nodes,
    srun_holds_nodes_back_that_share_the_output_file,
    a_login_host_reaches_the_nodes_through_the_controller,
    a_step_on_a_login_host_asks_where_its_job_runs,
    srun_keeps_its_tasks_when_the_controller_is_upgraded,
    salloc_hears_the_end_from_an_upgraded_controller,
    srun_keeps_its_job_when_the_controller_goes,
    a_lost_controller_is_not_waited_for_long,
    srun_knocks_again_when_a_node_loses_its_knock,
];
