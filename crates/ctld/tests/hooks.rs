//! `PrologSlurmctld` and `EpilogSlurmctld`: what waits for them, and what becomes of a job
//! whose prolog fails or whose run is lost meanwhile.

// Helpers of tests fail their test by panicking, as the tests themselves may.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use std::time::Duration;

use common::{Cluster, Node, all_history, batch, until};
use purr_core::job::{Hold, JobState};
use purr_core::msg::{CtlMsg, Hardware, JobSel, Reply, Request, SignalScope};
use purr_core::spec::{JobKind, JobSpec};
use purr_core::time::Time;
use purr_net::{ClientMsg, ServerMsg};

/// Writes a hook that leaves its environment in the directory and waits until it is let go.
fn waiting_hook(cluster: &Cluster, name: &str, then: &str) -> String {
    use std::os::unix::fs::PermissionsExt;
    let dir = cluster.dir.path().display();
    let path = cluster.path(&format!("{name}.sh"));
    let text = format!(
        "#!/bin/sh\nenv > {dir}/{name}.env\ntouch {dir}/{name}.started\n\
         while [ ! -e {dir}/{name}.release ]; do sleep 0.01; done\n{then}\n"
    );
    std::fs::write(&path, text).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path.display().to_string()
}

fn wait_for(cluster: &Cluster, file: &str) {
    until(file, || cluster.path(file).exists().then_some(()));
}

fn environment(cluster: &Cluster, file: &str) -> Vec<String> {
    let text = std::fs::read_to_string(cluster.path(file)).unwrap();
    text.lines().map(str::to_owned).collect()
}

#[test]
fn a_stopping_controller_still_answers_its_hooks() {
    let mut cluster = hooked(None, Some("exit 0"));
    let mut node = cluster.node();
    let mut client = cluster.client();
    client.queue_job(batch("last"));
    let run = node.launch().info.run;
    node.report(run, 0);
    wait_for(&cluster, "epilog.started");
    client.send(&ClientMsg::Shutdown);
    assert!(matches!(client.recv(), ServerMsg::Done(Ok(()))));
    // What a hook would do: connect anew and ask.
    cluster.client().ping();
    assert!(!cluster.stopped());
    std::fs::write(cluster.path("epilog.release"), "").unwrap();
    until("it has stopped", || cluster.stopped().then_some(()));
    cluster.stop();
}

/// A cluster whose configuration gains hooks once the directory for them exists.
fn hooked(prolog: Option<&str>, epilog: Option<&str>) -> Cluster {
    let mut cluster = Cluster::start();
    let prolog = prolog.map(|then| waiting_hook(&cluster, "prolog", then));
    let epilog = epilog.map(|then| waiting_hook(&cluster, "epilog", then));
    {
        let mut settings = cluster.settings.lock().unwrap();
        settings.cluster.params.ctld_prolog = prolog.into_iter().collect();
        settings.cluster.params.ctld_epilog = epilog.into_iter().collect();
    }
    cluster.restart();
    cluster
}

#[test]
fn the_epilog_runs_aside_and_after_the_record_is_stored() {
    let cluster = hooked(None, Some("exit 0"));
    let mut node = cluster.node();
    let mut client = cluster.client();
    let id = client.queue_job(batch("hooked"));
    let launch = node.launch();
    node.report(launch.info.run, 0);
    wait_for(&cluster, "epilog.started");

    // The hook is still running: the controller serves, and already knows the outcome.
    assert_eq!(client.job(id).state, JobState::Completed);
    assert_eq!(client.history(all_history())[0].state, JobState::Completed);
    std::fs::write(cluster.path("epilog.release"), "").unwrap();

    let env = environment(&cluster, "epilog.env");
    for expected in [
        format!("SLURM_JOB_ID={id}"),
        "SLURM_JOB_NAME=hooked".into(),
        "SLURM_SCRIPT_CONTEXT=epilog_slurmctld".into(),
        "SLURM_JOB_EXIT_CODE=0".into(),
        "SLURM_JOB_NODELIST=n1".into(),
        "SLURM_JOB_STDOUT=slurm-%j.out".into(),
        format!("PURR_RUN_DIR={}", cluster.run_dir().display()),
    ] {
        assert!(env.contains(&expected), "{expected} in {env:?}");
    }
    let path = format!("PATH={}:", cluster.path("commands").display());
    assert!(env.iter().any(|l| l.starts_with(&path)), "{env:?}");
    assert!(!env.iter().any(|l| l.starts_with("HOME=")), "{env:?}");
}

#[test]
fn phase_times_cross_the_prolog_and_survive_history_recovery() {
    use purr_core::trace::Kind;
    let mut cluster = hooked(Some("exit 0"), None);
    cluster
        .settings
        .lock()
        .unwrap()
        .cluster
        .params
        .node
        .trace_phases = true;
    cluster.restart();
    let mut node = cluster.node();
    let mut client = cluster.client();
    let id = client.queue_job(batch("phased"));
    wait_for(&cluster, "prolog.started");
    assert!(node.quiet(Duration::from_millis(50)));
    std::fs::write(cluster.path("prolog.release"), "").unwrap();
    let launch = node.launch();
    assert_eq!(launch.info.run.job, id);
    node.report(launch.info.run, 0);
    until("archived measured attempt", || {
        client.history(all_history()).first().cloned()
    });
    let history = client.history(all_history());
    let trace = history[0].trace.as_ref().unwrap();
    let kinds: Vec<_> = trace.intervals.iter().map(|i| i.kind).collect();
    assert_eq!(
        kinds,
        [Kind::Submit, Kind::Schedule, Kind::ControllerProlog]
    );
    assert!(trace.intervals[2].ok && trace.intervals[2].us >= 40_000);
    drop(client);
    drop(node);
    cluster.restart();
    let archived = cluster.client().history(all_history());
    assert_eq!(archived[0].trace, history[0].trace);
}

#[test]
fn a_launch_waits_for_the_prolog() {
    let cluster = hooked(Some("exit 0"), None);
    let mut node = cluster.node();
    let mut client = cluster.client();
    let id = client.queue_job(batch("prologue"));
    wait_for(&cluster, "prolog.started");
    assert_eq!(client.job(id).state, JobState::Running);
    assert!(node.quiet(Duration::from_millis(200)), "launched too early");
    std::fs::write(cluster.path("prolog.release"), "").unwrap();
    assert_eq!(node.launch().info.run.job, id);
}

#[test]
fn a_cancelled_job_is_never_launched_after_its_prolog() {
    let cluster = hooked(Some("exit 0"), None);
    let mut node = cluster.node();
    let mut client = cluster.client();
    let id = client.queue_job(batch("cancelled"));
    wait_for(&cluster, "prolog.started");
    let cancel = Request::Cancel {
        jobs: vec![purr_core::msg::JobSel::job(id)],
        signal: None,
        scope: SignalScope::default(),
    };
    assert_eq!(client.request(cancel), Reply::Failed(Vec::new()));
    // The node never had it, so the controller concludes that it is over there.
    until("the job is over", || {
        (!client.job(id).holds_resources()).then_some(())
    });
    assert_eq!(client.job(id).state, JobState::Cancelled);
    std::fs::write(cluster.path("prolog.release"), "").unwrap();
    assert!(node.quiet(Duration::from_millis(300)), "launched after all");
}

#[test]
fn what_a_job_is_told_during_its_prolog_reaches_it_when_it_starts() {
    let cluster = hooked(Some("exit 0"), None);
    let mut node = cluster.node();
    let mut client = cluster.client();
    let id = client.queue_job(batch("suspended"));
    wait_for(&cluster, "prolog.started");
    let suspend = Request::Suspend {
        jobs: vec![JobSel::job(id)],
        on: true,
    };
    assert_eq!(client.request(suspend), Reply::Failed(Vec::new()));
    let (signal, scope) = (10, SignalScope::Batch);
    for _ in 0..2 {
        let send = Request::Cancel {
            jobs: vec![JobSel::job(id)],
            signal: Some(signal),
            scope,
        };
        assert_eq!(client.request(send), Reply::Failed(Vec::new()));
    }
    std::fs::write(cluster.path("prolog.release"), "").unwrap();
    let run = node.launch().info.run;
    assert_eq!(node.recv(), CtlMsg::Freeze { run, on: true });
    assert_eq!(node.recv(), CtlMsg::Signal { run, signal, scope });
    assert!(node.quiet(Duration::from_millis(100)), "once is enough");
}

#[test]
fn an_interactive_job_whose_client_left_during_the_prolog_has_no_result() {
    let cluster = hooked(Some("exit 0"), None);
    let _node = cluster.node();
    let mut client = cluster.client();
    let spec = JobSpec {
        kind: JobKind::Run,
        argv: vec!["true".into()],
        ..batch("impatient")
    };
    let id = client.queue_job(spec);
    wait_for(&cluster, "prolog.started");
    drop(client);
    let mut client = cluster.client();
    until("the job is over", || {
        (!client.job(id).holds_resources()).then_some(())
    });
    assert_eq!(client.job(id).state, JobState::Cancelled);
    std::fs::write(cluster.path("prolog.release"), "").unwrap();
}

#[test]
fn a_failed_prolog_with_only_one_attempt_in_the_budget_releases_the_node() {
    use purr_core::scope::Limits;
    use purr_core::time::Span;

    let cluster = hooked(Some("exit 1"), None);
    let mut node = cluster.node();
    let mut client = cluster.client();
    let limits = Limits {
        cpu: Some(Span::from_secs(300)),
        ..Limits::default()
    };
    let opened = client.request(Request::OpenScope {
        path: "tight".into(),
        limits: Box::new(limits),
    });
    assert_eq!(opened, Reply::Failed(Vec::new()));
    let mut spec = batch("failed");
    spec.scope = Some("tight".into());
    spec.limit = Some(Span::from_secs(100));
    spec.res.cpus_per_task = Some(2);
    let id = client.queue_job(spec);
    wait_for(&cluster, "prolog.started");
    std::fs::write(cluster.path("prolog.release"), "").unwrap();
    let job = until("the failed launch is withdrawn", || {
        Some(client.job(id)).filter(|j| !j.holds_resources())
    });
    assert_eq!((job.state, job.hold), (JobState::Pending, Some(Hold::User)));
    assert!(node.quiet(Duration::from_millis(100)));
}

#[test]
fn a_failed_prolog_puts_the_job_on_hold() {
    let cluster = hooked(Some("exit 1"), None);
    let mut node = cluster.node();
    let mut client = cluster.client();
    let id = client.queue_job(batch("broken"));
    std::fs::write(cluster.path("prolog.release"), "").unwrap();
    let job = until("the job is held", || {
        Some(client.job(id)).filter(|j| j.hold.is_some() && !j.holds_resources())
    });
    assert_eq!((job.state, job.attempt), (JobState::Pending, 1));
    assert_eq!(job.hold, Some(Hold::User));
    assert!(node.quiet(Duration::from_millis(300)), "launched after all");
}

/// A run that is given up as lost gets no order to end, so what its prolog kept back must
/// not go out when it is done: the job is already running again.
#[test]
fn a_launch_kept_back_is_dropped_once_its_run_is_lost() {
    let cluster = hooked(Some("exit 0"), None);
    // The node may come back from a reboot without being asked for.
    cluster
        .settings
        .lock()
        .unwrap()
        .cluster
        .params
        .return_to_service = 2;
    let mut client = cluster.client();
    client.send(&ClientMsg::Reconfigure);
    assert!(matches!(client.recv(), ServerMsg::Done(Ok(()))));
    let node = cluster.node();
    let id = client.queue_job(batch("lost"));
    wait_for(&cluster, "prolog.started");

    let rebooted = Hardware {
        booted: Time::from_secs(2),
        ..common::hardware()
    };
    let mut node = {
        drop(node);
        Node::register_as(&cluster.run_dir(), rebooted, Vec::new(), Vec::new())
    };
    let job = client.job(id);
    assert_eq!(job.attempt, 1, "requeued");
    std::fs::write(cluster.path("prolog.release"), "").unwrap();
    assert_eq!(node.launch().info.run.attempt, 1);
    assert!(node.quiet(Duration::from_millis(500)), "the old one too");
}

/// A node that comes back before the prolog is done is still told only once.
#[test]
fn a_launch_kept_back_goes_out_once() {
    let cluster = hooked(Some("exit 0"), None);
    let mut client = cluster.client();
    let node = cluster.node();
    let id = client.queue_job(batch("once"));
    wait_for(&cluster, "prolog.started");
    drop(node);
    // It has not heard of the job, so it is told again, which waits for the prolog too.
    let mut node = cluster.node();
    std::fs::write(cluster.path("prolog.release"), "").unwrap();
    assert_eq!(node.launch().info.run.job, id);
    assert!(node.quiet(Duration::from_millis(500)), "told twice");
}
