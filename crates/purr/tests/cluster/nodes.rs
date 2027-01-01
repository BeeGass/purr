//! A cluster of several nodes, each with a daemon of its own.

use std::collections::BTreeSet;

use crate::harness::{Cluster, Plan, can_run};

fn three_nodes() -> Cluster {
    Cluster::new(Plan {
        nodes: vec![2, 2, 2],
        conf: "SlurmdTimeout=2\nKillWait=1\n".into(),
        ..Plan::default()
    })
}

fn lines(text: &str) -> BTreeSet<String> {
    text.lines().map(str::to_owned).collect()
}

fn set(names: &[&str]) -> BTreeSet<String> {
    names.iter().map(|n| (*n).to_owned()).collect()
}

#[test]
fn an_authorized_tree_relays_launch_data_and_recovers_a_missing_forwarder() {
    if !can_run() {
        return;
    }
    let c = Cluster::new(Plan {
        nodes: vec![2; 3],
        own: "LaunchTree=1\n".into(),
        ..Plan::default()
    });
    let execute = || {
        let names = c
            .run("srun", &["-N3", "-n3", "sh", "-c", "echo $SLURMD_NODENAME"])
            .ok();
        assert_eq!(lines(&names), set(&["n0", "n1", "n2"]));
    };
    execute();
    c.wait("second relay delivered the launch", |c| {
        c.nodes[2]
            .as_ref()
            .unwrap()
            .log()
            .contains("from a relay for rank 2")
    });
    // Break just the middle forwarder's outbound link in this private
    // cluster. Its controller connection and the other nodes stay up.
    let gate = c.path("n1/gate.sock");
    let away = c.path("n1/offline.sock");
    std::fs::rename(&gate, &away).unwrap();
    execute();
    std::fs::rename(&away, &gate).unwrap();
    c.wait("direct retry", |c| {
        c.nodes[2]
            .as_ref()
            .unwrap()
            .log()
            .contains("requesting a direct launch")
    });
    execute();
}

#[test]
fn jobs_span_nodes() {
    if !can_run() {
        return;
    }
    let mut c = three_nodes();
    let show = [
        "sh",
        "-c",
        "echo $SLURMD_NODENAME:$SLURM_NODEID:$SLURM_PROCID",
    ];
    let everywhere = |c: &Cluster| {
        let args = [&["-N3"], &show[..]].concat();
        lines(&c.run("srun", &args).ok())
    };
    assert_eq!(everywhere(&c), set(&["n0:0:0", "n1:1:1", "n2:2:2"]));
    // The same from the host of a node that is not the controller's.
    c.on_node(1);
    assert_eq!(everywhere(&c), set(&["n0:0:0", "n1:1:1", "n2:2:2"]));
    let status = c.run("srun", &["-N2", "sh", "-c", "exit $((SLURM_PROCID * 4))"]);
    assert_eq!(status.code, 4);
    let input = c.run_with(
        "srun",
        &["-N2", "-n2", "sh", "-c", "read l; echo $l"],
        "word\n",
    );
    assert_eq!(input.ok(), "word\nword\n");

    let script = "echo \"$SLURM_JOB_NODELIST\" $SLURM_NTASKS; srun sh -c 'echo $SLURMD_NODENAME'";
    let job = c.sbatch(&["-N2", "-n4", "-o", "both"], script);
    assert_eq!(c.wait_state(job, &["COMPLETED", "FAILED"]), "COMPLETED");
    let text = c.read("both");
    let mut words = text.lines();
    assert_eq!(words.next(), Some("n[0-1] 4"));
    let mut names: Vec<&str> = words.collect();
    names.sort_unstable();
    assert_eq!(names, ["n0", "n0", "n1", "n1"]);
}

#[test]
fn a_node_daemon_can_be_killed_without_harm() {
    if !can_run() {
        return;
    }
    let c = three_nodes();
    let there = ["-w", "n1", "-o", "there"];
    let job = c.sbatch(&there, "echo ready; sleep 2; echo done; exit 4");
    let args = ["-w", "n1", "sh", "-c", "sleep 2; echo alive"];
    let client = c.command("srun", &args).spawn().unwrap();
    c.wait_file("there", "ready");
    c.nodes[1].as_ref().unwrap().crash();
    let said = client.wait_with_output().unwrap();
    assert_eq!(String::from_utf8_lossy(&said.stdout), "alive\n", "{said:?}");
    c.wait_state(job, &["FAILED"]);
    assert_eq!(c.sacct(job, "ExitCode"), "4:0");
    assert_eq!(c.read("there"), "ready\ndone\n");
}

#[test]
fn a_controller_can_be_killed_without_harm() {
    if !can_run() {
        return;
    }
    let c = three_nodes();
    let job = c.sbatch(&["-N3", "-o", "wide"], "sleep 2; srun -l hostname | wc -l");
    let client = c.command("srun", &["-N2", "sleep", "2"]).spawn().unwrap();
    c.wait("both run", |c| {
        c.run("squeue", &["-h", "-t", "R"]).ok().lines().count() == 2
    });
    c.controller.as_ref().unwrap().crash();
    assert!(client.wait_with_output().unwrap().status.success());
    c.wait("the controller is back", |c| {
        c.run("sinfo", &["-h"]).code == 0
    });
    c.wait_state(job, &["COMPLETED"]);
    assert_eq!(c.read("wide"), "3\n");
}

const SHOW_ATTEMPT: &str = r"
echo $$ > sleeper-${SLURM_RESTART_COUNT:-0}
echo $SLURMD_NODENAME $SLURM_RESTART_COUNT
exec sleep 300";

#[test]
fn jobs_of_a_lost_node_run_elsewhere() {
    if !can_run() {
        return;
    }
    let mut c = three_nodes();
    let job = c.sbatch(
        &["-o", "moved", "--open-mode=append", "--requeue"],
        SHOW_ATTEMPT,
    );
    c.wait_file("moved", "n0");
    let first = c.process("sleeper-0");
    // The machine is gone: the daemon and everything it ran.
    c.nodes[0] = None;
    c.wait_file("moved", "n1 1");
    let second = c.process("sleeper-1");
    let state = |c: &Cluster| c.run("sinfo", &["-h", "-n", "n0", "-o", "%T"]).line();
    c.wait("n0 is down", |c| state(c).starts_with("down"));
    c.start_node(0);
    c.wait("n0 is back", |c| state(c) == "idle");
    c.run("scancel", &[&job.to_string()]).ok();
    c.wait("nothing is left", |_| !first.running() && !second.running());
}

#[test]
fn a_node_whose_records_are_gone_ends_what_it_still_runs() {
    if !can_run() {
        return;
    }
    let mut c = three_nodes();
    let options = ["-w", "n0", "-o", "again", "--open-mode=append", "--requeue"];
    let job = c.sbatch(&options, SHOW_ATTEMPT);
    c.wait_file("again", "n0");
    let first = c.process("sleeper-0");
    let note = c.read("spool-n0/purr/scope");
    let scope = c.path(note.lines().next().unwrap());
    assert!(scope.exists());
    // The daemon stops, which leaves its jobs alone, and somebody clears its directory.
    c.nodes[0] = None;
    std::fs::remove_dir_all(c.path("spool-n0")).unwrap();
    assert!(first.running());
    c.start_node(0);
    c.wait_file("again", "n0 1");
    let second = c.process("sleeper-1");
    // The job runs again, and only once.
    let left = std::fs::read_to_string(scope.join("cgroup.events")).unwrap_or_default();
    let _ = std::fs::write(scope.join("cgroup.kill"), "1");
    assert!(!left.contains("populated 1"), "the first run goes on");
    c.run("scancel", &[&job.to_string()]).ok();
    c.wait("nothing is left", |_| !first.running() && !second.running());
}

#[test]
fn a_drained_node_gets_nothing_new() {
    if !can_run() {
        return;
    }
    let c = three_nodes();
    let drain = ["update", "NodeName=n0", "State=DRAIN", "Reason=new disk"];
    c.run("scontrol", &drain).ok();
    let where_to = c.run("srun", &["sh", "-c", "echo $SLURMD_NODENAME"]);
    assert_eq!(where_to.ok(), "n1\n");
    assert_eq!(
        c.run("sinfo", &["-h", "-n", "n0", "-o", "%T %E"]).line(),
        "drained new disk"
    );
    c.run("scontrol", &["update", "NodeName=n0", "State=RESUME"])
        .ok();
    let where_to = c.run("srun", &["sh", "-c", "echo $SLURMD_NODENAME"]);
    assert_eq!(where_to.ok(), "n0\n");
}

#[test]
fn a_file_that_nodes_share_keeps_what_each_wrote() {
    if !can_run() {
        return;
    }
    let c = three_nodes();
    let all = set(&["n0", "n1", "n2"]);
    let tell = "echo $SLURMD_NODENAME";
    // The first node empties the file, which must not happen after another has written.
    for i in 0..30 {
        let name = format!("all{i}");
        c.run("srun", &["-N3", "-o", &name, "sh", "-c", tell]).ok();
        assert_eq!(lines(&c.read(&name)), all, "{name}");
    }
    let script = format!("srun -N3 -o step sh -c '{tell}'");
    let job = c.sbatch(&["-N3", "-o", "log"], &script);
    assert_eq!(c.wait_state(job, &["COMPLETED", "FAILED"]), "COMPLETED");
    assert_eq!(lines(&c.read("step")), all);
}
