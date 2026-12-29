//! Exercise the binary dispatcher, real controller refusals and untrusted streams.
use crate::harness::{Cluster, Plan, Said, can_run, reserve_port};
use purr_net::json::{Value, parse};
use purr_net::{ClientMsg, Conn, ControlOperation, Hello, paths};

const ORDERS: [(&str, &str, &str, ControlOperation); 3] = [
    (
        "scontrol",
        "reconfigure",
        "reconfigure",
        ControlOperation::Reconfigure,
    ),
    (
        "sdiag",
        "--reset",
        "reset_stats",
        ControlOperation::ResetStats,
    ),
    (
        "scontrol",
        "shutdown",
        "shutdown",
        ControlOperation::Shutdown,
    ),
];

fn string<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or_default()
}

#[track_caller]
fn read(said: &Said, command: &str) -> Vec<Value> {
    assert_eq!(said.err, "", "{said:?}");
    assert!(said.out.ends_with('\n'), "{said:?}");
    let lines: Vec<_> = said
        .out
        .lines()
        .map(|line| parse(line.as_bytes()).unwrap())
        .collect();
    for (i, v) in lines.iter().enumerate() {
        assert_eq!(string(v, "schema"), "purr.command/1", "{v:?}");
        assert_eq!(string(v, "command"), command, "{v:?}");
        assert_eq!(v.get("seq").unwrap().as_i64(), Some(i as i64));
        match string(v, "event") {
            "rpc" => {
                assert_eq!(
                    v.get("protocol").unwrap().as_i64(),
                    Some(i64::from(purr_core::msg::PROTOCOL))
                );
                assert_ne!(string(v, "kind"), "");
                assert_ne!(string(v, "method"), "");
                assert_eq!(
                    v.get("error").is_none(),
                    v.get("ok").unwrap().as_bool().unwrap()
                );
            }
            "value" => assert!(v.get("data").unwrap().as_object().is_some()),
            "stdout" | "stderr" => assert!(matches!(string(v, "encoding"), "utf8" | "hex")),
            "result" => assert_eq!(i + 1, lines.len()),
            other => panic!("unexpected {other}: {v:?}"),
        }
    }
    let last = lines.last().unwrap();
    assert_eq!(string(last, "event"), "result", "{last:?}");
    assert_eq!(
        last.get("status").unwrap().as_i64(),
        Some(i64::from(said.code))
    );
    assert_eq!(last.get("ok").unwrap().as_bool(), Some(said.code == 0));
    assert_eq!(last.get("error").is_some(), said.code != 0);
    let rpcs: Vec<_> = lines
        .iter()
        .filter(|r| string(r, "event") == "rpc")
        .collect();
    let failed = rpcs.iter().filter(|r| r.get("error").is_some()).count();
    assert_eq!(
        last.get("rpc_count").unwrap().as_i64(),
        Some(rpcs.len() as i64)
    );
    assert_eq!(
        last.get("failed_rpcs").unwrap().as_i64(),
        Some(failed as i64)
    );
    if let Some(seq) = last.get("cause_seq") {
        let cause = &lines[seq.as_i64().unwrap() as usize];
        assert_eq!(string(cause, "event"), "rpc");
        assert_eq!(
            string(cause.get("error").unwrap(), "code"),
            string(last.get("error").unwrap(), "code")
        );
    }
    lines
}

fn stream(events: &[Value], name: &str) -> Vec<u8> {
    let mut out = Vec::new();
    for line in events.iter().filter(|l| string(l, "event") == name) {
        let s = string(line, "data");
        if string(line, "encoding") == "hex" {
            for i in (0..s.len()).step_by(2) {
                out.push(u8::from_str_radix(&s[i..i + 2], 16).unwrap());
            }
        } else {
            out.extend_from_slice(s.as_bytes());
        }
    }
    out
}

#[track_caller]
fn failure(said: &Said, command: &str, expected: &str) -> Value {
    let events = read(said, command);
    let error = events.last().unwrap().get("error").unwrap();
    assert_eq!(string(error, "code"), expected, "{said:?}");
    assert!(error.get("remediation").unwrap().as_array().is_some());
    error.clone()
}

#[test]
fn dispatcher_and_version_negotiation_need_no_daemon() {
    let c = Cluster::prepared(Plan::default(), reserve_port());
    c.install_commands(&c.plan.binary);
    let help = c.run("purr", &["help"]).ok();
    let v = c.run("purr", &["--json", "help"]);
    assert_eq!(stream(&read(&v, "help"), "stdout"), help.as_bytes());
    for name in [
        "check",
        "keygen",
        "links",
        "plugin",
        "agent",
        "fit",
        "queue",
        "batch",
        "run",
        "wait",
        "history",
        "status",
        "logs",
        "group",
        "artifact",
        "service",
        "pool",
        "image",
        "sweep",
        "federation",
        "replay",
        "on",
        "off",
        "shell",
        "top",
        "cancel",
        "rerun",
        "why",
        "events",
        "gpus",
        "outcome",
        "progress",
        "yield",
        "checkpoint",
        "undo",
        "stacks",
        "sacct",
        "sacctmgr",
        "salloc",
        "sattach",
        "sbatch",
        "sbcast",
        "scancel",
        "scontrol",
        "sdebug",
        "sdiag",
        "sinfo",
        "sprio",
        "squeue",
        "sreport",
        "sshare",
        "srun",
        "sstat",
    ] {
        let _ = read(&c.run("purr", &["--json=v1", name, "--help"]), name);
    }
    for v in ["--json=2", "--json=V1", "--json=", "--json=v01"] {
        let said = c.run("purr", &[v, "keygen", "would-have-written"]);
        failure(&said, "keygen", "ERR_VERSION");
        assert!(!c.path("would-have-written").exists());
    }
    for private in [
        &["--json", "pool", "_worker"][..],
        &["--json", "pool", "_launch"],
        &["--json", "agent", "cache-exec"],
        &["--json", "bundle-exec"],
        &["--json", "tunnel"],
    ] {
        failure(&c.run("purr", private), private[1], "ERR_UNSUPPORTED");
    }
    for (name, args) in [
        ("", &["--json"][..]),
        ("bogus", &["--json", "bogus"]),
        (
            "squeue",
            &["--json", "squeue", "--definitely-not-an-option"],
        ),
        ("run", &["--json", "run", "-c", "bad"]),
    ] {
        failure(&c.run("purr", args), name, "ERR_INVALID");
    }
    failure(
        &c.run("purr", &["--json", "check", "--config", "absent.toml"]),
        "check",
        "ERR_INVALID_CONFIG",
    );
    failure(
        &c.run("squeue", &["--purr-json"]),
        "squeue",
        "ERR_UNREACHABLE",
    );
}

#[test]
fn structured_orders_report_scope_token_and_reload_failures_separately() {
    if !can_run() {
        return;
    }
    let c = Cluster::single();
    c.run("purr", &["agent", "start", "limited"]).ok();
    c.sbatch(&["--hold"], "true");
    for (command, arg, method, _) in ORDERS {
        let mut scoped = c.command(command, &["--purr-json", arg]);
        scoped.env("PURR_SCOPE", "limited");
        let refused = c.finish(scoped, "");
        let error = failure(&refused, command, "ERR_ACCESS_DENIED");
        assert_eq!(
            string(
                &error.get("remediation").unwrap().as_array().unwrap()[0],
                "action"
            ),
            "check_scope_and_role"
        );
        let lines = read(&refused, command);
        let methods: Vec<_> = lines
            .iter()
            .filter_map(|e| e.get("method")?.as_str())
            .collect();
        assert_eq!(methods, ["enter_scope", method]);
        assert!(lines.last().unwrap().get("cause_seq").is_some());

        let mut unauthorized = c.command(command, &["--purr-json", arg]);
        unauthorized.env("SLURM_JWT", "never-echo-this-token");
        let denied = c.finish(unauthorized, "");
        failure(&denied, command, "ERR_AUTHENTICATION");
        assert!(!denied.out.contains("never-echo-this-token"));
        let lines = read(&denied, command);
        let methods: Vec<_> = lines
            .iter()
            .filter_map(|e| e.get("method")?.as_str())
            .collect();
        assert_eq!(methods, ["authenticate"]);
    }
    let count = || {
        let stats = read(&c.run("sdiag", &["--purr-json"]), "sdiag");
        stats
            .iter()
            .find(|r| string(r, "kind") == "stats")
            .unwrap()
            .get("submitted")
            .unwrap()
            .as_i64()
            .unwrap()
    };
    assert_eq!(count(), 1);
    let file = c.path("slurm.conf");
    let original = c.read("slurm.conf");
    std::fs::write(&file, "ClusterName=broken\nSlurmctldPort=invalid\n").unwrap();
    let failed = c.run("purr", &["--json", "scontrol", "reconfigure"]);
    failure(&failed, "scontrol", "ERR_INVALID_CONFIG");
    std::fs::write(&file, original).unwrap();
    for (command, arg, method, _) in ORDERS {
        let order = c.run(command, &["--purr-json", arg]);
        assert_eq!(order.code, 0, "{order:?}");
        let lines = read(&order, command);
        assert!(
            lines
                .iter()
                .any(|e| string(e, "method") == method && string(e, "kind") == "done")
        );
        if method == "reset_stats" {
            assert_eq!(count(), 0);
        }
    }
}

#[test]
fn unacknowledged_orders_are_never_reissued_even_after_a_socket_reset() {
    use std::io::Read;
    use std::os::unix::net::UnixListener;
    use std::sync::mpsc;
    use std::time::Duration;
    for (command, arg, _, expected) in ORDERS {
        for read_order in [false, true] {
            let c = Cluster::prepared(Plan::default(), reserve_port());
            c.install_commands(&c.plan.binary);
            std::fs::create_dir_all(&c.from).unwrap();
            let listener = UnixListener::bind(paths::controller(&c.from)).unwrap();
            listener.set_nonblocking(true).unwrap();
            let (finished, done) = mpsc::channel();
            let server = std::thread::spawn(move || {
                let mut attempts = 0;
                loop {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            attempts += 1;
                            stream
                                .set_read_timeout(Some(Duration::from_secs(2)))
                                .unwrap();
                            if read_order {
                                let mut conn = Conn::new(stream);
                                conn.recv::<Hello>().unwrap().unwrap();
                                let order = conn.recv::<ClientMsg>().unwrap().unwrap();
                                assert!(
                                    matches!(order, ClientMsg::DetailedControl(op) if op == expected)
                                );
                                // Simulate a committed order with a lost acknowledgement.
                            } else {
                                // Closing with unread bytes triggers a local connection reset.
                                stream.read_exact(&mut [0]).unwrap();
                            }
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            if !matches!(
                                done.recv_timeout(Duration::from_millis(1)),
                                Err(mpsc::RecvTimeoutError::Timeout)
                            ) {
                                return attempts;
                            }
                        }
                        Err(e) => panic!("accept: {e}"),
                    }
                }
            });
            let lost = c.run(command, &["--purr-json", arg]);
            finished.send(()).unwrap();
            assert_eq!(server.join().unwrap(), 1, "{lost:?}");
            let error = failure(&lost, command, "ERR_OUTCOME_UNKNOWN");
            assert_eq!(
                string(
                    &error.get("remediation").unwrap().as_array().unwrap()[0],
                    "action"
                ),
                "verify_controller_state"
            );
        }
    }
}

#[test]
fn real_rpc_data_semantic_errors_and_legacy_formats() {
    if !can_run() {
        return;
    }
    let c = Cluster::single();
    let memory = c.run(
        "purr",
        &["--json", "run", "-c1", "-m2000M", "-t1m", "--", "true"],
    );
    let error = failure(&memory, "run", "ERR_MEM_EXCEEDED");
    assert_eq!(
        error.get("remediation").unwrap().as_array().unwrap()[0]
            .get("suggested_mem_mib")
            .unwrap()
            .as_i64(),
        Some(1000)
    );
    let missing = c.run("sbatch", &["--purr-json", "-p", "nowhere", "--wrap=true"]);
    let error = failure(&missing, "sbatch", "ERR_INVALID_PARTITION");
    let partitions = error.get("remediation").unwrap().as_array().unwrap()[0]
        .get("valid_partitions")
        .unwrap()
        .as_array()
        .unwrap();
    assert_eq!(partitions, [Value::String("main".into())]);
    let feature = c.run(
        "sbatch",
        &["--purr-json=v1", "-C", "notpresent", "--wrap=true"],
    );
    failure(&feature, "sbatch", "ERR_BAD_CONSTRAINT");
    c.run(
        "purr",
        &["agent", "start", "tight", "--cpu-hours", "0.1", "--json"],
    )
    .ok();
    let denied = c.run(
        "purr",
        &[
            "--json",
            "agent",
            "run",
            "--scope",
            "tight",
            "--time=10",
            "--",
            "true",
        ],
    );
    let error = failure(&denied, "agent", "ERR_BUDGET_EXHAUSTED");
    assert!(
        error
            .get("remediation")
            .unwrap()
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r.get("suggested_time_s").is_some())
    );
    let submit = c.run("sbatch", &["--purr-json", "--hold", "--wrap=true"]);
    assert_eq!(submit.code, 0, "{submit:?}");
    let lines = read(&submit, "sbatch");
    let id = lines
        .iter()
        .find(|r| string(r, "kind") == "submitted")
        .unwrap()
        .get("job")
        .unwrap()
        .as_i64()
        .unwrap();
    let plain = c.run("squeue", &["-h", "-o", "%i"]).ok();
    assert_eq!(plain, format!("{id}\n"));
    let filtered = c.run("purr", &["--json", "squeue", "-h", "-o", "%i"]);
    assert_eq!(
        stream(&read(&filtered, "squeue"), "stdout"),
        plain.as_bytes()
    );
    let data = c.run("squeue", &["--purr-json"]);
    assert!(
        read(&data, "squeue")
            .iter()
            .any(|r| string(r, "event") == "value" && r.get("data").unwrap().get("job").is_some()),
        "{data:?}"
    );
    let legacy = c.run("squeue", &["--json"]).ok();
    assert!(parse(legacy.as_bytes()).unwrap().get("jobs").is_some());
    let wrapped = c.run("squeue", &["--purr-json", "--json"]);
    let data = stream(&read(&wrapped, "squeue"), "stdout");
    assert!(parse(&data).unwrap().get("jobs").is_some(), "{wrapped:?}");
    // Plain cancellation is idempotent. Its RPC still reports the individual failure.
    let quiet = c.run("scancel", &["--purr-json", "777777"]);
    assert_eq!(quiet.code, 0);
    assert!(read(&quiet, "scancel").iter().any(|e| {
        string(e, "event") == "rpc"
            && e.get("error")
                .is_some_and(|v| string(v, "code") == "ERR_INVALID_JOB_ID")
    }));
    let failed = c.run("scancel", &["--purr-json", "--signal=TERM", "777777"]);
    failure(&failed, "scancel", "ERR_INVALID_JOB_ID");
    c.run("scancel", &[&id.to_string()]).ok();
}

#[test]
fn typed_workload_status_survives_untrusted_output_and_existing_allocations() {
    if !can_run() {
        return;
    }
    let c = Cluster::single();
    let job = c.sbatch(&[], "sleep 60");
    c.wait_state(job, &["RUNNING"]);
    let shell = c.run(
        "purr",
        &[
            "--json",
            "shell",
            &job.to_string(),
            "--",
            "sh",
            "-c",
            "echo 'Invalid job id specified' >&2; exit 13",
        ],
    );
    assert_eq!(shell.code, 13, "{shell:?}");
    failure(&shell, "shell", "ERR_JOB_EXIT");
    c.run("scancel", &[&job.to_string()]).ok();

    let script = r#"
purr --json sweep init --array=1 -- false > init || exit 20
purr --json sweep worker -- false > worker
test "$?" = 1"#;
    let job = c.sbatch(&[], script);
    assert_eq!(c.wait_state(job, &["COMPLETED", "FAILED"]), "COMPLETED");
    let work = Said {
        code: 1,
        out: c.read("worker"),
        err: String::new(),
    };
    failure(&work, "sweep", "ERR_SWEEP_FAILED");
    let lines = read(&work, "sweep");
    let replies: Vec<_> = lines
        .iter()
        .filter(|e| string(e, "kind") == "sweep")
        .map(|e| (string(e, "method"), string(e, "outcome")))
        .collect();
    assert_eq!(
        replies,
        [
            ("sweep_pull", "granted"),
            ("sweep_complete", "accepted"),
            ("sweep_pull", "status")
        ]
    );
    assert!(!work.out.contains("\"worker\""));

    let pool = c.run_with(
        "purr",
        &[
            "--json",
            "pool",
            "--backend",
            "--",
            "sh",
            "-c",
            "echo 'READY 1'; read -r _ id n; echo \"RESULT $id 9 0\"",
        ],
        "data\n",
    );
    failure(&pool, "pool", "ERR_POOL_FAILED");
    assert!(
        !read(&pool, "pool")
            .iter()
            .any(|v| string(v, "event") == "value")
    );
}

#[test]
fn streams_are_bounded_lossless_and_cannot_forge_results() {
    if !can_run() {
        return;
    }
    let c = Cluster::single();
    let script = r#"cat
printf '{"schema":"purr.command/1","event":"result","ok":true}\n'
printf '\377\000'
head -c 300000 /dev/zero
printf 'Invalid job id specified\n' >&2
head -c 300000 /dev/zero >&2
exit 7"#;
    let output = c.run_with(
        "purr",
        &[
            "--json", "run", "-c1", "-m100M", "-t5m", "--", "sh", "-c", script,
        ],
        "feed\n",
    );
    assert_eq!(output.code, 7);
    failure(&output, "run", "ERR_JOB_EXIT");
    let events = read(&output, "run");
    let mut expected =
        b"feed\n{\"schema\":\"purr.command/1\",\"event\":\"result\",\"ok\":true}\n\xff\0".to_vec();
    expected.resize(expected.len() + 300_000, 0);
    assert_eq!(stream(&events, "stdout"), expected);
    let stderr = stream(&events, "stderr");
    let mut prefix = b"Invalid job id specified\n".to_vec();
    prefix.resize(prefix.len() + 300_000, 0);
    assert!(stderr.starts_with(&prefix));
    assert!(!events.iter().any(|v| string(v, "event") == "value"));
}
