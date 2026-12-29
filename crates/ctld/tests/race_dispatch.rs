//! Measure the interval between submitting a winning final report and
//! receiving the last cancellation. Worker process exit is a separate event.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod common;

use common::{Cluster, Node, batch, hardware};
use purr_core::cluster::NodeConfig;
use purr_core::job::{EndCause, JobState};
use purr_core::msg::{CtlMsg, NodeMsg, Reply, Report, Request};
use purr_core::outcome::{self, Condition};
use purr_core::scope::{Limits, Race};
use std::collections::BTreeSet;
use std::time::Instant;

#[test]
fn a_lost_cancellation_is_repeated_for_the_original_attempt_after_restart() {
    let mut site = Cluster::start();
    let mut node = site.node();
    let mut client = site.client();
    let opened = client.request(Request::OpenScope {
        path: "early".into(),
        limits: Box::new(Limits {
            race: Race::FirstSuccess,
            ..Limits::default()
        }),
    });
    assert!(matches!(opened, Reply::Failed(ref failures) if failures.is_empty()));
    let mut spec = batch("candidate");
    spec.scope = Some("early".into());
    let winner = client.queue_job(spec.clone());
    let first = node.launch().info.run;
    let loser = client.queue_job(spec);
    let active = node.launch().info.run;
    node.report(first, 0);
    assert_eq!(client.job(winner).state, JobState::Completed);
    // The order was never processed and there was no loser report.
    drop(node);
    drop(client);
    site.restart();
    let mut node = Node::register(&site.run_dir(), vec![active], vec![]);
    assert!(
        matches!(node.recv(), CtlMsg::End { run, cause: EndCause::ScopeEnded } if run == active)
    );
    node.report(active, 0);
    assert!(matches!(node.recv(), CtlMsg::Confirm(run) if run == active));
    let mut recovered = site.client();
    assert_eq!(recovered.job(winner).state, JobState::Completed);
    assert_eq!(recovered.job(loser).state, JobState::Cancelled);
    assert_eq!(recovered.job(loser).run(), active);
}

#[test]
fn every_loser_gets_an_order_before_the_first_loser_reports() {
    let cluster = Cluster::with(|s| s.cluster.nodes[0] = NodeConfig::simple("n1", 16, 1, 8000));
    let mut hw = hardware();
    hw.cores_per_socket = 16;
    hw.threads_per_core = 1;
    let mut node = Node::register_as(&cluster.run_dir(), hw, vec![], vec![]);
    let mut client = cluster.client();
    let mut first = Vec::new();
    let mut last = Vec::new();
    for round in 0..16 {
        let path = format!("race-{round}");
        let limits = Limits {
            race: Race::FirstMatch(vec![Condition::parse("latency.lt.15").unwrap()]),
            ..Limits::default()
        };
        let opened = client.request(Request::OpenScope {
            path: path.clone(),
            limits: Box::new(limits),
        });
        assert!(
            matches!(opened,Reply::Failed(ref e) if e.is_empty()),
            "{opened:?}"
        );
        let mut runs = BTreeSet::new();
        for _ in 0..16 {
            let mut job = batch("candidate");
            job.scope = Some(path.clone());
            let id = client.queue_job(job);
            let run = node.launch().info.run;
            assert_eq!(run.job, id);
            assert!(runs.insert(run));
        }
        let winner = *runs.iter().nth(round).unwrap();
        runs.remove(&winner);
        let result = NodeMsg::Report(Box::new(Report {
            run: winner,
            note: outcome::attach(None, &outcome::parse("latency=10")),
            ..Report::default()
        }));
        let start = Instant::now();
        node.conn.send(&result).unwrap();
        let mut victims = BTreeSet::new();
        while victims.len() < 15 {
            match node.recv() {
                CtlMsg::Confirm(_) => {}
                CtlMsg::End {
                    run,
                    cause: EndCause::ScopeEnded,
                } => {
                    if victims.is_empty() {
                        first.push(start.elapsed().as_micros());
                    }
                    assert!(victims.insert(run) && runs.contains(&run));
                }
                other => panic!("unexpected order {other:?}"),
            }
        }
        last.push(start.elapsed().as_micros());
        assert_eq!(runs, victims);
        assert_eq!(client.job(winner.job).state, JobState::Completed);
        for &victim in &runs {
            node.report(victim, 0);
        }
        while !victims.is_empty() {
            let CtlMsg::Confirm(run) = node.recv() else {
                panic!("unexpected order after a race")
            };
            assert!(run == winner || victims.remove(&run));
        }
        // Even a late, apparently successful exit cannot replace the winner.
        for victim in runs {
            assert_eq!(client.job(victim.job).state, JobState::Cancelled);
        }
    }
    first.sort_unstable();
    last.sort_unstable();
    for (name, v) in [("first", first), ("last", last)] {
        println!(
            "{name} n=16 p50_us={} p95_us={} max_us={}",
            v[7], v[14], v[15]
        );
    }
}
