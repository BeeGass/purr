//! `--mpi`, and the part of `srun` in an MPI step: what its nodes tell each other through it,
//! and what happens when one of them aborts or is lost.

use std::io::Write;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use purr_core::job::NodeEnd;
use purr_core::mpi::{Down, Up};
use purr_core::step::{FromStep, Knock, StepNode, ToStep};

use crate::{
    AWAY, HERE, OK, PATIENCE, Running, Scripted, Site, grant, killed, read_fd, run_info,
    step_command, tunnel,
};

const SIGKILL: i32 = 9;

fn the_environment(knock: &Knock) -> Vec<String> {
    let (Knock::Step(request) | Knock::StepWith(request, _)) = knock else {
        panic!("{knock:?}");
    };
    let entries = request.spec.env.split(|&b| b == 0);
    let text = entries.map(|e| String::from_utf8_lossy(e).into_owned());
    text.filter(|e| !e.is_empty()).collect()
}

/// A step of job 5 on two nodes, one task on each, the first of them this host.
fn two_nodes(site: &Site, mut command: Command) -> (Running, Scripted, Scripted) {
    command.env("SLURM_JOB_ID", "5");
    let srun = Running::start(command);
    let mut first = site.node();
    let (knock, fds) = first.knock();
    assert!(matches!(knock, Knock::StepWith(..)));
    assert!(the_environment(&knock).contains(&"SLURM_MPI_TYPE=pmi2".to_owned()));
    // Its standard streams: the tasks here get them.
    thread::spawn(move || fds.into_iter().take(1).map(read_fd).count());
    let share = |rank| StepNode {
        rank,
        first_task: rank,
        tasks: 1,
        cpus: 1,
    };
    first.send(&FromStep::Granted {
        info: run_info(5, &[HERE, AWAY], 1),
        step: 0,
        layout: vec![share(0), share(1)],
    });
    let mut second = tunnel(&site.ctl, "n2");
    assert!(matches!(second.knock().0, Knock::JoinWith(..)));
    first.send(&FromStep::Started);
    second.send(&FromStep::Started);
    (srun, first, second)
}

/// The next message but for the end of the input, which nothing here waits for.
fn next(node: &mut Scripted) -> ToStep {
    loop {
        match node.receive() {
            ToStep::StdinEnd => {}
            other => return other,
        }
    }
}

fn pmi_step(site: &Site) -> (Running, Scripted, Scripted) {
    let mut command = site.command("srun", &["--mpi=pmi2", "-N2", "true"]);
    command.stdin(Stdio::null());
    two_nodes(site, command)
}

fn fence(data: &str) -> FromStep {
    FromStep::Mpi(Up::Fence {
        group: Vec::new(),
        among: vec![0, 1],
        data: data.into(),
    })
}

fn the_data_of_a_fence_goes_to_every_node_once_all_are_there() {
    let site = Site::new();
    let (srun, mut first, mut second) = pmi_step(&site);
    second.send(&fence("two"));
    thread::sleep(Duration::from_millis(50));
    first.send(&fence("one "));
    let all = Down::Fence {
        group: Vec::new(),
        data: Arc::new(b"one two".to_vec()),
        more: false,
    };
    for node in [&mut first, &mut second] {
        assert_eq!(next(node), ToStep::Mpi(all.clone()));
    }
    for (task, node) in [&mut first, &mut second].into_iter().enumerate() {
        node.task(task as u32, OK);
        node.ended(OK, NodeEnd::Ended);
    }
    let done = srun.finish();
    assert_eq!((done.code, done.err.as_str()), (0, ""));
}

fn an_abort_ends_the_tasks_of_every_node() {
    let site = Site::new();
    for (code, status) in [(Some(7), 7), (None, 128 + SIGKILL)] {
        let (srun, mut first, mut second) = pmi_step(&site);
        second.send(&FromStep::Mpi(Up::Abort {
            rank: 1,
            code,
            why: "enough".into(),
        }));
        for (task, node) in [&mut first, &mut second].into_iter().enumerate() {
            assert_eq!(next(node), ToStep::Signal(SIGKILL));
            node.task(task as u32, killed(9));
            node.ended(killed(9), NodeEnd::Ended);
        }
        let done = srun.finish();
        assert_eq!(done.code, status, "{}", done.err);
        let said = "Job step aborted: Waiting up to 32 seconds for job step to finish.";
        assert!(done.err.contains(said), "{}", done.err);
        assert!(done.err.contains("Killed"), "{}", done.err);
    }
}

fn a_node_that_is_lost_ends_an_mpi_step() {
    let site = Site::new();
    let (srun, mut first, second) = pmi_step(&site);
    drop(second);
    assert_eq!(next(&mut first), ToStep::Signal(SIGKILL));
    first.task(0, killed(9));
    first.ended(killed(9), NodeEnd::Ended);
    let done = srun.finish();
    assert_ne!(done.code, 0);
    assert!(
        done.err.contains("Lost connection to node n2"),
        "{}",
        done.err
    );
}

/// The bytes of input that come to `node` until none has come for a while.
fn input_until_quiet(node: &mut Scripted) -> usize {
    let stream = node.0.stream();
    stream
        .set_read_timeout(Some(Duration::from_millis(300)))
        .unwrap();
    let mut bytes = 0;
    while let Ok(Some(ToStep::Stdin(data))) = node.0.recv::<ToStep>() {
        bytes += data.len();
    }
    node.0.stream().set_read_timeout(Some(PATIENCE)).unwrap();
    bytes
}

fn no_more_input_goes_to_a_node_than_its_tasks_take() {
    let site = Site::new();
    let mut command = site.command("srun", &["--mpi=pmi2", "-N2", "true"]);
    command.stdin(Stdio::piped());
    let (mut srun, mut first, mut second) = two_nodes(&site, command);
    let mut input = srun.child.stdin.take().unwrap();
    // More than the node may get before it says that it was taken.
    thread::spawn(move || input.write_all(&vec![b'x'; 8 << 20]));
    second.send(&FromStep::Took(0));
    let got = input_until_quiet(&mut second);
    assert!(got > 0 && got < 4 << 20, "{got}");
    second.send(&FromStep::Took(got as u64));
    assert!(input_until_quiet(&mut second) > 0);
    for (task, node) in [&mut first, &mut second].into_iter().enumerate() {
        node.task(task as u32, OK);
        node.ended(OK, NodeEnd::Ended);
    }
    assert_eq!(srun.finish().code, 0);
}

fn the_types_of_mpi_are_listed_and_unknown_ones_refused() {
    let site = Site::new();
    let done = Running::quiet(site.command("srun", &["--mpi=list"])).finish();
    assert_eq!((done.code, done.err.as_str()), (0, ""));
    assert!(
        done.out
            .starts_with("MPI plugin types are...\n\tnone\n\tpmi2\n"),
        "{}",
        done.out
    );
    let done = Running::quiet(site.command("srun", &["--mpi=cray_shasta", "true"])).finish();
    let said = "srun: error: MPI: Cannot create context for mpi/cray_shasta\n\
                srun: error: MPI: Unable to load any plugin\n\
                srun: error: Invalid MPI type 'cray_shasta', --mpi=list for acceptable types\n";
    assert_eq!((done.code, done.err.as_str()), (1, said));
}

fn the_option_overrides_the_variable_which_overrides_the_configuration() {
    let site = Site::new();
    let conf = site.path().join("slurm.conf");
    std::fs::write(&conf, "ClusterName=c\nMpiDefault=pmix_v4\n").unwrap();
    let offered = |args: &[&str], variable: Option<&str>| {
        let mut command = step_command(&site, &[args, &["true"]].concat());
        command.env("SLURM_CONF", &conf);
        command.envs(variable.map(|v| ("SLURM_MPI_TYPE", v)));
        let srun = Running::quiet(command);
        let mut node = site.node();
        let (knock, fds) = node.knock();
        drop(fds);
        grant(&mut node, 0, 1);
        node.ended(OK, NodeEnd::Ended);
        assert_eq!(srun.finish().code, 0);
        let env = the_environment(&knock);
        env.into_iter()
            .find_map(|e| e.strip_prefix("SLURM_MPI_TYPE=").map(str::to_owned))
    };
    assert_eq!(offered(&[], None).as_deref(), Some("pmix_v4"));
    assert_eq!(offered(&[], Some("pmi2")).as_deref(), Some("pmi2"));
    assert_eq!(
        offered(&["--mpi=PMIx"], Some("pmi2")).as_deref(),
        Some("pmix")
    );
    assert_eq!(offered(&["--mpi=none"], Some("pmi2")), None);
    assert_eq!(offered(&[], Some("none")), None);
    // A plugin of Slurm's own in the file costs a warning, not the command.
    std::fs::write(&conf, "ClusterName=c\nMpiDefault=cray_shasta\n").unwrap();
    let mut command = step_command(&site, &["true"]);
    command.env("SLURM_CONF", &conf);
    let srun = Running::quiet(command);
    let mut node = site.node();
    let (knock, fds) = node.knock();
    drop(fds);
    grant(&mut node, 0, 1);
    node.ended(OK, NodeEnd::Ended);
    let done = srun.finish();
    let said = "srun: warning: MpiDefault=cray_shasta is not offered; the tasks get no PMI\n";
    assert_eq!((done.code, done.err.as_str()), (0, said));
    assert!(
        the_environment(&knock)
            .iter()
            .all(|e| !e.starts_with("SLURM_MPI_TYPE="))
    );
}

tests![
    the_data_of_a_fence_goes_to_every_node_once_all_are_there,
    an_abort_ends_the_tasks_of_every_node,
    a_node_that_is_lost_ends_an_mpi_step,
    no_more_input_goes_to_a_node_than_its_tasks_take,
    the_types_of_mpi_are_listed_and_unknown_ones_refused,
    the_option_overrides_the_variable_which_overrides_the_configuration,
];
