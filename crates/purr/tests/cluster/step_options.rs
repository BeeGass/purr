//! `srun --multi-prog`, the task hooks of `srun` and the choice of a step's nodes.

use std::os::unix::fs::PermissionsExt;

use crate::harness::{Cluster, Plan, can_run};

fn three_nodes() -> Cluster {
    Cluster::new(Plan {
        nodes: vec![2, 2, 2],
        conf: "SlurmdTimeout=2\nKillWait=1\n".into(),
        ..Plan::default()
    })
}

fn sorted(text: &str) -> Vec<&str> {
    let mut lines: Vec<&str> = text.lines().collect();
    lines.sort_unstable();
    lines
}

/// Writes a program into the cluster's directory and returns its path.
fn program(c: &Cluster, name: &str, body: &str) -> String {
    let path = c.path(name);
    std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path.display().to_string()
}

/// Waits for a batch job and says what it wrote.
#[track_caller]
fn done(c: &Cluster, job: u32, out: &str) -> String {
    assert_eq!(
        c.wait_state(job, &["COMPLETED", "FAILED"]),
        "COMPLETED",
        "{}",
        c.read(out)
    );
    c.read(out)
}

#[test]
fn each_task_runs_what_its_line_says() {
    if !can_run() {
        return;
    }
    let c = three_nodes();
    program(&c, "here.sh", "echo here $SLURM_PROCID");
    let conf = "# who runs what\n0-2 echo task %t offset %o 'as %t is'\n3 here.sh\n";
    std::fs::write(c.path("m.conf"), conf).unwrap();
    // As many tasks as the file names, on two nodes.
    let args = ["-N2", "-l", "--multi-prog", "m.conf", "more"];
    let out = c.run("srun", &args).ok();
    assert_eq!(
        sorted(&out),
        [
            "0: task 0 offset 0 as %t is more",
            "1: task 1 offset 1 as %t is more",
            "2: task 2 offset 2 as %t is more",
            "3: here 3",
        ]
    );
    // And in a job, where each node reads the file for its tasks.
    let job = c.sbatch(
        &["-N2", "-n4", "-o", "out"],
        "srun -l --multi-prog m.conf | sort",
    );
    assert!(done(&c, job, "out").ends_with("2: task 2 offset 2 as %t is\n3: here 3\n"));
    let few = c.run("srun", &["-n5", "--multi-prog", "m.conf"]);
    assert_eq!(few.code, 1, "{few:?}");
    assert_eq!(
        few.err,
        "srun: error: Configuration file m.conf invalid, no record for task id 4\n"
    );
    let gone = c.run("srun", &["--multi-prog", "none.conf"]);
    assert_eq!(
        gone.err,
        "srun: error: Could not open multi_prog config file none.conf\n"
    );
}

#[test]
fn a_step_runs_on_the_nodes_it_names() {
    if !can_run() {
        return;
    }
    let mut c = three_nodes();
    let show = "sh -c 'echo $SLURMD_NODENAME $SLURM_NODEID $SLURM_PROCID \"$SLURM_STEP_NODELIST\"'";
    let script = format!(
        "srun -N2 -n2 -w n2,n1 {show} | sort > w\n\
         srun -N2 -n2 -x n0 {show} | sort > x\n\
         srun -r 2 -N1 -n1 {show} > r\n\
         srun -N2 -n2 -x n0 -o shared sh -c 'echo $SLURMD_NODENAME'\n\
         srun -N1 -n1 -w n1 sh -c 'touch running; sleep 0.5; touch done' &\n\
         while [ ! -e running ]; do sleep 0.05; done\n\
         srun -N1 -n1 -w n1 sh -c 'test -e done && echo after' > second\n\
         wait\n\
         srun -N1 -n1 -w nowhere true 2> nowhere; echo $? >> nowhere\n\
         srun -r 3 true 2> far; echo $? >> far"
    );
    // Steps are asked for from a node that may have no part in them.
    c.on_node(1);
    let job = c.sbatch(&["-N3", "-n6", "-w", "n[0-2]", "-o", "out"], &script);
    done(&c, job, "out");
    assert_eq!(
        c.read("w"),
        "n1 0 0 n[1-2]\nn2 1 1 n[1-2]\n",
        "{}",
        c.read("out")
    );
    assert_eq!(c.read("x"), "n1 0 0 n[1-2]\nn2 1 1 n[1-2]\n");
    assert_eq!(c.read("r"), "n2 0 0 n2\n");
    assert_eq!(sorted(&c.read("shared")), ["n1", "n2"]);
    // The second had to wait for what the first had taken on that node.
    assert_eq!(c.read("second"), "after\n");
    let nowhere = format!(
        "srun: error: Unable to create step for job {job}: Requested node configuration is \
         not available\n1\n"
    );
    assert_eq!(c.read("nowhere"), nowhere);
    assert!(
        c.read("far").starts_with("srun: error: --relative"),
        "{}",
        c.read("far")
    );
    let alone = c.run("srun", &["-r", "1", "true"]);
    assert_eq!(
        alone.err,
        "srun: fatal: --relative option invalid for job allocation request\n"
    );
}

#[test]
fn tasks_have_their_hooks() {
    if !can_run() {
        return;
    }
    // The hooks of the cluster, to see in which order both run.
    let hooks = tempfile::tempdir().unwrap();
    let write = |name: &str, body: &str| {
        let path = hooks.path().join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path.display().to_string()
    };
    let prolog = write("prolog", "echo export ORDER=cluster");
    let epilog = write("epilog", "echo cluster >> order.$SLURM_PROCID");
    let c = Cluster::new(Plan {
        nodes: vec![2, 2],
        conf: format!("TaskProlog={prolog}\nTaskEpilog={epilog}\n"),
        ..Plan::default()
    });
    let pro = program(
        &c,
        "pro",
        "echo print prolog of $SLURM_PROCID\necho export ORDER=$ORDER,own\necho unset HOME",
    );
    let epi = program(&c, "epi", "echo own >> order.$SLURM_PROCID\nexit 3");
    let args = [
        "-N2",
        "-n2",
        "-l",
        &format!("--task-prolog={pro}"),
        &format!("--task-epilog={epi}"),
        "sh",
        "-c",
        "echo task $SLURM_PROCID $ORDER ${HOME:-homeless}",
    ];
    let said = c.run("srun", &args);
    assert_eq!(said.code, 0, "{said:?}");
    assert_eq!(
        sorted(&said.out),
        [
            "0: prolog of 0",
            "0: task 0 cluster,own homeless",
            "1: prolog of 1",
            "1: task 1 cluster,own homeless",
        ]
    );
    assert!(said.err.contains("TaskEpilog failed status=3"), "{said:?}");
    for task in ["0", "1"] {
        c.wait_file(&format!("order.{task}"), "cluster\n");
        assert_eq!(c.read(&format!("order.{task}")), "own\ncluster\n");
    }
    let bad = program(&c, "bad", "exit 4");
    let failed = c.run("srun", &[&format!("--task-prolog={bad}"), "echo", "ran"]);
    assert_eq!((failed.code, failed.out.as_str()), (1, ""), "{failed:?}");
    assert!(
        failed.err.contains("--task-prolog failed status=4"),
        "{failed:?}"
    );
    let relative = c.run("srun", &["--task-prolog=pro", "true"]);
    assert_eq!(
        relative.err,
        "srun: error: --task-prolog must be a fully qualified pathname (pro)\n"
    );
}
