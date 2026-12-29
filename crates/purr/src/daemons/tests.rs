//! Tests of what a daemon takes from its configuration, and of its keys.

// Tests fail by panicking.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::os::unix::fs::PermissionsExt;

use purr_conf::{DaemonConfig, PeerCluster};

use super::*;

/// A key file in `dir` that only its owner may read.
fn key_file(dir: &Path, name: &str, byte: u8) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, format!("{byte:02x}").repeat(32)).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    path
}

fn peer(name: &str, key_file: PathBuf) -> PeerCluster {
    PeerCluster {
        name: name.into(),
        controller: None,
        key_file,
    }
}

// Only daemons that run jobs read a site's file for themselves.
#[cfg(target_os = "linux")]
#[test]
fn a_trial_leaves_the_site_alone() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("slurm.conf");
    let conf = "ClusterName=site\nProlog=/p\nEpilog=/e\nPrologSlurmctld=/cp\n\
                EpilogSlurmctld=/ce\nHealthCheckProgram=/h\nHealthCheckInterval=60\n\
                TaskProlog=/tp\nSlurmctldLogFile=/log\nStateSaveLocation=/state\n\
                SlurmdSpoolDir=/spool\nNodeName=n1 CPUs=4\nPartitionName=main Nodes=ALL\n\
                SlurmUser=daemon\n";
    std::fs::write(&path, conf).unwrap();
    let me = rustix::process::geteuid().as_raw();
    // Every system has this one.
    let of_site = purr_sys::user::by_name("daemon").unwrap().uid;
    let programs = |who| {
        let loaded = load_for(who, Some(&path)).unwrap();
        let usual = DaemonConfig::default();
        let places = if [me, 0, of_site].contains(&who) {
            (Some("/log".into()), "/state".into(), "/spool".into())
        } else {
            (None, usual.state_dir, usual.spool_dir)
        };
        let daemon = loaded.daemon;
        assert_eq!(
            (daemon.ctld_log, daemon.state_dir, daemon.spool_dir),
            places
        );
        let p = loaded.cluster.params;
        let all = [
            &p.ctld_prolog,
            &p.ctld_epilog,
            &p.node.prolog,
            &p.node.epilog,
        ];
        let all = all.into_iter().flatten().chain(&p.node.health_check);
        let all: Vec<String> = all.cloned().collect();
        let left_out = loaded
            .notices
            .iter()
            .filter(|n| n.text.starts_with("not run"));
        let left_out: Vec<String> = left_out.map(|n| n.key.clone()).collect();
        // What prepares the environment of a task runs as its user anyway.
        assert_eq!(p.node.task_prolog.as_deref(), Some("/tp"));
        (all.join(" "), left_out.join(" "))
    };
    let all = ("/cp /ce /p /e /h".to_owned(), String::new());
    assert_eq!(programs(me), all, "the file is mine");
    assert_eq!(programs(0), all, "root's daemon is the real one");
    assert_eq!(programs(of_site), all, "and so is that of SlurmUser");
    let keys = "PrologSlurmctld, EpilogSlurmctld, Prolog, Epilog, HealthCheckProgram";
    assert_eq!(programs(me + 1), (String::new(), keys.to_owned()));
}

#[test]
fn a_peer_with_this_clusters_key_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let mut daemon = DaemonConfig {
        key_file: Some(key_file(dir.path(), "own", 1)),
        peers: vec![peer("other", key_file(dir.path(), "other", 2))],
        ..DaemonConfig::default()
    };
    let load = |daemon: &DaemonConfig| Keys::load(daemon).map(|k| k.map(|k| k.peers.len()));
    assert_eq!(load(&daemon), Ok(Some(1)));
    // Under another name, the same content.
    let copy = peer("copy", key_file(dir.path(), "copy", 1));
    daemon.peers.push(copy);
    let why = load(&daemon).unwrap_err();
    assert!(why.starts_with("cluster copy: "), "{why}");
    // One that is not there is named.
    daemon.key_file = Some("/none/cluster.key".into());
    let why = load(&daemon).unwrap_err();
    let expected = "cluster key: /none/cluster.key: No such file or directory (os error 2)";
    assert_eq!(why, expected);
    assert_eq!(load(&DaemonConfig::default()), Ok(None));
}

#[test]
fn changed_keys_and_peers_are_told() {
    let dir = tempfile::tempdir().unwrap();
    let own = key_file(dir.path(), "own", 1);
    let other = key_file(dir.path(), "other", 2);
    let daemon = DaemonConfig {
        key_file: Some(own.clone()),
        peers: vec![peer("other", other.clone())],
        ..DaemonConfig::default()
    };
    let trust = Trust::of(&daemon);
    assert_eq!(trust.changed(&daemon), None);
    let mut fewer = daemon.clone();
    fewer.peers.clear();
    assert!(trust.changed(&fewer).is_some(), "a peer less");
    let moved = DaemonConfig {
        key_file: Some(key_file(dir.path(), "moved", 1)),
        ..daemon.clone()
    };
    assert!(trust.changed(&moved).is_some(), "the key is elsewhere");
    key_file(dir.path(), "other", 3);
    assert!(trust.changed(&daemon).is_some(), "a peer's key is new");
    key_file(dir.path(), "other", 2);
    assert_eq!(trust.changed(&daemon), None);
    key_file(dir.path(), "own", 4);
    assert!(trust.changed(&daemon).is_some(), "the cluster's key is new");
}

#[test]
fn what_the_commands_have_to_do_with_is_left_for_them() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("slurm.conf");
    let conf = "ClusterName=site\nNodeName=n1 CPUs=4\nPartitionName=main Nodes=ALL\n";
    std::fs::write(&path, conf).unwrap();
    let own = "Plugin=rules Program=/bin/sh Hooks=submit,cli_submit Option=fast\n\
               Plugin=nodes Program=/bin/sh Hooks=job_start\n";
    std::fs::write(dir.path().join("purr.conf"), own).unwrap();
    let me = rustix::process::geteuid().as_raw();
    let loaded = load_for(me, Some(&path)).unwrap();
    assert_eq!(loaded.cluster.params.plugins.len(), 2);
    let run_dir = tempfile::tempdir().unwrap();
    let file = run_dir.path().join(listing::FILE);
    list_plugins(run_dir.path(), &loaded).unwrap();
    let listed = listing::read(&std::fs::read_to_string(&file).unwrap()).unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].name, "rules");
    let mode = std::fs::metadata(&file).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o644);
    // Somebody else's daemon runs none of them, and takes back what was left.
    let loaded = load_for(me + 1, Some(&path)).unwrap();
    assert_eq!(loaded.cluster.params.plugins, []);
    assert_eq!(loaded.cluster.params.node.plugins, []);
    assert!(
        loaded.notices.iter().any(|n| n.key == "Plugin"),
        "{:?}",
        loaded.notices
    );
    list_plugins(run_dir.path(), &loaded).unwrap();
    assert!(!file.exists());
    list_plugins(run_dir.path(), &loaded).unwrap();
}
