//! Actual node, shepherd, child and durable report. No host cgroups needed.

use std::os::unix::fs::PermissionsExt;

use purr_core::job::NodeEnd;
use purr_core::trace::{Kind, traceparent};
use sha2::{Digest as _, Sha256};

use crate::fixture::{Ctl, Job, Setup, read};

tests!(
    a_script_inherits_its_parent_and_the_report_survives_a_daemon_restart,
    disabled_preserves_the_environment_and_a_failed_prolog_is_visible
);

fn a_script_inherits_its_parent_and_the_report_survives_a_daemon_restart() {
    let ctl = Ctl::new();
    let hook = ctl.path("wait");
    std::fs::write(&hook, "#!/bin/sh\nsleep 0.03\n").unwrap();
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut setup = Setup::default();
    setup.params.trace_phases = true;
    setup.params.prolog = vec![hook.display().to_string()];
    setup.params.epilog.clone_from(&setup.params.prolog);
    let mut node = ctl.start("n1", setup);
    let script = "#!/bin/sh\necho \"$TRACEPARENT\"\nsleep 0.04\n";
    let mut job = Job::batch(&node, script);
    job.env.extend_from_slice(b"TRACEPARENT=untrusted\0");
    let run = job.launch(&mut node);
    let report = node.report_unconfirmed(run);
    assert_eq!(report.end, NodeEnd::Ended);
    assert_eq!(
        read(&job.out()).trim(),
        traceparent("test", run, job.info.started)
    );
    let trace = report.trace.as_deref().unwrap();
    assert_eq!(
        trace.script_sha256,
        Some(Sha256::digest(script.as_bytes()).into())
    );
    let samples = &trace.intervals;
    assert!(samples.iter().all(|i| i.ok && i.at.0 > 0));
    for kind in [
        Kind::Setup,
        Kind::Prolog,
        Kind::Launch,
        Kind::Step,
        Kind::Epilog,
    ] {
        let item = samples.iter().find(|i| i.kind == kind).unwrap();
        if matches!(kind, Kind::Prolog | Kind::Step | Kind::Epilog) {
            assert!(item.us >= 20_000, "{item:?}");
        }
    }
    node.stop_daemon(true);
    let hello = node.start_daemon();
    assert_eq!(hello.finished, vec![report]);
}

fn disabled_preserves_the_environment_and_a_failed_prolog_is_visible() {
    let ctl = Ctl::new();
    let mut node = ctl.node("n1");
    let mut job = Job::batch(&node, "#!/bin/sh\necho \"$TRACEPARENT\"\n");
    job.env.extend_from_slice(b"TRACEPARENT=existing\0");
    let run = job.launch(&mut node);
    let report = node.report(run);
    assert!(report.trace.is_none());
    assert_eq!(read(&job.out()).trim(), "existing");
    let mut setup = Setup::default();
    setup.params.trace_phases = true;
    setup.params.prolog = vec!["/bin/false".into()];
    let mut node = ctl.start("n2", setup);
    let run = Job::batch(&node, "#!/bin/sh\nexit 0\n").launch(&mut node);
    let report = node.report(run);
    assert_eq!(report.end, NodeEnd::BadNode);
    let samples = report.trace.unwrap().intervals;
    assert!(samples.iter().any(|i| i.kind == Kind::Prolog && !i.ok));
    assert!(!samples.iter().any(|i| i.kind == Kind::Step));
}
