use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::TcpListener;
use std::sync::Arc;

use purr_core::bits::BitSet;
use purr_core::ids::NodeIdx;
use purr_core::job::{Alloc, Exit, JobState, NodeAlloc, Reason, Step, StepId, Usage};
use purr_core::time::Time;
use purr_core::view::Names;

use super::http::Collector;
use super::trace::{self, Seen};
use crate::facts::fixture::{NOW, job};

/// A collector that takes one request and answers it with `status`.
fn collector(status: &'static str) -> (String, std::thread::JoinHandle<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/otlp/", listener.local_addr().unwrap());
    let took = std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(stream);
        let mut request = String::new();
        let mut length = 0;
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            if let Some(n) = line.strip_prefix("Content-Length: ") {
                length = n.trim().parse().unwrap();
            }
            request.push_str(&line);
            if line == "\r\n" {
                break;
            }
        }
        let mut body = vec![0; length];
        reader.read_exact(&mut body).unwrap();
        request.push_str(&String::from_utf8(body).unwrap());
        let answer = format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\n\r\n");
        reader.get_mut().write_all(answer.as_bytes()).unwrap();
        request
    });
    (url, took)
}

#[test]
fn a_document_is_posted_with_the_headers_asked_for() {
    let (url, took) = collector("200 OK");
    let collector = Collector::new(&url, "x-key=a%20b, team = ml").unwrap();
    collector.post("/v1/traces", "{}\n").unwrap();
    let request = took.join().unwrap();
    assert!(
        request.starts_with("POST /otlp/v1/traces HTTP/1.1\r\n"),
        "{request}"
    );
    for header in [
        "Content-Type: application/json\r\n",
        "Content-Length: 3\r\n",
        "x-key: a b\r\n",
        "team: ml\r\n",
    ] {
        assert!(request.contains(header), "{header:?} in {request}");
    }
    assert!(request.ends_with("\r\n\r\n{}\n"));
}

#[test]
fn a_collector_that_refuses_or_is_not_there_is_an_error() {
    let (url, took) = collector("503 Service Unavailable");
    let why = Collector::new(&url, "")
        .unwrap()
        .post("/v1/metrics", "{}")
        .unwrap_err();
    assert!(why.contains("503"), "{why}");
    took.join().unwrap();
    // Its port is free again, so nobody answers there.
    let why = Collector::new(&url, "")
        .unwrap()
        .post("/v1/metrics", "{}")
        .unwrap_err();
    assert!(why.contains("127.0.0.1"), "{why}");
}

#[test]
fn urls_are_those_of_plain_http() {
    let read = |url| Collector::new(url, "").map(|c| format!("{c:?}"));
    for (url, part) in [
        ("http://host", "host:4318"),
        ("http://host:99/x/", "host:99\", base: \"/x\""),
        ("http://[::1]", "[::1]:4318"),
        ("http://[::1]:5", "[::1]:5\""),
    ] {
        let read = read(url).unwrap();
        assert!(read.contains(part), "{url}: {read}");
    }
    for wrong in [
        "https://host",
        "host:4318",
        "http://",
        "http://h:x",
        "http://a b",
    ] {
        assert!(read(wrong).is_err(), "{wrong}");
    }
    assert!(Collector::new("http://h", "bad name=1").is_err());
    assert!(Collector::new("http://h", "a=%0d%0aX: y").is_err());
}

#[test]
fn measured_spans_preserve_precision_and_only_export_bounded_evidence() {
    use super::metrics::{self, Counters};
    use purr_core::job::Machine;
    use purr_core::trace::{Interval, Kind, Toolkits, Trace};
    use purr_core::view::ClusterView;

    let mut done = job(3, JobState::Completed);
    let spec = Arc::make_mut(&mut done.spec);
    spec.name = "secret-name".into();
    spec.argv = vec!["secret-command".into(), "secret-argument".into()];
    spec.scope = Some("secret-parent/secret-leaf".into());
    spec.labels = vec![
        ("secret-key".into(), "secret-value".into()),
        ("commit".into(), "secret-revision".into()),
        ("purr.inputs.v1".into(), "secret-input-path".into()),
        ("purr.branch.v1".into(), "a".repeat(64)),
        ("purr.program.v1".into(), "b".repeat(64)),
    ];
    done.machines.push(Arc::new(Machine {
        cpu: "Processor".into(),
        kernel: "Linux 6".into(),
        gpus: vec!["GPU 42".into()],
        driver: "1.2".into(),
    }));
    done.usage.gpu_mhz = 2010;
    done.usage.gpu_slowed_us = 100;
    let fence = Interval {
        kind: Kind::Fence,
        rank: Some(2),
        step: Some(StepId::Num(5)),
        at: Time(12_345),
        us: 432,
        ok: false,
    };
    done.trace = Some(Box::new(Trace {
        intervals: vec![fence, fence],
        tools: std::collections::BTreeMap::from([(
            2,
            Toolkits {
                cuda: Some([12, 8, 0]),
                rocm: None,
            },
        )]),
        script_sha256: Some([0xa5; 32]),
        omitted: 5,
        devices: Vec::new(),
    }));
    let make = || {
        trace::document("lab", |j| {
            trace::spans(
                j,
                "lab",
                &done,
                &Names::default(),
                "secret-username",
                Seen::default(),
                Time(50_000),
            );
        })
    };
    let body = make();
    assert_eq!(body, make());
    assert!(!body.contains("secret-"), "{body}");
    for key in [
        "argv_sha256",
        "parent_scope_sha256",
        "program_sha256",
        "branch_sha256",
        "scope_sha256",
        "a5a5a5a5a5",
        "machine.0.sha256",
        "rank.2.cuda",
        "12.8.0",
        "GPU 42",
        "gpu_mhz",
        "gpu_slowed_us",
        "purr.trace.omitted",
    ] {
        assert!(body.contains(key), "{key} in {body}");
    }
    let doc = purr_plugin::Value::parse(&body).unwrap();
    let resource = &doc.get("resourceSpans").unwrap().as_array().unwrap()[0];
    let scope = &resource.get("scopeSpans").unwrap().as_array().unwrap()[0];
    let spans = scope.get("spans").unwrap().as_array().unwrap();
    assert_eq!(spans.len(), 4);
    assert_ne!(spans[2].get("spanId"), spans[3].get("spanId"));
    for s in &spans[2..] {
        assert_eq!(s.get("name").unwrap().as_str(), Some("mpi.fence"));
        assert_eq!(s.get("parentSpanId"), spans[0].get("spanId"));
        assert_eq!(
            s.get("startTimeUnixNano").unwrap().as_str(),
            Some("12345000000")
        );
        assert_eq!(
            s.get("endTimeUnixNano").unwrap().as_str(),
            Some("12345432000")
        );
        assert_eq!(
            s.get("status").unwrap().get("code").unwrap().as_int(),
            Some(2)
        );
    }
    let mut c = Counters::default();
    c.record(done.trace.as_deref().unwrap());
    let metrics = metrics::document("lab", Time(1), Time(2), &c, &[], &ClusterView::default());
    purr_plugin::Value::parse(&metrics).unwrap();
    for attr in [
        "purr.phase.count",
        "purr.phase.duration_us",
        "purr.phase.omitted",
        "mpi.fence",
        "\"unit\":\"us\"",
        "\"asInt\":\"864\"",
        "\"asInt\":\"5\"",
    ] {
        assert!(metrics.contains(attr), "{attr} in {metrics}");
    }
    assert!(!metrics.contains("secret-"));
}

#[test]
fn a_job_is_a_trace_with_a_span_for_each_part_of_its_life() {
    let mut done = job(7, JobState::Timeout);
    let at = |s: i64| Time::from_secs(NOW + s);
    (done.submit, done.start, done.end) = (at(0), Some(at(10)), Some(at(100)));
    done.reason = Reason::TimeLimit;
    done.alloc = Some(Arc::new(Alloc {
        nodes: vec![NodeAlloc {
            node: NodeIdx(0),
            cpus: 4,
            mem_mb: 100,
            ..NodeAlloc::default()
        }],
        ..Alloc::default()
    }));
    done.active = BitSet::new();
    done.usage = Usage {
        user_us: 2_000_000,
        max_rss_kb: 3 << 10,
        ..Usage::default()
    };
    done.steps = vec![Step {
        id: StepId::Batch,
        name: "batch".into(),
        start: at(12),
        end: at(100),
        exit: Exit::default(),
        state: JobState::Timeout,
        tasks: 1,
        cpus: 4,
        nodes: 1,
        usage: Usage::default(),
    }];
    let names = Names {
        nodes: Arc::new(vec!["n1".into()]),
        partitions: Arc::new(vec!["main".into()]),
        ..Names::default()
    };
    let seen = Seen {
        waited_for: Some("Priority"),
        ending: Some((at(70), "done")),
    };
    let spans = |seen| {
        trace::document("lab", |j| {
            trace::spans(j, "lab", &done, &names, "alice", seen, at(200));
        })
    };
    let said = spans(seen);
    assert_eq!(said, spans(seen), "the same ids every time");
    let order = [
        "\"job train\"",
        "\"waiting\"",
        "\"starting\"",
        "\"running\"",
        "\"ending\"",
    ];
    let at_of = |name| {
        said.find(name)
            .unwrap_or_else(|| panic!("{name} in {said}"))
    };
    assert!(
        order.windows(2).all(|w| at_of(w[0]) < at_of(w[1])),
        "{said}"
    );
    let nanos = |s: i64| format!("{}000000000", NOW + s);
    for part in [
        "\"resourceSpans\"".to_owned(),
        "\"stringValue\":\"lab\"".into(),
        format!("\"startTimeUnixNano\":\"{}\"", nanos(70)),
        format!("\"endTimeUnixNano\":\"{}\"", nanos(100)),
        "\"code\":2,\"message\":\"TIMEOUT: TimeLimit\"".into(),
        "\"key\":\"purr.job.reason\",\"value\":{\"stringValue\":\"Priority\"}".into(),
        "\"key\":\"purr.used.cpu_seconds\",\"value\":{\"doubleValue\":2}".into(),
        "\"key\":\"purr.used.max_rss_mb\",\"value\":{\"intValue\":\"3\"}".into(),
        "\"key\":\"purr.nodes\",\"value\":{\"stringValue\":\"n1\"}".into(),
    ] {
        assert!(said.contains(&part), "{part} in {said}");
    }
    assert_eq!(said.matches("\"parentSpanId\"").count(), 4);
    // Without what the events told, there is no span of the ending.
    let said = spans(Seen::default());
    assert!(!said.contains("\"ending\""), "{said}");
    // One that never started has only waited.
    let mut never = job(8, JobState::Cancelled);
    (never.submit, never.end) = (at(0), Some(at(5)));
    let said = trace::document("lab", |j| {
        trace::spans(j, "lab", &never, &names, "alice", Seen::default(), at(9));
    });
    assert!(
        said.contains("\"waiting\"") && !said.contains("\"running\""),
        "{said}"
    );
    assert_eq!(said.matches("\"parentSpanId\"").count(), 1);
}
