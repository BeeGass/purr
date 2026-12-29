//! Steps with PMI: the server that connects the tasks of an MPI step, what it starts for and
//! how it ends, and what its tasks can do to it.

use std::collections::BTreeSet;
use std::path::Path;

use purr_core::job::{EndCause, Exit};
use purr_core::mpi::Up;
use purr_core::msg::CtlMsg;
use purr_core::spec::JobKind;
use purr_core::step::{FromStep, StepSpec, ToStep};
use purr_core::trace::Kind;

use crate::fixture::{Client, Ctl, Job, Node, alive, me, request, step, wait_until};

tests!(
    tasks_are_connected_by_pmi1_and_pmi2,
    a_server_is_started_only_for_a_program_that_speaks,
    a_rank_that_aborts_ends_its_step,
    a_rank_that_aborts_and_leaves_at_once_is_heard,
    words_a_server_cannot_understand_cost_no_more_than_their_step,
    a_server_that_dies_fails_its_step,
    a_shepherd_that_is_killed_takes_its_server_along,
    the_client_hears_how_much_input_is_taken,
    pmix_tasks_are_told_where_their_server_is,
);

/// A step that offers `mpi`, running `command` under bash, which can redirect to any
/// descriptor.
fn mpi_step(job: &Job, mpi: &str, tasks: u32, command: &str) -> StepSpec {
    let mut spec = step("", &job.work());
    spec.argv = vec!["/bin/bash".into(), "-c".into(), command.into()];
    spec.env
        .extend_from_slice(format!("SLURM_MPI_TYPE={mpi}\0").as_bytes());
    spec.ntasks = Some(tasks);
    spec.tasks.overcommit = true;
    spec
}

/// The command that runs the PMI client of these tests.
fn client(args: &str) -> String {
    format!("exec {} pmi-client {args} <&$PMI_FD", me())
}

/// Speaks enough to have the server started, then finds it: it is a child of the shepherd.
const SERVER: &str = "echo 'cmd=init pmi_version=1 pmi_subversion=1' >&$PMI_FD; \
    read -r -u $PMI_FD answer; server=$(ps -o pid=,args= --ppid $PPID | \
    awk '$2 == \"purr\" && $3 == \"pmi\" { print $1 }')";

fn ask(node: &Node, job: &Job, spec: StepSpec) -> Client {
    Client::knock(node, &request(job, spec), &[])
}

fn started(ctl: &Ctl) -> (Node, Job) {
    let mut node = ctl.node("n1");
    let job = Job::new(&node, JobKind::Alloc);
    job.launch(&mut node);
    (node, job)
}

fn sorted(text: &str) -> BTreeSet<String> {
    text.lines().map(str::to_owned).collect()
}

fn traced(ctl: &Ctl) -> (Node, Job) {
    let mut setup = crate::fixture::Setup::default();
    setup.params.trace_phases = true;
    let mut node = ctl.start("n1", setup);
    let job = Job::new(&node, JobKind::Alloc);
    job.launch(&mut node);
    (node, job)
}

fn check_bootstrap(mut node: Node, job: &Job, kind: Kind, count: usize) {
    node.send(&CtlMsg::End {
        run: job.run(),
        cause: EndCause::Released(Exit::default()),
    });
    let trace = node.report(job.run()).trace.unwrap();
    assert_eq!(
        trace
            .intervals
            .iter()
            .filter(|i| i.kind == kind && i.step.is_some() && i.ok)
            .count(),
        count
    );
}

fn tasks_are_connected_by_pmi1_and_pmi2() {
    let ctl = Ctl::new();
    let (node, job) = traced(&ctl);
    for version in ["1", "2"] {
        let command = client(&format!("{version} hello"));
        let outcome = ask(&node, &job, mpi_step(&job, "pmi2", 3, &command)).finish();
        let expected = (0..3)
            .map(|r| format!("rank {r} of 3 mapping (vector,(0,1,3)): card 0, card 1, card 2"));
        assert_eq!(
            sorted(&outcome.text(false)),
            expected.collect(),
            "{outcome:?}"
        );
        assert!(outcome.exits.values().all(|e| e.success()), "{outcome:?}");
        // All the tasks are on one node, so nothing had to leave it.
        assert_eq!(outcome.mpi, [], "PMI-{version}");

        let command = client(&format!("{version} names"));
        let outcome = ask(&node, &job, mpi_step(&job, "pmi2", 2, &command)).finish();
        let found = if version == "1" {
            "found port-of-0"
        } else {
            "found port of 0"
        };
        assert!(outcome.text(false).contains(found), "{outcome:?}");
        assert!(outcome.exits.values().all(|e| e.success()), "{outcome:?}");
    }
    check_bootstrap(node, &job, Kind::Pmi, 4);
}

fn a_server_is_started_only_for_a_program_that_speaks() {
    let ctl = Ctl::new();
    let (node, job) = started(&ctl);
    let silent = "ps -o args= --ppid $PPID; echo $PMI_RANK/$PMI_SIZE ${PMI_FD:+kept}";
    let outcome = ask(&node, &job, mpi_step(&job, "pmi2", 1, silent)).finish();
    let said = outcome.text(false);
    assert!(said.contains("0/1 kept"), "{outcome:?}");
    assert!(!said.contains("purr pmi"), "{outcome:?}");

    // What it starts is gone with the step.
    let speaking = format!("{SERVER}; echo $server");
    let outcome = ask(&node, &job, mpi_step(&job, "pmi2", 1, &speaking)).finish();
    let server: u32 = outcome.text(false).trim().parse().unwrap();
    wait_until("the server to end", || !alive(server));
}

fn a_rank_that_aborts_ends_its_step() {
    let ctl = Ctl::new();
    let (node, job) = started(&ctl);
    for version in ["1", "2"] {
        let command = client(&format!("{version} abort 1 9"));
        let outcome = ask(&node, &job, mpi_step(&job, "pmi2", 2, &command)).finish();
        let abort = outcome.mpi.iter().find(|up| {
            matches!(
                up,
                Up::Abort {
                    rank: 1,
                    code: None,
                    ..
                }
            )
        });
        assert!(abort.is_some(), "{outcome:?}");
        let killed = |e: &Exit| i32::from(e.signal) == libc::SIGKILL;
        assert!(outcome.exits.values().all(killed), "{outcome:?}");
        assert!(
            outcome.text(true).contains("DUE to SIGNAL Killed"),
            "{outcome:?}"
        );
    }
}

fn a_rank_that_aborts_and_leaves_at_once_is_heard() {
    let ctl = Ctl::new();
    let (node, job) = started(&ctl);
    let greeted = "echo 'cmd=init pmi_version=1 pmi_subversion=1' >&$PMI_FD; \
        read -r -u $PMI_FD answer; ";
    for greeting in ["", greeted] {
        for _ in 0..8 {
            let command = format!("{greeting}echo 'cmd=abort exitcode=3' >&$PMI_FD; exit 3");
            let outcome = ask(&node, &job, mpi_step(&job, "pmi2", 1, &command)).finish();
            let heard = |up: &Up| matches!(up, Up::Abort { rank: 0, .. });
            assert!(outcome.mpi.iter().any(heard), "{command}: {outcome:?}");
        }
    }
}

fn words_a_server_cannot_understand_cost_no_more_than_their_step() {
    let ctl = Ctl::new();
    let (node, job) = started(&ctl);
    let long = "head -c 70000 /dev/zero | tr '\\0' a >&$PMI_FD; sleep 0.2";
    let commands = [
        long,
        "printf 'cmd=init pmi_version=1\\n\\x01\\x02 nonsense\\n' >&$PMI_FD; sleep 0.2",
        "printf '999999cmd=x;' >&$PMI_FD; sleep 0.2",
        "printf 'mcmd=spawn\\nnprocs=1\\nendcmd\\ncmd=barrier_in\\n' >&$PMI_FD; sleep 0.2",
        "for i in $(seq 3000); do echo cmd=barrier_in; done >&$PMI_FD; sleep 0.2",
        "exec {PMI_FD}>&-; sleep 0.2",
    ];
    for command in commands {
        let outcome = ask(&node, &job, mpi_step(&job, "pmi2", 2, command)).finish();
        assert!(
            outcome.exits.values().all(|e| e.success()),
            "{command}: {outcome:?}"
        );
    }
    let refused = "printf 'cmd=put kvsname=x key=k value=%020000d\\n' 0 >&$PMI_FD; \
        read -r -u $PMI_FD a; echo $a; \
        printf 'mcmd=spawn\\ntotspawns=1\\nspawnssofar=1\\nendcmd\\n' >&$PMI_FD; \
        read -r -u $PMI_FD a; echo $a";
    let outcome = ask(&node, &job, mpi_step(&job, "pmi2", 1, refused)).finish();
    let said = outcome.text(false);
    assert!(
        said.contains("cmd=put_result rc=1 msg=too_long"),
        "{outcome:?}"
    );
    assert!(
        said.contains("cmd=spawn_result rc=-1 msg=not_supported"),
        "{outcome:?}"
    );
    // The daemon and the job's shepherd go on serving.
    let outcome = ask(&node, &job, mpi_step(&job, "pmi2", 2, &client("1"))).finish();
    assert!(outcome.exits.values().all(|e| e.success()), "{outcome:?}");
}

fn a_server_that_dies_fails_its_step() {
    let ctl = Ctl::new();
    let (node, job) = started(&ctl);
    let command = format!("{SERVER}; kill -9 $server; sleep 30");
    let outcome = ask(&node, &job, mpi_step(&job, "pmi2", 1, &command)).finish();
    assert!(
        outcome.text(true).contains("the PMI server ended"),
        "{outcome:?}"
    );
    assert!(
        outcome.mpi.iter().any(|up| matches!(up, Up::Abort { .. })),
        "{outcome:?}"
    );
    let ran_on = outcome.exits.values().any(|e| e.success());
    assert!(!ran_on, "{outcome:?}");
}

fn a_shepherd_that_is_killed_takes_its_server_along() {
    let ctl = Ctl::new();
    let (node, job) = started(&ctl);
    let note = job.work().join("server");
    let command = format!(
        "{SERVER}; echo $server >{}.new; mv {0}.new {0}; sleep 0.3; kill -9 $PPID; sleep 30",
        note.display()
    );
    let _client = ask(&node, &job, mpi_step(&job, "pmi2", 1, &command));
    wait_until("the task to find its server", || Path::new(&note).exists());
    let server: u32 = std::fs::read_to_string(&note)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    wait_until("the server to end", || !alive(server));
}

fn the_client_hears_how_much_input_is_taken() {
    let ctl = Ctl::new();
    let (node, job) = started(&ctl);
    let mut client = ask(&node, &job, mpi_step(&job, "pmi2", 1, "cat >/dev/null"));
    client.wait_for(|m| matches!(m, FromStep::Started));
    for _ in 0..3 {
        client.send(&ToStep::Stdin(vec![b'x'; 100_000]));
    }
    client.send(&ToStep::StdinEnd);
    let outcome = client.finish();
    assert_eq!(outcome.took, Some(300_000), "{outcome:?}");

    // Without PMI nothing is told.
    let mut spec = mpi_step(&job, "none", 1, "cat >/dev/null");
    spec.env = step("", &job.work()).env;
    let mut client = ask(&node, &job, spec);
    client.wait_for(|m| matches!(m, FromStep::Started));
    client.send(&ToStep::Stdin(vec![b'x'; 100_000]));
    client.send(&ToStep::StdinEnd);
    assert_eq!(client.finish().took, None);
}

fn pmix_tasks_are_told_where_their_server_is() {
    if let Err(e) = purr_sys::pmix::version() {
        println!("skipped: {e}");
        return;
    }
    let ctl = Ctl::new();
    let (node, job) = traced(&ctl);
    let command = "echo $PMIX_RANK ${PMIX_NAMESPACE%.*.*}; env | grep -q ^PMIX_SERVER_URI && \
        test -d $PMIX_SERVER_TMPDIR && echo served $PMIX_SERVER_TMPDIR";
    let outcome = ask(&node, &job, mpi_step(&job, "pmix", 2, command)).finish();
    let said = sorted(&outcome.text(false));
    assert!(said.contains("0 slurm.pmix"), "{outcome:?}");
    assert!(said.contains("1 slurm.pmix"), "{outcome:?}");
    let dir = said.iter().find_map(|l| l.strip_prefix("served "));
    let dir = Path::new(dir.expect("a server"));
    wait_until("the files of the session to go", || !dir.exists());
    check_bootstrap(node, &job, Kind::Pmix, 1);
}
