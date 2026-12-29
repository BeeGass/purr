//! Daemons are replaced by those of another version while jobs run.
//!
//! Set `PURR_PREVIOUS_VERSION` to upgrade from a released binary to this checkout, or
//! `PURR_OTHER_VERSION` to upgrade from this checkout to a later binary.

use std::io::{BufRead, BufReader, Read, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, ChildStdout, Stdio};

use crate::harness::{BINARY, Cluster, Plan, can_run};

fn versions() -> Option<(PathBuf, PathBuf)> {
    let current = PathBuf::from(BINARY);
    let pair = if let Some(old) = std::env::var_os("PURR_PREVIOUS_VERSION") {
        (PathBuf::from(old), current)
    } else if let Some(new) = std::env::var_os("PURR_OTHER_VERSION") {
        (current, PathBuf::from(new))
    } else {
        eprintln!("skipped: no other version of purr was supplied");
        return None;
    };
    can_run().then_some(pair)
}

#[test]
fn previous_local_clients_can_submit_list_and_cancel_during_an_upgrade() {
    if !can_run() {
        return;
    }
    for var in [
        "PURR_PREVIOUS_VERSION",
        "PURR_V2_VERSION",
        "PURR_V3_VERSION",
        "PURR_V4_VERSION",
        "PURR_V5_VERSION",
    ] {
        let Some(path) = std::env::var_os(var) else {
            eprintln!("skipped: set {var} for a previous client");
            continue;
        };
        let c = Cluster::single();
        eprintln!("checking {var} against the current controller");
        let current = c.sbatch(&["--hold", "--mincpus=2", "-J", "current"], "true");
        c.install_commands(&PathBuf::from(path));
        let old = c.sbatch(&["--hold", "-J", "old"], "echo ran > result");
        let extra = c.sbatch(&["--hold", "--array=1-21", "-J", "batch"], "true");
        let listing = c.run("squeue", &["-h", "-o", "%j"]).ok();
        let view = c.run("sinfo", &["-N", "-h", "-o", "%N"]).ok();
        assert!(view.contains("n0"), "{var} {view}");
        for name in ["current", "old", "batch"] {
            assert!(listing.lines().any(|s| s.trim() == name), "{var} {listing}");
        }
        let filtered = c
            .run("squeue", &["-h", "-o", "%j", "-j", &old.to_string()])
            .ok();
        assert_eq!(filtered.trim(), "old", "{var}");
        c.run("scancel", &[&extra.to_string()]).ok();
        let bad = c.run("sbatch", &["-p", "absent", "--wrap=true"]);
        assert_ne!(bad.code, 0);
        assert!(!bad.err.contains("malformed"), "{var} {bad:?}");
        c.run("scontrol", &["release", &old.to_string()]).ok();
        c.install_commands(std::path::Path::new(BINARY));
        c.wait_state(old, &["COMPLETED"]);
        assert_eq!(c.read("result").trim(), "ran");
        c.wait_state(extra, &["CANCELLED"]);
        assert_eq!(c.shown(current, "JobState"), "PENDING");
        c.run("scancel", &[&current.to_string()]).ok();
    }
}

/// An `srun` that waits for a word and repeats it.
struct Session {
    client: Child,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
}

impl Session {
    fn start(c: &Cluster, options: &[&str]) -> Self {
        let mut args = options.to_vec();
        args.extend(["sh", "-c", "echo hello; read word; echo $word; exit 5"]);
        let mut client = c.command("srun", &args);
        let mut client = client.stdin(Stdio::piped()).spawn().unwrap();
        let mut output = BufReader::new(client.stdout.take().unwrap());
        let mut line = String::new();
        output.read_line(&mut line).unwrap();
        assert_eq!(line, "hello\n");
        Self {
            input: client.stdin.take().unwrap(),
            client,
            output,
        }
    }

    /// Says the word and checks what comes back.
    #[track_caller]
    fn finish(mut self) {
        self.input.write_all(b"word\n").unwrap();
        let mut rest = String::new();
        self.output.read_to_string(&mut rest).unwrap();
        let ended = self.client.wait_with_output().unwrap();
        let err = String::from_utf8_lossy(&ended.stderr);
        assert_eq!(
            (rest.as_str(), ended.status.code()),
            ("word\n", Some(5)),
            "{err}"
        );
    }
}

/// The job id of the only job of this name.
fn job_named(c: &Cluster, name: &str) -> u32 {
    c.run("squeue", &["-h", "-n", name, "-o", "%i"])
        .line()
        .parse()
        .unwrap()
}

#[test]
fn jobs_and_sessions_survive_an_upgrade() {
    let Some((binary, new)) = versions() else {
        return;
    };
    let c = Cluster::new(Plan {
        binary,
        ..Plan::default()
    });
    let batch = c.sbatch(
        &["-o", "batch"],
        "echo ready; n=0; while [ ! -f finish ]; do n=$((n+1)); [ $n -lt 600 ] || exit 58; sleep .05; done; echo done; exit 4",
    );
    let session = Session::start(&c, &["-J", "session"]);
    let interactive = job_named(&c, "session");
    c.wait_file("batch", "ready");

    c.upgrade(None, &new);
    // Local queue reads remain available to the earlier client. A write
    // outside the compatible subset must still receive a version error.
    let mut listed = c
        .run("squeue", &["-h", "-t", "R", "-o", "%i"])
        .ok()
        .lines()
        .map(|s| s.trim().parse::<u32>().unwrap())
        .collect::<Vec<_>>();
    listed.sort_unstable();
    assert_eq!(listed, [batch, interactive]);
    let said = c.run(
        "scontrol",
        &["update", &format!("JobId={interactive}"), "JobName=changed"],
    );
    assert!(said.code != 0 && said.err.contains("version"), "{said:?}");
    c.install_commands(&new);
    c.wait("the new daemon answers", |c| {
        c.run("squeue", &["-h"]).code == 0
    });
    assert_eq!(c.run("squeue", &["-h", "-t", "R"]).ok().lines().count(), 2);
    assert_eq!(job_named(&c, "session"), interactive);

    session.finish();
    std::fs::write(c.path("finish"), "").unwrap();
    c.wait_state(batch, &["FAILED"]);
    assert_eq!(c.sacct(batch, "ExitCode"), "4:0");
    assert_eq!(c.read("batch"), "ready\ndone\n");
    c.wait_state(interactive, &["FAILED"]);
    assert_eq!(c.sacct(interactive, "ExitCode"), "5:0");
    assert_eq!(c.run("srun", &["echo", "new"]).ok(), "new\n");
}

#[test]
fn a_new_client_can_start_a_step_with_old_shepherds() {
    let Some((binary, new)) = versions() else {
        return;
    };
    let c = Cluster::new(Plan {
        binary,
        nodes: vec![2; 2],
        ..Plan::default()
    });
    let job = c.sbatch(&["-N2", "-o", "batch"], "echo ready; sleep 60");
    c.wait_file("batch", "ready");
    c.upgrade(None, &new);
    for node in 0..2 {
        c.upgrade(Some(node), &new);
    }
    c.install_commands(&new);
    c.wait("both nodes registered again", |c| {
        let nodes = c.run("sinfo", &["-h", "-N", "-o", "%t"]);
        nodes.code == 0
            && nodes
                .out
                .lines()
                .filter(|s| *s == "mix" || *s == "alloc")
                .count()
                == 2
    });
    let id = format!("--jobid={job}");
    let args = [
        &id[..],
        "--overlap",
        "-N2",
        "-n2",
        "sh",
        "-c",
        "echo $SLURM_PROCID",
    ];
    let output = c.run("srun", &args).ok();
    let mut ranks: Vec<_> = output.lines().collect();
    ranks.sort_unstable();
    assert_eq!(ranks, ["0", "1"]);

    // The same grant is not enough for MPI. Old shepherds must refuse the step
    // rather than launching two disconnected copies of the program.
    if std::env::var_os("PURR_PREVIOUS_VERSION").is_some() {
        let mpi = [
            &id[..],
            "--overlap",
            "-N2",
            "-n2",
            "--mpi=pmi2",
            "sh",
            "-c",
            "echo ${PMI_RANK:-missing}",
        ];
        let said = c.run("srun", &mpi);
        if said.code == 0 {
            let mut ranks: Vec<_> = said.out.lines().collect();
            ranks.sort_unstable();
            assert_eq!(ranks, ["0", "1"]);
        } else {
            assert!(said.out.is_empty(), "{said:?}");
            assert!(said.err.contains("older version"), "{said:?}");
        }
    }
    c.run("scancel", &[&job.to_string()]).ok();
}

#[test]
fn hosts_can_be_upgraded_one_after_the_other() {
    let Some((binary, new)) = versions() else {
        return;
    };
    let c = Cluster::new(Plan {
        binary,
        nodes: vec![2; 3],
        ..Plan::default()
    });
    let on = |node: &'static str, file: &'static str| ["-w", node, "-o", file];
    let first = c.sbatch(&on("n0", "first"), "echo ready; sleep 3; echo done");
    let second = c.sbatch(&on("n1", "second"), "echo ready; sleep 3; echo done");
    c.wait_file("first", "ready");
    c.wait_file("second", "ready");
    let session = Session::start(&c, &["-w", "n2", "-J", "session"]);
    let interactive = job_named(&c, "session");

    // A node that is ahead of the controller waits for it.
    c.upgrade(Some(0), &new);
    c.upgrade(None, &new);
    c.install_commands(&new);
    c.wait("the new controller answers", |c| {
        c.run("squeue", &["-h"]).code == 0
    });
    let running = || c.run("squeue", &["-h", "-t", "R,CG", "-o", "%i"]).ok();
    assert_eq!(running().lines().count(), 3, "{}", running());
    // The others are behind it. They get no new jobs, and the ones they have go on.
    let later = c.sbatch(&["-w", "n1", "-o", "later"], "echo $SLURMD_NODENAME");
    session.finish();
    c.wait_file("second", "done");
    assert_eq!(c.shown(later, "JobState"), "PENDING");
    assert_eq!(
        c.shown(second, "JobState"),
        "RUNNING",
        "nobody has heard yet"
    );

    for node in [1, 2] {
        c.upgrade(Some(node), &new);
    }
    for job in [first, second, later] {
        assert_eq!(c.wait_state(job, &["COMPLETED", "FAILED"]), "COMPLETED");
    }
    assert_eq!(c.read("first") + &c.read("later"), "ready\ndone\nn1\n");
    c.wait_state(interactive, &["FAILED"]);
    assert_eq!(c.sacct(interactive, "ExitCode"), "5:0");
}
