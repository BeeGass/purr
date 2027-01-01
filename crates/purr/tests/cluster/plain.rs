//! The plain commands, from starting something to having the machine for oneself.

use std::os::unix::fs::PermissionsExt;

use crate::harness::{Cluster, Plan, Said, can_run};

/// What a small job asks for.
const SMALL: [&str; 6] = ["--cpus", "1", "--mem", "50M", "--time", "5m"];

/// `purr COMMAND` with a small job.
fn start<'a>(command: &'a str, rest: &[&'a str]) -> Vec<&'a str> {
    let mut args = vec![command];
    args.extend(SMALL);
    args.extend(rest);
    args
}

/// Starts something in the background and returns its job id.
#[track_caller]
fn batch(c: &Cluster, rest: &[&str]) -> u32 {
    let said = c.run("purr", &start("batch", rest)).ok();
    let id = said.trim_end().parse();
    id.unwrap_or_else(|_| panic!("only the id, for a shell to catch: {said}"))
}

fn about(c: &Cluster, command: &str, job: u32) -> Said {
    c.run("purr", &[command, &job.to_string()])
}

#[test]
fn what_could_never_start_is_refused() {
    if !can_run() {
        return;
    }
    let c = Cluster::new(Plan {
        conf: "PartitionName=short Nodes=ALL MaxTime=4\n".into(),
        ..Plan::default()
    });
    let true_in_short = ["-p", "short", "--", "true"];
    for (command, what) in [
        ("run", "Unable to allocate resources"),
        ("batch", "Batch job submission failed"),
    ] {
        let said = c.run("purr", &start(command, &true_in_short));
        let expected = format!(
            "purr {command}: error: {what}: Requested time limit is invalid (missing or \
             exceeds some limit)\n\
             purr {command}: error: 5 minutes requested, partition short allows 4 minutes\n"
        );
        assert_eq!((said.code, said.err), (1, expected));
    }
    // Slurm lets it wait for a longer limit, and so does what is called as in Slurm.
    let job = c.sbatch(&["-p", "short", "-t", "5"], "true");
    c.wait_state(job, &["PENDING"]);
    let waits = c.run("squeue", &["-h", "-o", "%i %r"]).ok();
    assert_eq!(waits, format!("{job} PartitionTimeLimit\n"));
}

#[test]
fn a_command_runs_as_if_it_ran_here() {
    if !can_run() {
        return;
    }
    let c = Cluster::single();
    let script = ["--", "sh", "-c", "cat; echo err >&2; exit 7"];
    let said = c.run_with("purr", &start("run", &script), "hello\n");
    let said = (said.code, said.out.as_str(), said.err.as_str());
    assert_eq!(
        said,
        (
            7,
            "hello\n",
            "err\npurr run: error: n0: task 0: Exited with exit code 7\n"
        )
    );
    assert_eq!(c.sacct(1, "JobName,ReqCPUS,Timelimit"), "sh|1|00:05:00");

    // Who runs out of something hears what to ask for.
    let greedy = ["sh", "-c", "head -c 200m /dev/zero | tail"];
    let said = c.run("purr", &start("run", &greedy));
    assert_eq!(said.code, 137, "{}", said.err);
    let advice = "It had 50M. Give it more, such as --mem 100M.\n";
    assert!(said.err.ends_with(advice), "{}", said.err);

    let waits = c
        .command("purr", &start("run", &["sleep", "60"]))
        .spawn()
        .unwrap();
    c.wait_state(3, &["RUNNING"]);
    c.limit(3, 1);
    let said = waits.wait_with_output().unwrap();
    let err = String::from_utf8_lossy(&said.stderr);
    assert_eq!(said.status.code(), Some(124), "{err}");
    assert!(
        err.contains("  Give it more time, such as --time "),
        "{err}"
    );

    // What can never run is refused, with what could.
    let args = ["run", "-c", "8", "-m", "50M", "-t", "5m", "true"];
    let said = c.run("purr", &args);
    assert_eq!(said.code, 1);
    let line = "purr run: error: 8 CPUs per task requested, the largest node has 4\n";
    assert!(said.err.ends_with(line), "{}", said.err);
}

#[test]
fn a_job_in_the_background_can_be_followed() {
    if !can_run() {
        return;
    }
    let c = Cluster::single();
    let good = batch(&c, &["--", "sh", "-c", "echo one; sleep 1; echo two"]);
    let follow = c.run("purr", &["logs", "-f", &good.to_string()]);
    assert_eq!(follow.ok(), "one\ntwo\n");
    let waited = about(&c, "wait", good);
    assert_eq!((waited.code, waited.out + &waited.err), (0, String::new()));
    assert_eq!(about(&c, "logs", good).ok(), "one\ntwo\n");
    let known = about(&c, "status", good).ok();
    assert!(known.contains("\"COMPLETED\""), "{known}");
    let kept = c.path("home/purr/logs/alpha");
    assert!(kept.join(format!("{good}.out")).is_file());
    let mode = std::fs::metadata(&kept).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o700);

    // The status of a job is that of whoever waits for it, and of those that depend on it.
    let bad = batch(&c, &["sh", "-c", "echo bad; exit 3"]);
    let after = batch(&c, &["--after", &bad.to_string(), "--name", "next", "true"]);
    let waited = about(&c, "wait", bad);
    assert_eq!(waited.code, 3);
    let advice = format!("What it printed: purr logs {bad}\n");
    assert!(waited.err.ends_with(&advice), "{}", waited.err);
    let waited = about(&c, "wait", after);
    assert_eq!(waited.code, 143, "{}", waited.err);
    let both = c.run("purr", &["wait", &format!("{good},{bad}")]);
    assert_eq!(both.code, 3);

    let long = batch(&c, &["sleep", "60"]);
    assert_eq!(about(&c, "cancel", long).ok(), "");
    assert_eq!(about(&c, "wait", long).code, 143);
    let again = about(&c, "cancel", long);
    let said = format!("purr cancel: job {long} is over already\n");
    assert_eq!((again.code, again.err), (0, said));
    for command in ["cancel", "logs", "status", "wait"] {
        let said = about(&c, command, 999);
        let error = format!("purr {command}: error: There is no job 999\n");
        assert_eq!((said.code, said.err), (1, error));
    }

    // Jobs of `sbatch` are no different, and all tasks of an array are waited for.
    let array = c.sbatch(
        &["-a1-2", "-o", "%a.txt"],
        "echo $SLURM_ARRAY_TASK_ID; exit $((SLURM_ARRAY_TASK_ID - 1))",
    );
    assert_eq!(about(&c, "wait", array).code, 1);
    let task = format!("{array}_2");
    assert_eq!(c.run("purr", &["logs", &task]).ok(), "2\n");
    let which = about(&c, "logs", array);
    let error = format!("purr logs: error: Which of {array}_1 to {array}_2? One at a time\n");
    assert_eq!((which.code, which.err), (1, error));
}

#[test]
fn the_lists_say_what_runs_and_what_ran() {
    if !can_run() {
        return;
    }
    let c = Cluster::single();
    assert_eq!(
        c.run("purr", &["queue"]).ok(),
        "Nothing runs and nothing waits.\n"
    );
    let bad = batch(&c, &["--name", "Training", "sh", "-c", "exit 3"]);
    let good = batch(&c, &["true"]);
    about(&c, "wait", good).ok();
    about(&c, "wait", bad);
    let history = |options: &[&str]| {
        let mut args = vec!["history"];
        args.extend(options);
        let listed = c.run("purr", &args).ok();
        let lines = listed.lines().skip(1);
        let first = lines.map(|l| l.split_whitespace().next().unwrap().to_owned());
        first.collect::<Vec<_>>()
    };
    let [bad, good] = [bad, good].map(|id| id.to_string());
    let mut all = history(&[]);
    all.sort();
    assert_eq!(all, [bad.clone(), good]);
    assert_eq!(history(&["--failed"]), std::slice::from_ref(&bad));
    assert_eq!(history(&["--name", "train"]), std::slice::from_ref(&bad));
    assert_eq!(history(&["--count", "1"]).len(), 1);
    let listed = c.run("purr", &["history", "--failed"]).ok();
    let row: Vec<&str> = listed.lines().nth(1).unwrap().split_whitespace().collect();
    assert_eq!(row[..3], [bad.as_str(), "Training", "FAILED"]);
    assert_eq!(row.last(), Some(&"3"));

    let first = batch(&c, &["--cpus", "4", "sleep", "60"]);
    c.wait_state(first, &["RUNNING"]);
    let second = batch(&c, &["--cpus", "4", "--name", "later", "true"]);
    let listed = c.run("purr", &["queue"]).ok();
    let rows: Vec<Vec<&str>> = listed
        .lines()
        .skip(1)
        .map(|l| l.split_whitespace().collect())
        .collect();
    assert_eq!(rows.len(), 2, "{listed}");
    assert_eq!(rows[0][..3], [&first.to_string(), "sleep", "RUNNING"]);
    assert_eq!(rows[0][4..], ["5m", "4", "50M", "n0"]);
    assert_eq!(rows[1][..3], [&second.to_string(), "later", "PENDING"]);
    assert_eq!(rows[1][3..7], ["-", "5m", "4", "50M"]);
    assert_eq!(rows[1][7..9], ["(Resources)", "within"]);
}

#[test]
fn a_machine_can_be_had_for_oneself() {
    if !can_run() {
        return;
    }
    let c = Cluster::single();
    let job = batch(&c, &["sh", "-c", "echo begun; sleep 60"]);
    c.wait_state(job, &["RUNNING"]);
    let ready = "echo ready > session-ready; exec sleep 60";
    let args = ["--name", "sleep", "--", "sh", "-c", ready];
    let session = c.command("purr", &start("run", &args)).spawn().unwrap();
    c.wait_state(job + 1, &["RUNNING"]);
    // The allocation can be RUNNING before the task has started and can receive SIGTERM.
    c.wait_file("session-ready", "ready");
    let array = ["--parsable", "--array=7", "-Jseven", "--wrap=sleep 60"];
    c.run("sbatch", &array).ok();
    c.wait_state(job + 2, &["RUNNING"]);
    let said = c.run("purr", &["off", "--drain"]).ok();
    let (session_id, seven) = (job + 1, format!("{}_7 (seven)", job + 2));
    let there = format!("Still there: {job} (sh), {session_id} (sleep), {seven}.\n");
    assert!(said.ends_with(&there), "{said}");

    let said = c.run("purr", &["off"]).ok();
    let expected = format!(
        "n0 is yours, until you say purr on.\n\
         Back in the queue, to begin anew: {job} (sh), {seven}.\n\
         Cancelled, since they cannot be repeated: {session_id} (sleep).\n"
    );
    assert_eq!(said, expected);
    let output = session.wait_with_output().unwrap();
    let err = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(143), "{err}");
    // Jobs can still be submitted, and hear what they wait for.
    let next = batch(&c, &["true"]);
    let why = about(&c, "why", next).ok();
    assert!(why.contains("n0 (drained: purr off)"), "{why}");
    assert_eq!(c.run("sinfo", &["-h", "-o", "%t"]).line(), "drain");

    assert_eq!(c.run("purr", &["on"]).ok(), "In service: n0.\n");
    c.wait_state(job, &["RUNNING"]);
    assert_eq!(c.shown(job, "Restarts"), "1");
    about(&c, "wait", next).ok();
    // Twice is no mistake, and a reason of somebody else is told.
    assert_eq!(c.run("purr", &["on"]).ok(), "In service: n0.\n");
    let broken = ["update", "NodeName=n0", "State=DRAIN", "Reason=new fan"];
    c.run("scontrol", &broken).ok();
    let said = c.run("purr", &["on"]).ok();
    let line = "n0 had been taken out for another reason: new fan.\n";
    assert!(said.ends_with(line), "{said}");
}
