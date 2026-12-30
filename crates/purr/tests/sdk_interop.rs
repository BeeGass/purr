//! Live interop test connecting [`purr_net::retry::sdk::ClusterClient`] to an
//! in-process `purr_ctld` controller over its Unix domain socket.

#![cfg(target_os = "linux")]

use std::io;
use std::os::unix::fs::DirBuilderExt;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use purr_core::cluster::{ClusterConfig, NodeConfig, PartitionConfig};
use purr_core::job::JobState;
use purr_core::msg::{JobSel, SignalScope};
use purr_core::spec::{JobKind, JobSpec};
use purr_core::view::JobFilter;
use purr_ctld::{Options, Settings};
use purr_net::paths;
use purr_net::poll::Waker;
use purr_net::retry::sdk::{ClientError, ClusterClient};
use purr_net::retry::{Redirect, RedirectError};

struct StopGuard {
    stop: Waker,
    handle: Option<JoinHandle<io::Result<()>>>,
}

impl Drop for StopGuard {
    fn drop(&mut self) {
        self.stop.wake();
        if let Some(handle) = self.handle.take() {
            // Best-effort join during teardown; test body checks controller health.
            drop(handle.join());
        }
    }
}

fn make_private_dir(path: &std::path::Path) -> io::Result<()> {
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
}

#[test]
fn cluster_client_round_trips_live_controller_socket() -> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let run_dir = dir.path().join("run");
    let state_dir = dir.path().join("state");
    let commands = dir.path().join("bin");
    make_private_dir(&run_dir)?;
    make_private_dir(&state_dir)?;
    make_private_dir(&commands)?;

    let cluster = ClusterConfig {
        name: "sdktest".to_owned(),
        nodes: vec![NodeConfig::simple("n0", 4, 1, 8192)],
        partitions: vec![PartitionConfig::simple("batch", vec!["n0".to_owned()])],
        ..ClusterConfig::default()
    };
    let settings = Settings {
        cluster,
        ..Settings::default()
    };
    let options = Options {
        run_dir: run_dir.clone(),
        state_dir,
        commands,
        tunnel: None,
        port: None,
        node: None,
    };
    let stop = Waker::new()?;
    let stop_for_thread = stop.clone();
    let handle = std::thread::Builder::new()
        .name("sdk-interop-ctld".to_owned())
        .spawn(move || {
            purr_ctld::run(move || Ok(settings.clone()), options, stop_for_thread, None)
        })?;
    let mut guard = StopGuard {
        stop,
        handle: Some(handle),
    };

    let ctl_sock = paths::controller(&run_dir);
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut client = loop {
        match ClusterClient::connect_with_timeout(&ctl_sock, Some(Duration::from_secs(5))) {
            Ok(c) => break c,
            Err(_) if Instant::now() < deadline => {
                if guard.handle.as_ref().is_some_and(JoinHandle::is_finished) {
                    return Err("controller exited before accepting connections".into());
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(err) => return Err(Box::new(err)),
        }
    };

    let pong = client.ping()?;
    assert_eq!(pong.cluster, "sdktest");
    assert_eq!(client.last_ack_seq(), pong.seq);

    let cluster_view = client.cluster()?;
    assert_eq!(cluster_view.name, "sdktest");
    assert_eq!(cluster_view.nodes.len(), 1);

    let spec = JobSpec {
        kind: JobKind::Batch,
        name: "sdk-job".to_owned(),
        partitions: vec!["batch".to_owned()],
        cwd: "/tmp".to_owned(),
        ..JobSpec::default()
    };
    let receipt = client.submit(
        spec,
        Some(b"#!/bin/sh\necho sdk\n".to_vec()),
        b"PATH=/usr/bin:/bin\0".to_vec(),
        false,
    )?;
    assert!(receipt.job.0 >= 1);
    assert!(!receipt.known);

    let listed = client.list_jobs(JobFilter {
        jobs: vec![JobSel::job(receipt.job)],
        ..JobFilter::default()
    })?;
    assert_eq!(listed.jobs.len(), 1);
    assert_eq!(listed.jobs[0].id, receipt.job);
    assert_eq!(listed.jobs[0].state, JobState::Pending);

    let failed = client.cancel(vec![JobSel::job(receipt.job)], None, SignalScope::default())?;
    assert_eq!(failed.len(), 0);

    let after_cancel = client.list_jobs(JobFilter {
        jobs: vec![JobSel::job(receipt.job)],
        ..JobFilter::default()
    })?;
    assert_eq!(after_cancel.jobs.len(), 1);
    assert_eq!(after_cancel.jobs[0].state, JobState::Cancelled);

    // Redirect tracker rejects empty leader address without losing the live connection.
    assert!(matches!(
        client.follow_redirect(&Redirect {
            epoch: 1,
            leader_addr: String::new(),
        }),
        Err(ClientError::Redirect(RedirectError::EmptyTarget))
    ));
    let pong_after = client.ping()?;
    assert_eq!(pong_after.cluster, "sdktest");

    guard.stop.wake();
    if let Some(h) = guard.handle.take() {
        match h.join() {
            Ok(res) => res?,
            Err(_) => return Err("controller thread panicked".into()),
        }
    }
    Ok(())
}
