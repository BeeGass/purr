//! `purr stacks` on jobs that hang.

use std::os::unix::fs::PermissionsExt as _;
use std::process::Command;

use crate::harness::{Cluster, Plan, can_run};

/// What a py-spy would say, of any process.
const PY_SPY: &str = "#!/bin/sh
echo \"Process $4: python3\"
echo 'Thread 0x7F12 (idle): \"MainThread\"'
echo '    exchange (train.py:41)'
";

#[test]
fn stacks_say_where_each_process_of_a_job_stands() {
    if !can_run() {
        return;
    }
    let c = Cluster::single();
    // A Python that is a shell under its name, and a py-spy that knows one answer.
    let tools = c.path("tools");
    std::fs::create_dir(&tools).unwrap();
    std::os::unix::fs::symlink("/bin/sh", tools.join("python3")).unwrap();
    let py_spy = tools.join("py-spy");
    std::fs::write(&py_spy, PY_SPY).unwrap();
    std::fs::set_permissions(&py_spy, std::fs::Permissions::from_mode(0o755)).unwrap();
    // Opening it waits for a writer that never comes.
    let never = c.path("never");
    assert!(
        Command::new("mkfifo")
            .arg(&never)
            .status()
            .unwrap()
            .success()
    );
    let script = format!(
        "sleep 100 &\n{}/python3 -c 'read x < {}' &\nwait",
        tools.display(),
        never.display()
    );
    let job = c.sbatch(&["-J", "hang"], &script);
    let id = job.to_string();
    let mut said = String::new();
    c.wait("both processes are seen", |c| {
        let out = c.run("purr", &["stacks", &id]);
        said = out.out;
        out.code == 0 && said.contains("sleep 100") && said.contains("exchange (train.py:41)")
    });
    assert!(
        said.starts_with(&format!("job {job} (hang) on n0: ")),
        "{said}"
    );
    assert!(said.contains("sleeping (S) in "), "{said}");
    assert!(said.contains("Thread (idle): \"MainThread\""), "{said}");
    assert!(said.contains("slurm_script"), "the script itself: {said}");
    // Nothing is stopped by looking.
    assert_eq!(c.sacct(job, "State"), "RUNNING");
    let json = c.run("purr", &["stacks", "--json", &id]).ok();
    assert!(json.contains("\"silent_nodes\": []"), "{json}");
    assert!(json.contains("\"python\": \"Thread (idle)"), "{json}");
    c.run("scancel", &[&id]).ok();
    c.wait("the job is gone", |c| {
        c.run("squeue", &["-h", "-j", &id]).out.is_empty()
    });
    let gone = c.run("purr", &["stacks", &id]);
    assert_eq!(gone.code, 1);
    assert!(gone.err.contains("is not running"), "{gone:?}");
}

#[test]
fn stacks_cover_every_node_of_a_job() {
    if !can_run() {
        return;
    }
    let c = Cluster::new(Plan {
        nodes: vec![2, 2],
        ..Plan::default()
    });
    let job = c.sbatch(&["-N2", "-o", "log"], "srun -N2 -n2 sleep 100");
    let id = job.to_string();
    let mut said = String::new();
    c.wait("both nodes are seen", |c| {
        said = c.run("purr", &["stacks", &id]).out;
        said.contains("2 processes: sleeping") && said.contains("    n1: ")
    });
    assert!(
        said.contains("    n0: ") && said.contains(" rank 1"),
        "{said}"
    );
    assert!(said.contains("on n[0-1]: "), "{said}");
}
