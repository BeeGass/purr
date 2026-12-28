//! Post-policy comparisons and real admissions with a scripted private node.

#![allow(clippy::unwrap_used, clippy::panic)]
mod common;

use common::{Client, Cluster, Node, batch, hardware, until};
use purr_core::job::{JobState, NodeEnd, Usage};
use purr_core::msg::{Hardware, NodeMsg, Reply, Report};
use purr_core::sizing::{RECEIPT, REQUEST};
use purr_core::spec::{JobSpec, MemReq};
use purr_core::time::Span;
use purr_net::{ClientMsg, ServerMsg};
use std::time::Duration;

fn host() -> Hardware {
    let mut hw = hardware();
    hw.arch = "x86_64".into();
    hw.cpu = "test processor".into();
    hw.os = "test kernel".into();
    hw.enforcement.memory = true;
    hw
}

fn spec() -> JobSpec {
    let mut request = batch("same");
    request
        .labels
        .push((REQUEST.into(), "auto/1024/600".into()));
    request.partitions = vec!["main".into()];
    request.res.min_nodes = 1;
    request.res.max_nodes = Some(1);
    request.res.nodelist = vec!["n1".into()];
    request.res.mem = Some(MemReq::PerNode(1024));
    request.limit = Some(Span::from_mins(1));
    request
}

fn ask(
    client: &mut Client,
    spec: JobSpec,
    script: &[u8],
    env: &[u8],
    test: bool,
) -> (String, Reply) {
    client.send(&ClientMsg::Submit {
        spec: Box::new(spec),
        script: Some(script.to_vec()),
        env: env.to_vec(),
        test,
        strict: true,
    });
    let ServerMsg::Note(note) = client.recv() else {
        panic!("a sizing decision is reported")
    };
    (note, client.reply())
}

const SCRIPT: &[u8] = b"#!/bin/sh\ntrue\n";
const ENV: &[u8] = b"SCALE=1\0";

#[test]
fn measured_single_node_reduction_is_bounded_durable_and_blocked_after_oom() {
    let mut cluster = Cluster::start();
    let mut node = Node::register_as(&cluster.run_dir(), host(), vec![], vec![]);
    let mut client = cluster.client();
    for _ in 0..5 {
        let (note, reply) = ask(&mut client, spec(), SCRIPT, ENV, false);
        assert!(note.contains("unchanged"), "{note}");
        let Reply::Submitted { job, .. } = reply else {
            panic!("{reply:?}")
        };
        let info = node.launch().info;
        assert_eq!(info.run.job, job);
        assert_eq!(info.alloc.nodes[0].mem_mb, 1024);
        let run = info.run;
        std::thread::sleep(Duration::from_millis(1050));
        let usage = Usage {
            user_us: 500_000,
            max_rss_kb: 100 * 1024,
            mem_peak_kb: 200 * 1024,
            ..Usage::default()
        };
        let report = Report {
            run,
            usage,
            ..Report::default()
        };
        node.conn.send(&NodeMsg::Report(Box::new(report))).unwrap();
        until("usage recorded", || client.job(run.job).end);
    }
    drop(client);
    drop(node);
    cluster.restart();
    let mut node = Node::register_as(&cluster.run_dir(), host(), vec![], vec![]);
    let mut client = cluster.client();
    for (program, vars) in [
        (SCRIPT, &b"SCALE=2\0"[..]),
        (&b"#!/bin/sh\nfalse\n"[..], ENV),
    ] {
        let (note, reply) = ask(&mut client, spec(), program, vars, true);
        assert!(
            matches!(reply, Reply::Estimate { .. }) && note.contains("unchanged"),
            "{note} {reply:?}"
        );
    }
    let mut changed = spec();
    changed.argv.push("new".into());
    assert!(
        ask(&mut client, changed, SCRIPT, ENV, true)
            .0
            .contains("unchanged")
    );
    let mut hints = spec();
    hints.labels[0].1 = "hint".into();
    let (note, _) = ask(&mut client, hints, SCRIPT, ENV, true);
    for wanted in [
        "5 runs",
        "peak 200 MiB",
        "CPUs",
        "GPU peak",
        "longest",
        "advisory only",
    ] {
        assert!(note.contains(wanted), "{note}");
    }
    for test in [true, true, false] {
        let (note, reply) = ask(&mut client, spec(), SCRIPT, ENV, test);
        assert!(
            note.contains("reduced from 1024 to 600"),
            "{note} {reply:?}"
        );
        if test {
            assert!(matches!(reply, Reply::Estimate { .. }));
        }
    }
    let info = node.launch().info;
    assert_eq!(info.mem, Some(MemReq::PerNode(600)));
    assert_eq!(info.alloc.nodes[0].mem_mb, 600);
    let report = Report {
        run: info.run,
        end: NodeEnd::OutOfMemory,
        ..Report::default()
    };
    node.conn.send(&NodeMsg::Report(Box::new(report))).unwrap();
    until("the OOM is durable", || {
        (client.job(info.run.job).state == JobState::OutOfMemory).then_some(())
    });
    let (note, _) = ask(&mut client, spec(), SCRIPT, ENV, false);
    assert!(note.contains("unchanged after a failed"), "{note}");
    assert_eq!(node.launch().info.alloc.nodes[0].mem_mb, 1024);
}

#[test]
fn user_supplied_receipts_and_ambiguous_templates_are_refused() {
    let cluster = Cluster::start();
    let _node = cluster.node();
    let mut client = cluster.client();
    let mut forged = spec();
    forged.labels = vec![(RECEIPT.into(), "f".repeat(64))];
    assert!(matches!(client.submit(forged), Reply::Refused(_)));
    let mut duplicate = spec();
    duplicate.labels.push((REQUEST.into(), "hint".into()));
    assert!(matches!(client.submit(duplicate), Reply::Refused(_)));
    let mut ambiguous = spec();
    ambiguous.res.nodelist.clear();
    assert!(matches!(client.submit(ambiguous), Reply::Refused(_)));
    let (note, reply) = ask(&mut client, spec(), SCRIPT, ENV, true);
    assert!(note.contains("unchanged") && matches!(reply, Reply::Estimate { .. }));
}
