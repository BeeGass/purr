//! `purr events --otlp`, with a collector that keeps what it is sent.

use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};

use crate::harness::{Cluster, Plan, can_run};

/// The requests taken, each as its first line and body.
type Taken = Arc<Mutex<Vec<(String, String)>>>;

/// A collector on a port of its own, for as long as the test runs.
fn collector() -> (String, Taken) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let taken = Taken::default();
    let into = Arc::clone(&taken);
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut reader = BufReader::new(stream);
            let (mut first, mut length) = (String::new(), 0);
            reader.read_line(&mut first).unwrap();
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if let Some(n) = line.strip_prefix("Content-Length: ") {
                    length = n.trim().parse().unwrap();
                }
                if line == "\r\n" || line.is_empty() {
                    break;
                }
            }
            let mut body = vec![0; length];
            reader.read_exact(&mut body).unwrap();
            let body = String::from_utf8(body).unwrap();
            into.lock().unwrap().push((first.trim().to_owned(), body));
            let answer = b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n";
            reader.get_mut().write_all(answer).unwrap();
        }
    });
    (url, taken)
}

fn has(taken: &Taken, path: &str, part: &str) -> bool {
    let request = format!("POST {path} HTTP/1.1");
    let taken = taken.lock().unwrap();
    taken
        .iter()
        .any(|(first, body)| *first == request && body.contains(part))
}

#[test]
fn traced_attempt_connects_the_task_history_and_collector_without_raw_inputs() {
    if !can_run() {
        return;
    }
    let c = Cluster::new(Plan {
        nodes: vec![2],
        own: "TracePhases=yes\n".into(),
        conf: "PrologSlurmctld=/bin/true\nProlog=/bin/true\nEpilog=/bin/true\n".into(),
        ..Plan::default()
    });
    let job = c.sbatch(
        &[
            "-J",
            "private-name",
            "--label=team=private-team",
            "--label=commit=0123456789abcdef0123456789abcdef01234567",
        ],
        "echo \"$TRACEPARENT\" > trace-parent\necho private-content",
    );
    c.wait_state(job, &["COMPLETED"]);
    let parent = c.read("trace-parent");
    let fields: Vec<_> = parent.trim().split('-').collect();
    let ["00", trace, span, "01"] = fields[..] else {
        panic!("invalid context {parent:?}")
    };
    assert_eq!(trace.len(), 32);
    assert_eq!(span.len(), 16);
    let history = c.run("sacct", &["--json", "-j", &job.to_string()]).ok();
    assert!(
        history.contains("phase_trace") && history.contains(trace) && history.contains(span),
        "{history}"
    );
    let (url, taken) = collector();
    c.run("purr", &["events", "--otlp", &url]).ok();
    for token in [
        "controller.submit",
        "controller.schedule",
        "controller.prolog",
        "node.setup",
        "node.prolog",
        "step.launch",
        "step.execute",
        "node.epilog",
        "purr.provenance.script_sha256",
        "purr.provenance.git_commit",
        "0123456789abcdef0123456789abcdef01234567",
    ] {
        assert!(
            has(&taken, "/v1/traces", token),
            "{token}: {:?}",
            taken.lock().unwrap()
        );
    }
    for token in [
        "purr.phase.count",
        "purr.phase.duration_us",
        "controller.schedule",
        "step.execute",
    ] {
        assert!(has(&taken, "/v1/metrics", token), "{token}");
    }
    for (request, body) in taken.lock().unwrap().iter() {
        assert!(!body.contains("private-"), "freeform fields in {request}");
        let doc = purr_plugin::Value::parse(body).unwrap();
        if !request.starts_with("POST /v1/traces ") {
            continue;
        }
        let resource = &doc.get("resourceSpans").unwrap().as_array().unwrap()[0];
        let scope = &resource.get("scopeSpans").unwrap().as_array().unwrap()[0];
        let spans = scope.get("spans").unwrap().as_array().unwrap();
        let mut ids = std::collections::BTreeSet::new();
        for (i, s) in spans.iter().enumerate() {
            assert_eq!(s.get("traceId").unwrap().as_str(), Some(trace));
            let id = s.get("spanId").unwrap().as_str().unwrap();
            assert_ne!(id, "0000000000000000");
            assert!(ids.insert(id));
            if i == 0 {
                assert_eq!(id, span);
            } else {
                assert_eq!(s.get("parentSpanId").unwrap().as_str(), Some(span));
            }
        }
    }
}

#[test]
fn jobs_are_exported_as_traces_and_metrics() {
    if !can_run() {
        return;
    }
    let c = Cluster::single();
    let job = c.sbatch(&["-J", "traced", "--label=team=ml"], "exit 3");
    c.wait_state(job, &["FAILED"]);
    let (url, taken) = collector();
    // Once, with what is known.
    let said = c.run("purr", &["events", "--otlp", &url]);
    assert_eq!((said.code, said.out.as_str()), (0, ""), "{said:?}");
    for part in [
        "\"name\":\"job traced\"",
        "\"name\":\"waiting\"",
        "\"name\":\"running\"",
        "\"purr.label.team\",\"value\":{\"stringValue\":\"ml\"}",
        "\"purr.job.state\",\"value\":{\"stringValue\":\"FAILED\"}",
        "\"purr.job.exit_code\",\"value\":{\"intValue\":\"3\"}",
    ] {
        assert!(
            has(&taken, "/v1/traces", part),
            "{part}: {:?}",
            taken.lock().unwrap()
        );
    }
    assert!(has(&taken, "/v1/metrics", "\"purr.jobs.submitted\""));

    // Followed, a job is sent once it is over.
    let (url, taken) = collector();
    let mut command = c.command("purr", &["events", "--follow", "--otlp", &url]);
    let mut follower = command.spawn().unwrap();
    c.wait("the follower follows", |_| {
        has(&taken, "/v1/metrics", "purr.cpus.total")
    });
    let job = c.sbatch(&["-J", "later"], "sleep 1");
    c.wait("the trace of the job arrives", |_| {
        has(&taken, "/v1/traces", "\"name\":\"job later\"")
    });
    assert_eq!(c.sacct(job, "State"), "COMPLETED");
    follower.kill().unwrap();
    follower.wait().unwrap();
}
