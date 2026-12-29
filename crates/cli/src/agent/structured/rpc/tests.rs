//! Exercise the actual JSON writer. An optional compiled Lean model checks
//! all combinations of failure sources, including matching and distinct codes.

use std::io::{Read, Seek, Write};
use std::process::{Command, Stdio};
use std::sync::Mutex;

use purr_core::artifact::Artifact;
use purr_core::federation::{Dispatch, Route};
use purr_core::ids::{JobId, Run};
use purr_core::msg::ErrorCode;
use purr_core::scope::Cost;
use purr_core::time::{Span, Time};
use purr_core::view::Bundle;
use purr_net::json::{Value, parse};

use super::super::Session;
use super::*;

fn project(sink: &mut Sink, method: &'static str, msg: ServerMsg) -> Value {
    let line = Json::compact(|j| record(j, sink, method, &msg));
    sink.next += 1;
    assert!(!line.contains("SECRET"), "{line}");
    parse(line.as_bytes()).unwrap()
}

fn terminal(sink: Sink, status: i32) -> Value {
    let mut file = sink.output.try_clone().unwrap();
    let session = Session {
        command: "scontrol".into(),
        records: true,
        sink: Mutex::new(sink),
    };
    assert_eq!(session.finish(status), status);
    file.rewind().unwrap();
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).unwrap();
    parse(&bytes).unwrap()
}

#[test]
fn private_payloads_are_absent_even_in_nested_messages() {
    let mut sink = Sink::new(tempfile::tempfile().unwrap());
    let ticket = sweep::Ticket {
        task: 7,
        generation: 2,
        worker: [234; 16],
        sequence: 11,
    };
    let route = Route {
        federation: "SECRET".into(),
        home: "SECRET".into(),
        owner: "SECRET".into(),
        key: "SECRET".into(),
        site: "SECRET".into(),
        digest: [234; 32],
        dataset: Some("SECRET".into()),
        fabric: None,
        staged: false,
    };
    let receipt = Artifact {
        run: Run {
            job: JobId(5),
            attempt: 4,
        },
        name: "SECRET".into(),
        blob: purr_core::ids::BlobId([234; 16]),
        sha256: "a".repeat(64),
        bytes: 6,
        rows: 1,
    };
    let bundle = Bundle {
        script: Some(b"SECRET".to_vec()),
        env: b"PASSWORD=SECRET\0".to_vec(),
    };
    let outcome = purr_core::acct::Outcome {
        names: vec!["SECRET".into()],
        notes: vec!["SECRET".into()],
        ..Default::default()
    };
    for (method, msg, keys) in [
        ("mint_token", ServerMsg::Token("SECRET".into()), &[][..]),
        ("submit", ServerMsg::Note("SECRET".into()), &[]),
        (
            "export_config",
            ServerMsg::Answer(Answer::ConfigFile("SECRET".into(), true, "SECRET".into())),
            &["syntax"],
        ),
        (
            "bundle",
            ServerMsg::Answer(Answer::Bundle(Box::new(bundle))),
            &["has_script"],
        ),
        (
            "script",
            ServerMsg::Answer(Answer::Script(Some(b"SECRET".to_vec()))),
            &["has_script"],
        ),
        (
            "reconfigure",
            ServerMsg::Done(Err("SECRET".into())),
            &["error"],
        ),
        (
            "sweep_pull",
            ServerMsg::Reply(Reply::Sweep(sweep::Answer::Granted(ticket, Span(87)))),
            &["task", "generation", "sequence", "outcome", "remaining_ms"],
        ),
        (
            "federation_permit",
            ServerMsg::Reply(Reply::Dispatch(Box::new(Dispatch {
                route,
                cancel: true,
                until: Time(20),
                seal: [234; 32],
            }))),
            &["cancel", "until_ms"],
        ),
        (
            "fetch",
            ServerMsg::Reply(Reply::Artifact(Box::new(receipt), Some(b"SECRET".to_vec()))),
            &["job", "attempt", "bytes", "rows", "sha256"],
        ),
        (
            "account_preview",
            ServerMsg::Reply(Reply::Accounted(Ok(outcome))),
            &["names", "notes", "associations", "orphans"],
        ),
    ] {
        let result = project(&mut sink, method, msg);
        let object = result.as_object().unwrap();
        assert_eq!(object.len(), keys.len() + 4, "{result:?}");
        for key in keys {
            assert!(result.get(key).is_some(), "missing {key} in {result:?}");
        }
    }
}

#[test]
fn projection_distinguishes_gpu_and_cpu_budgets_wait_and_expiry() {
    let mut sink = Sink::new(tempfile::tempfile().unwrap());
    let estimate = Reply::Estimate {
        start: Time(8),
        partition: "main".into(),
        nodes: vec!["n".into()],
        cpus: 4,
        cost: Cost {
            cpu: Span(14),
            gpu: Span(15),
        },
        left: (Some(Span(17)), Some(Span(18))),
        credits: None,
    };
    let v = project(&mut sink, "test_submit", ServerMsg::Reply(estimate));
    for (k, n) in [
        ("cpu_ms", 14),
        ("gpu_ms", 15),
        ("remaining_gpu_ms", 17),
        ("remaining_cpu_ms", 18),
    ] {
        assert_eq!(v.get(k).unwrap().as_i64(), Some(n));
    }
    let wait = project(
        &mut sink,
        "sweep_pull",
        ServerMsg::Reply(Reply::Sweep(sweep::Answer::Wait(Span(75)))),
    );
    assert_eq!(wait.get("retry_after_ms").unwrap().as_i64(), Some(75));
    assert!(wait.get("error").is_none());
    let stale = project(
        &mut sink,
        "sweep_complete",
        ServerMsg::Reply(Reply::Sweep(sweep::Answer::Stale)),
    );
    let error = stale.get("error").unwrap();
    assert_eq!(error.get("code").unwrap().as_str(), Some("ERR_STALE_LEASE"));
    let actions = error.get("remediation").unwrap().as_array().unwrap();
    assert_eq!(
        actions[0].get("action").unwrap().as_str(),
        Some("discard_stale_result")
    );
    assert_eq!(sink.failed_rpcs, 1);
}

#[test]
fn query_success_preserves_refusal_but_admission_supersedes_it() {
    for admitted in [false, true] {
        let mut sink = Sink::new(tempfile::tempfile().unwrap());
        let refused = ApiError::from(ErrorCode::Rate).or(Remedy::Later(Span(1001)));
        project(
            &mut sink,
            "submit",
            ServerMsg::Reply(Reply::Refused(refused)),
        );
        project(
            &mut sink,
            "accounting",
            ServerMsg::Answer(Answer::Accounting(false)),
        );
        project(&mut sink, "submit", ServerMsg::Note("SECRET".into()));
        if admitted {
            let submitted = Reply::Submitted {
                job: JobId(2),
                tasks: 0,
                known: false,
            };
            project(&mut sink, "submit", ServerMsg::Reply(submitted));
        }
        let line = terminal(sink, 1);
        let error = line.get("error").unwrap();
        if admitted {
            assert!(line.get("cause_seq").is_none());
            assert_ne!(error.get("reason").unwrap().as_str(), Some("RATE_LIMITED"));
        } else {
            assert_eq!(line.get("cause_seq").unwrap().as_i64(), Some(0));
            assert_eq!(error.get("reason").unwrap().as_str(), Some("RATE_LIMITED"));
            let actions = error.get("remediation").unwrap().as_array().unwrap();
            assert_eq!(actions[0].get("retry_after_s").unwrap().as_i64(), Some(2));
        }
    }
}

#[test]
fn unrelated_diagnostics_do_not_inherit_another_requests_advice() {
    let mut sink = Sink::new(tempfile::tempfile().unwrap());
    let error = ApiError::new(ErrorCode::Rate, "first operation").or(Remedy::Later(Span(2000)));
    project(&mut sink, "submit", ServerMsg::Reply(Reply::Refused(error)));
    sink.failure = Some(Error::refused(
        &ApiError::new(ErrorCode::Rate, "another operation"),
        None,
    ));
    let result = terminal(sink, 1);
    assert!(result.get("cause_seq").is_none());
    let remedies = result.get("error").unwrap().get("remediation").unwrap();
    assert_eq!(remedies.as_array().unwrap().len(), 0);
}

#[test]
fn terminal_precedence_and_links_match_the_lean_model() {
    use std::fmt::Write as _;
    let mut requests = String::new();
    let mut expected = String::new();
    let codes = ["-", "ACCESS_DENIED", "MEMORY"];
    let word = |n: usize| if n == 0 { "-".into() } else { n.to_string() };
    for status in [0, 1] {
        for direct in 0..3 {
            for ended in 0..3 {
                for rpc in 0..3 {
                    let mut sink = Sink::new(tempfile::tempfile().unwrap());
                    let error = |i| Error::new(codes[i], "test");
                    sink.failure = (direct != 0).then(|| error(direct));
                    sink.ended = (ended != 0).then(|| error(ended));
                    sink.last_failure = (rpc != 0).then(|| RpcFailure {
                        seq: 1,
                        error: error(rpc),
                        refusal: None,
                    });
                    let actual = terminal(sink, status);
                    let reason = actual
                        .get("error")
                        .and_then(|e| e.get("reason"))
                        .and_then(Value::as_str);
                    let selected = codes
                        .iter()
                        .position(|&s| Some(s) == reason)
                        .unwrap_or_default();
                    let linked = actual.get("cause_seq").is_some();
                    let ok = status == 0;
                    assert_eq!(actual.get("error").is_none(), ok);
                    let first = [direct, ended, rpc]
                        .into_iter()
                        .find(|&n| n != 0)
                        .unwrap_or_default();
                    assert_eq!(selected, if ok { 0 } else { first });
                    assert_eq!(linked, !ok && rpc != 0 && ended == 0 && first == rpc);
                    writeln!(
                        requests,
                        "result {} {} {} {}",
                        u8::from(ok),
                        word(direct),
                        word(ended),
                        word(rpc)
                    )
                    .unwrap();
                    writeln!(expected, "{} {}", word(selected), u8::from(linked)).unwrap();
                }
            }
        }
    }
    if let Some(program) = std::env::var_os("PURR_CONFORM") {
        let mut process = Command::new(program)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        process
            .stdin
            .take()
            .unwrap()
            .write_all(requests.as_bytes())
            .unwrap();
        let output = process.wait_with_output().unwrap();
        assert!(output.status.success());
        assert_eq!(String::from_utf8(output.stdout).unwrap(), expected);
    }
}
