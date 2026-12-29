//! What is said to and about the steps of running jobs.

use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

use crate::harness::{Cluster, Plan, can_run};

fn three_nodes() -> Cluster {
    Cluster::new(Plan {
        nodes: vec![2, 2, 2],
        conf: "SlurmdTimeout=2\nKillWait=1\n".into(),
        ..Plan::default()
    })
}

/// The lines a command printed, each cut into its fields.
fn fields(text: &str) -> Vec<Vec<&str>> {
    text.lines().map(|l| l.split('|').collect()).collect()
}

#[test]
fn running_steps_are_measured_where_they_run() {
    if !can_run() {
        return;
    }
    let mut c = three_nodes();
    let script = "srun true\nsrun -N2 -n4 sh -c 'head -c 20000000 /dev/zero >/dev/null; sleep 30'";
    let job = c.sbatch(&["-N2", "-n4", "-o", "out"], script);
    let id = job.to_string();
    let listed = [
        "-n",
        "-P",
        "-j",
        &id,
        "-o",
        "JobID,NTasks,MaxRSS,MaxRSSNode",
    ];
    c.wait("the second step runs", |c| {
        let out = c.run("sstat", &listed).out;
        fields(&out)
            .iter()
            .any(|f| f.first() == Some(&format!("{id}.1").as_str()))
    });
    // Also from the host of a node that is not the controller's.
    for node in [None, Some(1)] {
        if let Some(node) = node {
            c.on_node(node);
        }
        let out = c.run("sstat", &listed).ok();
        let rows = fields(&out);
        assert_eq!(rows.len(), 1, "{out}");
        assert_eq!(rows[0][0], format!("{id}.1"));
        assert_eq!(rows[0][1], "4");
        assert!(rows[0][2].ends_with(['K', 'M']), "{out}");
        assert!(["n0", "n1"].contains(&rows[0][3]), "{out}");
        let all = ["-a", "-n", "-P", "-j", &id, "-o", "JobID"];
        assert_eq!(c.run("sstat", &all).ok(), format!("{id}.batch\n{id}.1\n"));
        let pids = c
            .run("sstat", &["-i", "-n", "-P", "-j", &format!("{id}.1")])
            .ok();
        let nodes: Vec<&str> = fields(&pids).iter().map(|f| f[1]).collect();
        assert_eq!(nodes, ["n0", "n1"], "{pids}");
    }
    let states = ["-n", "-P", "-j", &id, "-o", "JobID,State,NTasks,NNodes"];
    assert_eq!(
        c.run("sacct", &states).ok(),
        format!(
            "{id}|RUNNING||2\n{id}.batch|RUNNING|1|1\n{id}.0|COMPLETED|4|2\n{id}.1|RUNNING|4|2\n"
        )
    );
    c.run("scancel", &[&id]).ok();
    c.wait_state(job, &["CANCELLED"]);
    let after = c.run("sstat", &["-j", &id]);
    assert_eq!(after.code, 0, "{after:?}");
    assert!(
        after
            .err
            .contains(&format!("sstat: error: No steps running for job {id}")),
        "{after:?}"
    );
    let unknown = c.run("sstat", &["-j", "999"]);
    assert_eq!(unknown.code, 0, "{unknown:?}");
    assert!(
        unknown
            .err
            .contains("sstat: error: couldn't get steps for JobId=999"),
        "{unknown:?}"
    );
}

/// A command of the cluster that runs on while the test goes on. Its output is read on the side.
struct Running {
    child: Child,
    out: Receiver<String>,
    said: String,
}

impl Running {
    fn start(c: &Cluster, mut command: Command) -> Self {
        let mut child = command.stdin(Stdio::piped()).spawn().unwrap();
        let from = child.stdout.take().unwrap();
        let (lines, out) = mpsc::channel();
        std::thread::spawn(move || {
            let mut from = BufReader::new(from);
            let mut line = Vec::new();
            while from.read_until(b'\n', &mut line).is_ok_and(|n| n > 0) {
                let _ = lines.send(String::from_utf8_lossy(&line).into_owned());
                line.clear();
            }
        });
        // Where the first job of a cluster gets its number.
        c.wait("the job runs", |c| !c.run("squeue", &["-h"]).out.is_empty());
        Self {
            child,
            out,
            said: String::new(),
        }
    }

    /// Reads until `text` has been written this many times.
    #[track_caller]
    fn read_until(&mut self, text: &str, times: usize) {
        while self.said.matches(text).count() < times {
            let line = self.out.recv_timeout(Duration::from_secs(10));
            self.said += &line.unwrap_or_else(|_| panic!("{text} {times} times in {}", self.said));
        }
    }

    /// Writes on its input, which stays open.
    fn type_in(&mut self, text: &str) {
        let stdin = self.child.stdin.as_mut().unwrap();
        stdin.write_all(text.as_bytes()).unwrap();
    }

    /// Closes its input, waits for its end and returns its status, output and errors.
    #[track_caller]
    fn end(mut self) -> (i32, String, String) {
        drop(self.child.stdin.take());
        let until = Instant::now() + Duration::from_secs(20);
        let status = loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                break status;
            }
            if Instant::now() >= until {
                let _ = self.child.kill();
                panic!("does not end: {}", self.said);
            }
            std::thread::sleep(Duration::from_millis(5));
        };
        let mut errors = String::new();
        self.child
            .stderr
            .take()
            .unwrap()
            .read_to_string(&mut errors)
            .unwrap();
        while let Ok(line) = self.out.recv_timeout(Duration::from_secs(10)) {
            self.said += &line;
        }
        (status.code().unwrap_or(-1), self.said, errors)
    }
}

fn first_job(c: &Cluster) -> String {
    c.run("squeue", &["-h", "-o", "%i"]).line()
}

#[test]
fn a_second_place_joins_the_streams_of_a_step() {
    if !can_run() {
        return;
    }
    let mut c = three_nodes();
    let task = "echo early; read l; echo got $l; exit $((SLURM_PROCID == 3 ? 7 : 0))";
    let args = ["-N2", "-n4", "-l", "sh", "-c", task];
    let mut srun = Running::start(&c, c.command("srun", &args));
    srun.read_until("early", 4);
    let step = format!("{}.0", first_job(&c));
    // From the host of a node, so that both ways to a node are taken.
    c.on_node(1);
    let layout = c.run("sattach", &["--layout", &step]).ok();
    assert_eq!(
        layout,
        "Job step layout:\n\t4 tasks, 2 nodes (n[0-1])\n\n\
         \tNode 0 (n0), 2 task(s): 0 1 \n\tNode 1 (n1), 2 task(s): 2 3 \n"
    );
    let mut attached = Running::start(&c, c.command("sattach", &["-l", &step]));
    // What was written before it came.
    attached.read_until("early", 4);
    // What is typed there reaches every task.
    attached.type_in("there\n");
    attached.read_until("got there", 4);
    let (code, out, err) = attached.end();
    assert_eq!(code, 7, "{out}{err}");
    for task in 0..4 {
        assert!(out.contains(&format!("{task}: early\n")), "{out}");
        assert!(out.contains(&format!("{task}: got there\n")), "{out}");
    }
    assert_eq!(err, "sattach: error: task 3 exited with exit code 7\n");
    // The srun that was attached all along has it all.
    let (code, out, _) = srun.end();
    assert_eq!(code, 7);
    assert_eq!(out.matches("got there").count(), 4, "{out}");
}

#[test]
fn one_who_does_not_read_does_not_hold_the_step() {
    if !can_run() {
        return;
    }
    let c = Cluster::single();
    let task = "echo ready; while [ ! -e go ]; do sleep 0.05; done; head -c 20000000 /dev/zero";
    let mut srun = Running::start(&c, c.command("srun", &["-l", "sh", "-c", task]));
    srun.read_until("ready", 1);
    let step = format!("{}.0", first_job(&c));
    let mut slow = c.command("sattach", &[&step]).spawn().unwrap();
    let mut from = BufReader::new(slow.stdout.take().unwrap());
    let (first, heard) = mpsc::channel();
    let (go_on, paused) = mpsc::channel::<()>();
    let reader = std::thread::spawn(move || {
        let mut line = String::new();
        from.read_line(&mut line).unwrap();
        first.send(line).unwrap();
        // Until the test says so, nothing more is taken.
        let _ = paused.recv();
        let mut rest = Vec::new();
        from.read_to_end(&mut rest).unwrap();
        rest
    });
    let line = heard.recv_timeout(Duration::from_secs(10));
    assert_eq!(line.as_deref(), Ok("ready\n"));
    // Nothing more is read from it, and the step ends all the same.
    std::fs::write(c.path("go"), "").unwrap();
    let (code, out, _) = srun.end();
    assert_eq!(code, 0);
    assert!(out.len() > 20_000_000, "{}", out.len());
    go_on.send(()).unwrap();
    let rest = reader.join().unwrap();
    let said = slow.wait_with_output().unwrap();
    let err = String::from_utf8_lossy(&said.stderr);
    assert!(rest.len() < 20_000_000, "{} {err}", rest.len());
    assert!(err.contains("bytes of output were left out"), "{err}");
}

#[test]
fn tasks_that_write_for_themselves_are_read_where_they_write() {
    if !can_run() {
        return;
    }
    let c = Cluster::single();
    let script = "srun sh -c 'echo one; while [ ! -e go ]; do sleep 0.05; done; echo two'";
    let job = c.sbatch(&["-o", "out"], script);
    c.wait_file("out", "one");
    let step = format!("{job}.0");
    let mut attached = Running::start(&c, c.command("sattach", &[&step]));
    attached.read_until("one", 1);
    std::fs::write(c.path("go"), "").unwrap();
    let (code, out, err) = attached.end();
    assert_eq!((code, err.as_str()), (0, ""), "{out}");
    assert!(out.ends_with("one\ntwo\n"), "{out}");
}

#[test]
fn a_terminal_or_pipe_of_its_srun_cannot_be_joined_unless_asked_for() {
    if !can_run() {
        return;
    }
    let c = Cluster::single();
    let wait = ["sh", "-c", "echo here; read l; echo $l"];
    let mut srun = Running::start(&c, c.command("srun", &wait));
    srun.read_until("here", 1);
    let step = format!("{}.0", first_job(&c));
    let refused = c.run("sattach", &[&step]);
    assert_eq!(refused.code, 1, "{refused:?}");
    assert!(refused.err.contains("cannot be joined"), "{refused:?}");
    for (wrong, why) in [
        ("999.0", "Invalid job id specified"),
        (&format!("{}.7", first_job(&c)), "Invalid job id specified"),
    ] {
        let said = c.run("sattach", &[wrong]);
        assert_eq!(said.code, 1, "{said:?}");
        let wanted = format!("sattach: error: Could not get job step info: {why}\n");
        assert_eq!(said.err, wanted);
    }
    srun.type_in("done\n");
    assert_eq!(srun.end().0, 0);

    let mut command = c.command("srun", &wait);
    command.env("PURR_ATTACHABLE", "1");
    let mut srun = Running::start(&c, command);
    srun.read_until("here", 1);
    let step = format!("{}.0", first_job(&c));
    let mut attached = Running::start(&c, c.command("sattach", &[&step]));
    attached.read_until("here", 1);
    attached.type_in("typed elsewhere\n");
    srun.read_until("typed elsewhere", 1);
    assert_eq!(attached.end().0, 0);
    assert_eq!(srun.end().0, 0);
}
