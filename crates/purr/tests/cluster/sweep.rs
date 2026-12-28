//! Worker loss, command identity and restart with actual commands on private nodes.

use std::fs;
use std::time::{Duration, Instant};

use crate::harness::{Cluster, Plan, can_run};

fn pool() -> Cluster {
    Cluster::new(Plan {
        nodes: vec![2, 2],
        ..Plan::default()
    })
}

fn status(c: &Cluster, id: u32) -> String {
    c.run("purr", &["sweep", "status", &id.to_string()]).ok()
}

#[test]
fn a_late_wire_receipt_cannot_overwrite_the_new_holder_across_restart() {
    use purr_core::ids::{JobId, Run};
    use purr_core::msg::{ErrorCode, PROTOCOL, Reply, Request};
    use purr_core::sweep::{Answer, Operation, Plan as SweepPlan};
    use purr_core::time::Span;
    use purr_net::{ClientMsg, Conn, Hello, Role, ServerMsg};
    if !can_run() {
        return;
    }
    let c = pool();
    for scope in ["a", "b"] {
        c.run("purr", &["agent", "start", scope]).ok();
    }
    let id = c.sbatch(&["--scope=a"], "sleep 60");
    c.wait_state(id, &["RUNNING"]);
    let run = Run {
        job: JobId(id),
        attempt: 0,
    };
    let ask = |scope: &str, op| {
        let mut conn = Conn::connect(&c.from.join("ctl.sock")).unwrap();
        conn.queue(&Hello {
            protocol: PROTOCOL,
            role: Role::Client,
        });
        conn.queue(&ClientMsg::Enter {
            scope: scope.into(),
            job: None,
        });
        conn.send(&ClientMsg::Request(Request::Sweep { run, op }))
            .unwrap();
        assert!(matches!(
            conn.recv().unwrap(),
            Some(ServerMsg::Done(Ok(())))
        ));
        let Some(ServerMsg::Reply(reply)) = conn.recv().unwrap() else {
            panic!("expected reply")
        };
        reply
    };
    let plan = SweepPlan {
        array: purr_conf::grammar::array("5").unwrap(),
        lease: Span(1000),
        attempts: 2,
        command: [9; 32],
    };
    let pull = |worker| Operation::Pull {
        worker: [worker; 16],
        sequence: 1,
        command: [9; 32],
    };
    assert!(
        matches!(ask("b", Operation::Open(plan.clone())), Reply::Refused(e) if e.code == ErrorCode::AccessDenied)
    );
    assert!(matches!(
        ask("a", Operation::Open(plan)),
        Reply::Sweep(Answer::Status(_))
    ));
    let Reply::Sweep(Answer::Granted(lost, _)) = ask("a", pull(1)) else {
        panic!("first grant")
    };
    c.controller.as_ref().unwrap().restart();
    c.wait("the controller answers", |c| {
        c.run("squeue", &["-h"]).code == 0
    });
    std::thread::sleep(Duration::from_millis(1050));
    let Reply::Sweep(Answer::Granted(next, _)) = ask("a", pull(2)) else {
        panic!("replacement")
    };
    assert_eq!(
        (lost.task, lost.generation, next.task, next.generation),
        (5, 1, 5, 2)
    );
    assert_eq!(
        ask("a", Operation::Complete(lost, 0)),
        Reply::Sweep(Answer::Stale)
    );
    assert!(
        matches!(ask("b", Operation::Complete(next, 0)), Reply::Refused(e) if e.code == ErrorCode::AccessDenied)
    );
    for _ in 0..2 {
        assert_eq!(
            ask("a", Operation::Complete(next, 0)),
            Reply::Sweep(Answer::Accepted)
        );
    }
    assert!(
        matches!(ask("a", Operation::Complete(next, 3)), Reply::Refused(e) if e.code == ErrorCode::Invalid)
    );
    let Reply::Sweep(Answer::Status(status)) = ask("a", Operation::Status) else {
        panic!("status")
    };
    assert_eq!((status.expired, status.succeeded, status.issued), (1, 1, 2));
    c.run("scancel", &[&id.to_string()]).ok();
    c.wait_state(id, &["CANCELLED"]);
}

#[test]
fn a_dead_worker_loses_only_its_claim_and_peers_steal_the_rest() {
    if !can_run() {
        return;
    }
    let c = pool();
    let command = r#"purr sweep run --workers 2 --lease 2s --array 0-7 -- sh -c '
if [ "$PURR_SWEEP_TASK_ID:$PURR_SWEEP_GENERATION" = 0:1 ]; then
    echo "$SLURMD_NODENAME" > lost
    kill -KILL "$PPID"
    exit 0
fi
echo "$SLURMD_NODENAME:$PURR_SWEEP_GENERATION" > "done.$PURR_SWEEP_TASK_ID"'"#;
    let id = c.sbatch(&["-N2", "-n2", "-o", "sweep"], command);
    c.wait_state(id, &["COMPLETED", "FAILED"]);
    let result = status(&c, id);
    assert!(
        result.contains(r#""succeeded":8"#),
        "{result} {}",
        c.read("sweep")
    );
    assert_eq!(c.sacct(id, "State"), "COMPLETED");
    assert!(
        result.contains(r#""expired":1"#) && result.contains(r#""issued":9"#),
        "{result}"
    );
    let lost = c.read("lost");
    for i in 0..8 {
        let done = c.read(&format!("done.{i}"));
        let (node, generation) = done.trim().split_once(':').unwrap();
        assert_ne!(node, lost.trim());
        assert_eq!(generation, if i == 0 { "2" } else { "1" });
    }
}

#[test]
fn a_stopped_worker_cannot_keep_the_step_alive_after_redistribution() {
    if !can_run() {
        return;
    }
    let c = pool();
    let command = r#"purr sweep run --workers 2 --lease 1s --array 0-3 -- sh -c '
if [ "$PURR_SWEEP_TASK_ID:$PURR_SWEEP_GENERATION" = 0:1 ]; then
    kill -STOP "$PPID"
fi'"#;
    let id = c.sbatch(&["-N2", "-n2", "-o", "sweep"], command);
    assert_eq!(
        c.wait_state(id, &["COMPLETED", "FAILED"]),
        "COMPLETED",
        "{}",
        c.read("sweep")
    );
    let result = status(&c, id);
    assert!(
        result.contains(r#""succeeded":4"#) && result.contains(r#""expired":1"#),
        "{result}"
    );
}

#[test]
fn parameter_lines_are_literal_and_recovery_preserves_the_claims() {
    if !can_run() {
        return;
    }
    let c = pool();
    let rows = ["a b", "$(touch injected)", "a'b", "é", "", "the last"];
    fs::write(c.path("params"), rows.join("\n")).unwrap();
    let script = r#"purr sweep run --workers 2 --lease 30s --values params -- sh -c '
echo "$PURR_SWEEP_GENERATION" >> "runs.$PURR_SWEEP_TASK_ID"
while [ ! -e go ]; do sleep 0.05; done
printf %s "$PURR_SWEEP_VALUE" > "value.$PURR_SWEEP_TASK_ID"'"#;
    let id = c.sbatch(&["-N2", "-n2", "-o", "values"], script);
    c.wait_file("runs.0", "1");
    c.wait_file("runs.1", "1");
    assert!(status(&c, id).contains(r#""active":2"#));
    c.controller.as_ref().unwrap().restart();
    c.wait("the controller answers", |c| {
        c.run("squeue", &["-h"]).code == 0
    });
    assert!(status(&c, id).contains(r#""active":2"#));
    fs::write(c.path("go"), "").unwrap();
    assert_eq!(
        c.wait_state(id, &["COMPLETED", "FAILED"]),
        "COMPLETED",
        "{}",
        c.read("values")
    );
    assert!(status(&c, id).contains(r#""succeeded":6"#));
    for (i, value) in rows.iter().enumerate() {
        assert_eq!(c.read(&format!("value.{i}")), *value);
        assert_eq!(c.read(&format!("runs.{i}")), "1\n");
    }
    assert!(!c.path("injected").exists());
}

#[test]
fn separate_workers_verify_the_command_and_honour_a_sparse_array() {
    if !can_run() {
        return;
    }
    let c = Cluster::single();
    let script = r#"set -e
cmd='echo "$PURR_SWEEP_TASK_ID" >> seen'
purr sweep init --array 2-8:3,20%1 -- sh -c "$cmd"
if purr sweep worker -- true; then exit 2; fi
srun -n2 purr sweep worker -- sh -c "$cmd"
purr sweep status"#;
    let id = c.sbatch(&["-n2", "-o", "manual"], script);
    assert_eq!(
        c.wait_state(id, &["COMPLETED", "FAILED"]),
        "COMPLETED",
        "{}",
        c.read("manual")
    );
    assert_eq!(c.read("seen"), "2\n5\n8\n20\n");
    assert!(status(&c, id).contains(r#""issued":4"#));
}

#[test]
fn timed_out_commands_exhaust_the_budget_and_nonzero_results_are_terminal() {
    if !can_run() {
        return;
    }
    let c = Cluster::single();
    let script = r#"purr sweep run --workers 1 --array 0-1 --lease 1s --attempts 2 -- sh -c '
echo "$PURR_SWEEP_TASK_ID:$PURR_SWEEP_GENERATION" >> tries
if [ "$PURR_SWEEP_TASK_ID" = 0 ]; then sleep 5; touch leaked; fi
exit 17'"#;
    let id = c.sbatch(&["-o", "failed"], script);
    assert_eq!(c.wait_state(id, &["COMPLETED", "FAILED"]), "FAILED");
    let result = status(&c, id);
    assert!(
        result.contains(r#""failed":1"#) && result.contains(r#""exhausted":1"#),
        "{result}"
    );
    assert_eq!(c.read("tries"), "0:1\n0:2\n1:1\n");
    assert!(!c.path("leaked").exists());
}

#[test]
#[ignore = "measures the completion tail of skewed independent commands"]
fn compare_the_tail_on_two_workers() {
    if !can_run() {
        return;
    }
    let c = pool();
    fs::write(
        c.path("one.sh"),
        r#"if [ "$1" -lt 4 ]; then sleep 0.35; else sleep 0.02; fi
echo "$1" >> "$2""#,
    )
    .unwrap();
    let measure = |script: &str, name: &str| {
        let at = Instant::now();
        let id = c.sbatch(&["-N2", "-n2"], script);
        assert_eq!(c.wait_state(id, &["COMPLETED", "FAILED"]), "COMPLETED");
        let elapsed = at.elapsed();
        let mut results: Vec<u32> = c
            .read(name)
            .lines()
            .map(|line| line.parse().unwrap())
            .collect();
        results.sort_unstable();
        assert_eq!(results, (0..8).collect::<Vec<_>>());
        elapsed
    };
    let fixed = r#"srun -n2 sh -c 'for i in 0 1 2 3; do sh one.sh "$((SLURM_PROCID * 4 + i))" fixed; done'"#;
    let dynamic = r#"purr sweep run --array 0-7 --workers 2 -- sh -c 'sh one.sh "$PURR_SWEEP_TASK_ID" dynamic'"#;
    let mut times = [Vec::<Duration>::new(), Vec::new()];
    for round in 0..3 {
        for i in [round % 2, 1 - round % 2] {
            let (script, name) = [(fixed, "fixed"), (dynamic, "dynamic")][i];
            fs::write(c.path(name), "").unwrap();
            times[i].push(measure(script, name));
        }
    }
    eprintln!(
        "completed eight skewed tasks with two workers, fixed {:?}, pull {:?}",
        times[0], times[1]
    );
}
