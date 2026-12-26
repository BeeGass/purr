//! Daemons are replaced by those of another version while jobs run.
//!
//! `PURR_OTHER_VERSION` names a binary with another `PROTOCOL` and other messages. Without
//! it these tests do nothing.

use std::io::{BufRead, BufReader, Read, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, ChildStdout, Stdio};

use crate::harness::{Cluster, Plan, can_run};

fn other_version() -> Option<PathBuf> {
    let path = std::env::var_os("PURR_OTHER_VERSION").map(PathBuf::from);
    if path.is_none() {
        eprintln!("skipped: PURR_OTHER_VERSION names no binary");
    }
    path.filter(|_| can_run())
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
    let Some(new) = other_version() else {
        return;
    };
    let c = Cluster::single();
    let batch = c.sbatch(&["-o", "batch"], "echo ready; sleep 2; echo done; exit 4");
    let session = Session::start(&c, &["-J", "session"]);
    let interactive = job_named(&c, "session");
    c.wait_file("batch", "ready");

    c.upgrade(None, &new);
    // Commands that were left behind say what is wrong.
    let said = c.run("squeue", &["-h"]);
    assert!(said.code != 0 && said.err.contains("version"), "{said:?}");
    c.install_commands(&new);
    c.wait("the new daemon answers", |c| {
        c.run("squeue", &["-h"]).code == 0
    });
    assert_eq!(c.run("squeue", &["-h", "-t", "R"]).ok().lines().count(), 2);

    session.finish();
    c.wait_state(batch, &["FAILED"]);
    assert_eq!(c.sacct(batch, "ExitCode"), "4:0");
    assert_eq!(c.read("batch"), "ready\ndone\n");
    c.wait_state(interactive, &["FAILED"]);
    assert_eq!(c.sacct(interactive, "ExitCode"), "5:0");
    assert_eq!(c.run("srun", &["echo", "new"]).ok(), "new\n");
}

#[test]
fn hosts_can_be_upgraded_one_after_the_other() {
    let Some(new) = other_version() else {
        return;
    };
    let c = Cluster::new(Plan {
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
