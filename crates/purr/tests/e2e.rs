//! What the controller and the binary promise, seen from outside: the daemon as an ordinary
//! user would start it, and the real commands. Whole clusters are tested in `cluster/`.

// Helpers of tests fail their test by panicking, as the tests themselves may.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
// These start the daemons of a cluster, which run Linux.
#![cfg(target_os = "linux")]

mod common;

use common::{Site, free_port, hostname, until};
use rustix::process::Signal;

/// The id that `sbatch --parsable` prints.
fn submit(site: &Site, args: &[&str]) -> String {
    let mut all = vec!["--parsable"];
    all.extend_from_slice(args);
    site.text("sbatch", &all).trim().to_owned()
}

#[test]
fn what_a_user_has_seen_survives_kill_9() {
    let mut site = Site::one_node("");
    let mut ids = Vec::new();
    for round in 0..8 {
        let daemon = site.start("ctld", "a", &[]);
        let name = format!("r{round}");
        let id = submit(&site, &["--hold", "--wrap", "true", "-J", &name]);
        // Nothing may have been acknowledged that is not on disk.
        site.signal(daemon, Signal::KILL);
        site.reap(daemon);
        ids.push(id);
    }
    site.start("ctld", "a", &[]);
    for (round, id) in ids.iter().enumerate() {
        let name = site.text("squeue", &["-h", "-j", id, "-o", "%j"]);
        assert_eq!(name, format!("r{round}\n"));
    }
}

#[test]
fn array_dependency_ranges_survive_restart_and_wait_only_for_selected_tasks() {
    let mut site = Site::one_node("");
    let controller = site.start("ctld", "a", &[]);
    let array = submit(
        &site,
        &[
            "-a",
            "1-4",
            "--hold",
            "--wrap",
            "test $SLURM_ARRAY_TASK_ID != 2",
        ],
    );
    let wait = |selection: &str| {
        let after = format!("--dependency=afterok:{array}_[{selection}]");
        submit(&site, &[&after, "--wrap", "true"])
    };
    let odd = wait("1-3:2");
    let all = wait("1-3");
    let change = wait("1,4");
    let reason = |site: &Site, id: &str| site.text("squeue", &["-h", "-j", id, "-o", "%r"]);
    assert_eq!(reason(&site, &odd), "Dependency\n");
    let update = |selection: &str| {
        let job = format!("JobId={change}");
        let after = format!("Dependency=afterok:{array}_[{selection}]");
        site.run("scontrol", &["update", &job, &after])
    };
    assert!(update("1,3").status.success());
    let missing = update("1-5");
    assert!(!missing.status.success());
    let why = String::from_utf8_lossy(&missing.stderr);
    assert!(why.contains(&format!("{array}_5")), "{why}");

    // The valid update and the two original selections must all survive a crash.
    site.signal(controller, Signal::KILL);
    site.reap(controller);
    site.start("daemon", "a", &[]);
    let release = |task| {
        site.text("scontrol", &["release", &format!("{array}_{task}")]);
    };
    let finished = |id: &str| {
        site.finish(id);
        site.text("sacct", &["-XnP", "-j", id, "-o", "State"])
    };
    release(1);
    assert_eq!(finished(&format!("{array}_1")), "COMPLETED\n");
    assert_eq!(reason(&site, &odd), "Dependency\n");
    release(3);
    assert_eq!(finished(&odd), "COMPLETED\n");
    assert_eq!(finished(&change), "COMPLETED\n");
    assert_eq!(reason(&site, &all), "Dependency\n");
    release(2);
    assert_eq!(finished(&format!("{array}_2")), "FAILED\n");
    assert_eq!(reason(&site, &all), "DependencyNeverSatisfied\n");
    assert_eq!(reason(&site, &format!("{array}_4")), "JobHeldUser\n");
}

#[test]
fn a_directory_whose_sockets_could_not_be_reached_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let long = dir.path().join("x".repeat(100));
    for role in ["daemon", "noded", "ctld"] {
        let mut daemon = std::process::Command::new(env!("CARGO_BIN_EXE_purr"));
        let state = dir.path().join("state");
        let daemon = daemon.arg(role).arg("--run-dir").arg(&long);
        let daemon = daemon.arg("--state-dir").arg(&state);
        let ended = daemon.arg("--spool-dir").arg(&state).output().unwrap();
        let why = String::from_utf8_lossy(&ended.stderr).into_owned();
        assert_eq!(ended.status.code(), Some(1), "{role}: {why}");
        assert!(
            why.contains("choose another with --run-dir"),
            "{role}: {why}"
        );
    }
}

#[test]
fn a_hook_can_ask_the_controller_that_runs_it() {
    let mut site = Site::one_node("");
    let dir = site.dir.path().display().to_string();
    // What a notification hook does: look the job up, and see what else is queued.
    let body = format!(
        "sacct -X -j $SLURM_JOB_ID -n -P -o State > {dir}/seen.tmp\n\
         squeue -h -u $SLURM_JOB_USER -t PENDING,RUNNING -o %i >> {dir}/seen.tmp\n\
         mv {dir}/seen.tmp {dir}/seen"
    );
    let hook = site.script("epilog.sh", &body);
    let conf = std::fs::read_to_string(site.conf()).unwrap();
    std::fs::write(site.conf(), format!("EpilogSlurmctld={hook}\n{conf}")).unwrap();
    site.start("daemon", "a", &[]);
    let id = submit(&site, &["--wrap", "true"]);
    let seen = until("the hook has run", || {
        std::fs::read_to_string(site.path("seen")).ok()
    });
    assert_eq!(seen, "COMPLETED\n", "job {id}");
}

/// A host that is not a node, such as a login node, reaches the controller and through it
/// the nodes. It has another run directory and talks TCP over loopback.
#[test]
fn a_login_host_runs_jobs_it_has_no_node_for() {
    let (ctl, node) = (free_port(), free_port());
    let nodes = format!("NodeName=alpha NodeAddr=127.0.0.1 Port={node} CPUs=2 RealMemory=1000");
    let extra = format!("SlurmctldHost=alpha(127.0.0.1)\nSlurmctldPort={ctl}");
    let mut site = Site::new(&nodes, &extra);
    let key = site.path("key").display().to_string();
    Site::binary(&["keygen", &key]);
    std::fs::write(site.path("purr.conf"), format!("KeyFile={key}\n")).unwrap();
    assert_ne!(hostname(), "alpha", "the test needs a host of another name");
    let controller = site.start("ctld", "a", &[]);
    site.start("noded", "a", &["--name", "alpha"]);
    let login = site.start("login", "b", &[]);
    assert!(
        !site.path("b/run/node.sock").exists(),
        "a login host is no node"
    );
    until("the node is seen from the login host", || {
        let idle = site.run_on("b", "sinfo", &["-h", "-N", "-o", "%N %T"]);
        (idle.stdout == b"alpha idle\n").then_some(())
    });
    let output = site.run_on(
        "b",
        "srun",
        &["-n1", "sh", "-c", "echo $SLURMD_NODENAME; exit 7"],
    );
    assert_eq!(output.stdout, b"alpha\n", "{output:?}");
    assert_eq!(output.status.code(), Some(7), "{output:?}");

    // A running session is carried by processes of its own: killing the daemons that started
    // them, and starting others, leaves it alone.
    let up = site.path("up");
    let script = format!("touch {}; sleep 2; echo done", up.display());
    let session = site.spawn_on("b", "srun", &["-n1", "sh", "-c", &script]);
    until("the session runs", || up.exists().then_some(()));
    for (daemon, role, host) in [(login, "login", "b"), (controller, "ctld", "a")] {
        site.signal(daemon, Signal::KILL);
        site.reap(daemon);
        site.start(role, host, &[]);
    }
    let output = Site::finished(session, "srun");
    assert_eq!(output.stdout, b"done\n", "{output:?}");
    assert_eq!(output.status.code(), Some(0), "{output:?}");
}

/// A file that only names other clusters is for `purr login`. The daemons of a cluster say so,
/// and it can be checked like any other.
#[test]
fn a_file_that_names_only_other_clusters_is_for_login() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("purr.conf");
    let line = "PeerCluster=lab Controller=lab.example.org KeyFile=lab.key\n";
    std::fs::write(&path, line).unwrap();
    let run_dir = dir.path().join("run");
    let refused = |role: &str| {
        let mut daemon = std::process::Command::new(env!("CARGO_BIN_EXE_purr"));
        daemon.arg(role).arg("--config").arg(&path);
        let ended = daemon.arg("--run-dir").arg(&run_dir).output().unwrap();
        let why = String::from_utf8_lossy(&ended.stderr).into_owned();
        assert_eq!(ended.status.code(), Some(1), "{role}: {why}");
        why
    };
    for role in ["daemon", "ctld", "noded"] {
        let why = refused(role);
        assert!(why.contains("runs `purr login`"), "{role}: {why}");
    }
    let said = Site::binary(&["check", "--config", &path.display().to_string()]);
    let usable = "no cluster of its own, others to use: lab (lab.example.org:6817); ";
    assert_eq!(said, format!("{usable}0 notice(s), 0 severe\n"));
    // Without a way to any there is nothing to log in to.
    std::fs::write(&path, "PeerCluster=lab KeyFile=lab.key\n").unwrap();
    let why = refused("login");
    assert!(why.contains("there is no cluster to use"), "{why}");
    assert!(!run_dir.exists(), "nothing was started");
}
