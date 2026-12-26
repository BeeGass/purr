//! Jobs over several nodes, here several node daemons on one machine. A client reaches the
//! socket of each node itself, as it does through the tunnel's gate.

use std::io::Write;

use purr_core::job::{EndCause, Exit, NodeEnd};
use purr_core::msg::CtlMsg;
use purr_core::spec::JobKind;
use purr_core::step::{FromStep, Knock, StepPart, StepRequest, StepSpec, ToStep};

use crate::fixture::{Client, Ctl, Job, Node, Streams, peer, read_all, sh, share, step};

tests!(
    input_reaches_the_tasks_of_every_node,
    an_srun_job_runs_on_every_node_it_was_given,
    a_step_of_an_allocation_spans_its_nodes,
    a_node_waits_for_its_client_though_others_are_done,
);

/// A job with one core on each node, of which the first is rank 0.
fn over(nodes: &[&Node], kind: JobKind) -> Job {
    let mut job = Job::new(nodes[0], kind);
    for (rank, node) in nodes.iter().enumerate().skip(1) {
        let rank = u32::try_from(rank).unwrap();
        job.alloc().push(share(node, rank));
        job.info.peers.push(peer(node, rank));
    }
    job
}

fn launch(job: &Job, nodes: &mut [&mut Node]) {
    for (rank, node) in nodes.iter_mut().enumerate() {
        node.send(&job.launch_message(u32::try_from(rank).unwrap()));
    }
}

const SAY: &str = "echo $SLURMD_NODENAME $SLURM_NODEID $SLURM_PROCID; exit $SLURM_PROCID";

fn an_srun_job_runs_on_every_node_it_was_given() {
    let ctl = Ctl::new();
    let (mut a, mut b) = (ctl.node("n1"), ctl.node("n2"));
    let mut job = over(&[&a, &b], JobKind::Run);
    job.spec().argv = sh(SAY);
    let run = job.run();
    launch(&job, &mut [&mut a, &mut b]);
    let first = Client::knock(&a, &Knock::Attach(run), &[]);
    let second = Client::knock(&b, &Knock::Attach(run), &[]);
    let (first, second) = (first.finish(), second.finish());
    assert_eq!(first.text(false), "n1 0 0\n", "{first:?}");
    assert_eq!(second.text(false), "n2 1 1\n", "{second:?}");
    assert_eq!(first.ended.unwrap().0, Exit::default());
    assert_eq!(second.ended.unwrap().0, Exit { code: 1, signal: 0 });
    assert_eq!(a.report(run).exit, Exit::default());
    assert_eq!(b.report(run).exit, Exit { code: 1, signal: 0 });
}

/// As `srun` on the first node does: its own input goes in as a descriptor, and as messages
/// to the other nodes.
fn input_reaches_the_tasks_of_every_node() {
    let ctl = Ctl::new();
    let (mut a, mut b) = (ctl.node("n1"), ctl.node("n2"));
    let mut job = over(&[&a, &b], JobKind::Run);
    job.spec().argv = sh("read l; echo $l");
    let run = job.run();
    launch(&job, &mut [&mut a, &mut b]);
    let (first, mut streams) = Streams::attach(&a, &Knock::Attach(run));
    // Of two tasks neither has the client's streams itself: output comes as messages.
    let mut second = Client::knock(&b, &Knock::Attach(run), &[]);
    streams.stdin.write_all(b"word\n").unwrap();
    drop(streams.stdin);
    second.send(&ToStep::Stdin(b"word\n".to_vec()));
    second.send(&ToStep::StdinEnd);
    let (first, second) = (first.finish(), second.finish());
    assert_eq!(first.text(false), "word\n", "{first:?}");
    assert_eq!(read_all(streams.stdout), "");
    assert_eq!(second.text(false), "word\n", "{second:?}");
    for node in [&mut a, &mut b] {
        assert_eq!(node.report(run).exit, Exit::default());
    }
}

fn a_step_of_an_allocation_spans_its_nodes() {
    let ctl = Ctl::new();
    let (mut a, mut b) = (ctl.node("n1"), ctl.node("n2"));
    let job = over(&[&a, &b], JobKind::Alloc);
    let run = job.run();
    launch(&job, &mut [&mut a, &mut b]);
    let spec = StepSpec {
        ntasks: Some(2),
        nodes: Some(2),
        ..step(SAY, &job.work())
    };
    let request = Knock::Step(Box::new(StepRequest {
        job: run.job,
        spec: spec.clone(),
        immediate: false,
    }));
    let mut first = Client::knock(&a, &request, &[]);
    let FromStep::Granted { step, layout, .. } =
        first.wait_for(|m| matches!(m, FromStep::Granted { .. }))
    else {
        unreachable!()
    };
    let part = Knock::Join(Box::new(StepPart {
        run,
        step,
        spec,
        layout,
    }));
    let second = Client::knock(&b, &part, &[]).finish();
    let first = first.finish();
    assert_eq!(first.text(false), "n1 0 0\n", "{first:?}");
    assert_eq!(second.text(false), "n2 1 1\n", "{second:?}");
    for node in [&mut a, &mut b] {
        node.send(&CtlMsg::End {
            run,
            cause: EndCause::Released(Exit::default()),
        });
        assert_eq!(node.report(run).end, NodeEnd::Ended);
    }
}

fn a_node_waits_for_its_client_though_others_are_done() {
    let ctl = Ctl::new();
    let (mut a, mut b) = (ctl.node("n1"), ctl.node("n2"));
    let mut job = over(&[&a, &b], JobKind::Run);
    job.spec().argv = sh(SAY);
    let run = job.run();
    launch(&job, &mut [&mut a, &mut b]);
    let first = Client::knock(&a, &Knock::Attach(run), &[]).finish();
    assert_eq!(first.ended.unwrap().0, Exit::default(), "{first:?}");
    a.report(run);
    // The controller ends nothing when tasks succeed: the other node goes on waiting.
    assert!(b.quiet(std::time::Duration::from_millis(500)));
    let second = Client::knock(&b, &Knock::Attach(run), &[]).finish();
    assert_eq!(second.text(false), "n2 1 1\n", "{second:?}");
    b.report(run);
}
