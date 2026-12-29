//! Files sent to the nodes of a job: `sbcast` and `srun --bcast`. The nodes of a test share
//! one filesystem, as those of many clusters do.

use std::os::unix::fs::{MetadataExt, PermissionsExt};

use crate::harness::{Cluster, Plan, can_run};

fn three_nodes() -> Cluster {
    Cluster::new(Plan {
        nodes: vec![2, 2, 2],
        conf: "SlurmdTimeout=2\nKillWait=1\n".into(),
        ..Plan::default()
    })
}

/// Writes a script into the cluster's directory.
fn program(c: &Cluster, name: &str, body: &str) {
    let path = c.path(name);
    std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

fn sorted(text: &str) -> Vec<&str> {
    let mut lines: Vec<&str> = text.lines().collect();
    lines.sort_unstable();
    lines
}

/// The names in the cluster's directory that begin like this.
fn starting(c: &Cluster, start: &str) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(c.path(""))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with(start))
        .collect();
    names.sort();
    names
}

#[test]
fn a_file_goes_to_the_nodes_of_a_job() {
    if !can_run() {
        return;
    }
    let c = three_nodes();
    program(&c, "tool", "echo the tool");
    let job = c.sbatch(&["-N3", "-o", "out"], "sleep 30");
    c.wait_state(job, &["RUNNING"]);
    let id = job.to_string();
    let send = |args: &[&str]| {
        let all = [&["-j", &id][..], args].concat();
        c.run("sbcast", &all)
    };
    send(&["-w", "n1", "tool", "sent"]).ok();
    assert_eq!(c.read("sent"), "#!/bin/sh\necho the tool\n");
    let mode = std::fs::metadata(c.path("sent")).unwrap().mode();
    assert_eq!(mode & 0o700, 0o700);
    let there = send(&["tool", "sent"]);
    assert_eq!(there.code, 1, "{there:?}");
    let refusals: Vec<String> = ["n0", "n1", "n2"]
        .iter()
        .map(|n| format!("sbcast: error: REQUEST_FILE_BCAST({n}): File exists"))
        .collect();
    assert_eq!(sorted(&there.err), refusals);
    program(&c, "tool", "echo another");
    send(&["-f", "-p", "tool", "sent"]).ok();
    assert_eq!(c.read("sent"), "#!/bin/sh\necho another\n");
    let times = |name: &str| std::fs::metadata(c.path(name)).unwrap().mtime_nsec();
    assert_eq!(times("sent"), times("tool"));
    let gone = send(&["nothing", "sent"]);
    assert_eq!(
        (gone.code, gone.err.as_str()),
        (
            255,
            "sbcast: error: Can't open `nothing`: No such file or directory\n"
        )
    );
    let nowhere = send(&["-w", "n0", "tool", "no/such/dir"]);
    assert_eq!(
        nowhere.err,
        "sbcast: error: REQUEST_FILE_BCAST(n0): No such file or directory\n"
    );
    let outside = c.run("sbcast", &["tool", "sent"]);
    assert!(
        outside.err.starts_with("sbcast: error: Need a job id"),
        "{outside:?}"
    );
    c.run("scancel", &[&id]).ok();
    c.wait_state(job, &["CANCELLED"]);
    let late = send(&["tool", "sent"]);
    assert_eq!(
        late.err,
        "sbcast: error: Job/step already completing or completed\n"
    );
}

#[test]
fn a_program_is_sent_along_and_removed_with_the_job() {
    if !can_run() {
        return;
    }
    let c = three_nodes();
    program(&c, "tool", "echo $SLURMD_NODENAME ${0##*/}");
    // A step of a job, with a name for each node; then one file for all.
    let script = "srun -N3 --bcast tool | sort > each\n\
                  srun -N2 -x n0 --bcast=one tool | sort > one.out\n\
                  ls slurm_bcast_* one > there";
    let job = c.sbatch(&["-N3", "-o", "out"], script);
    assert_eq!(
        c.wait_state(job, &["COMPLETED", "FAILED"]),
        "COMPLETED",
        "{}",
        c.read("out")
    );
    let named = |node: &str| format!("slurm_bcast_{job}.0_{node}");
    let each = c.read("each");
    assert_eq!(
        sorted(&each),
        [
            format!("n0 {}", named("n0")),
            format!("n1 {}", named("n1")),
            format!("n2 {}", named("n2")),
        ]
    );
    assert_eq!(c.read("one.out"), "n1 one\nn2 one\n");
    assert_eq!(
        c.read("there"),
        format!("one\n{}\n{}\n{}\n", named("n0"), named("n1"), named("n2"))
    );
    c.wait("what was sent is gone", |c| {
        starting(c, "slurm_bcast_").is_empty() && !c.path("one").exists()
    });
    // A job of its own, into a directory.
    std::fs::create_dir(c.path("to")).unwrap();
    let said = c.run("srun", &["-N3", "-l", "--bcast=to/", "tool"]);
    let out = said.ok();
    assert_eq!(out.matches("slurm_bcast_").count(), 3, "{out}");
    c.wait("what was sent is gone", |c| {
        std::fs::read_dir(c.path("to")).unwrap().next().is_none()
    });
}

#[test]
fn libraries_go_with_the_program() {
    if !can_run() {
        return;
    }
    let c = Cluster::single();
    // Every library of a shell, as if none of them were on the node.
    let script = "srun --bcast=shell --send-libs --bcast-exclude=NONE sh -c \
                  'echo $LD_LIBRARY_PATH; ls shell_libs' > said";
    let job = c.sbatch(&["-o", "out"], script);
    assert_eq!(
        c.wait_state(job, &["COMPLETED", "FAILED"]),
        "COMPLETED",
        "{}",
        c.read("out")
    );
    let said = c.read("said");
    let mut lines = said.lines();
    let path = lines.next().unwrap();
    assert!(
        path.starts_with(&c.path("shell_libs").display().to_string()),
        "{said}"
    );
    assert!(lines.any(|l| l.starts_with("libc.so")), "{said}");
    c.wait("what was sent is gone", |c| {
        !c.path("shell").exists() && !c.path("shell_libs").exists()
    });
}
