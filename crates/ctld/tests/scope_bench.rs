//! What agent mode costs the controller when there is a lot of it: 1000 scopes with 5000
//! jobs in them, and hundreds of connections a second. A measurement, not a check:
//!
//! cargo test --release -p purr-ctld --test scope_bench -- --ignored --nocapture

// Helpers of tests fail their test by panicking, as the tests themselves may.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use std::time::{Duration, Instant};

use common::{Client, Cluster, batch, small_cluster};
use purr_core::event::Event;
use purr_core::ids::ConnId;
use purr_core::machine::{Caller, Core, Input};
use purr_core::msg::{Reply, Request};
use purr_core::scope::Limits;
use purr_core::spec::{Cred, JobSpec};
use purr_core::state::State;
use purr_core::time::{Span, Time};
use purr_core::view::{Answer, Query, ScopeFilter, StatsView};
use purr_net::{ClientMsg, ServerMsg};

const SCOPES: usize = 1000;
const JOBS: usize = 5000;
const LEASE: Span = Span::from_mins(10);

/// `swarm` with all the limits that have to be added up, and children of it.
fn paths() -> Vec<String> {
    let children = (1..SCOPES).map(|i| format!("swarm/a{i}"));
    std::iter::once("swarm".to_owned())
        .chain(children)
        .collect()
}

fn limits(top: bool) -> Limits {
    let hours = Some(Span::from_secs(3_600_000_000));
    Limits {
        gpu: hours.filter(|_| top),
        cpu: hours.filter(|_| top),
        jobs: top.then_some(1_000_000),
        lease: Some(LEASE),
        ..Limits::default()
    }
}

fn open(path: &str) -> Request {
    Request::OpenScope {
        path: path.to_owned(),
        limits: Box::new(limits(path == "swarm")),
    }
}

fn job(path: &str) -> JobSpec {
    JobSpec {
        scope: Some(path.to_owned()),
        // A job without a limit could take any budget.
        limit: Some(Span::from_mins(5)),
        ..batch("bench")
    }
}

/// How long one of `count` takes, on average.
fn each(count: usize, mut one: impl FnMut(usize)) -> Duration {
    let started = Instant::now();
    for i in 0..count {
        one(i);
    }
    started.elapsed() / u32::try_from(count).unwrap()
}

fn state_machine() {
    let paths = paths();
    let mut now = Time::from_secs(1_000_000);
    let mut core = Core::new(small_cluster(), State::default(), now);
    let cred = Cred {
        uid: 1000,
        gid: 1000,
        groups: Vec::new(),
    };
    let who = Caller::from(cred);
    let ask = |core: &mut Core, now, request| {
        let conn = ConnId(1);
        let caller = who.clone();
        core.handle(
            now,
            Input::Request {
                conn,
                caller,
                request,
            },
        );
        core.settle(now);
        core.take()
    };
    for path in &paths {
        ask(&mut core, now, open(path));
    }
    for i in 0..JOBS {
        let spec = Box::new(job(&paths[1 + i % (SCOPES - 1)]));
        ask(&mut core, now, Request::Submit(spec));
    }
    assert_eq!(core.state().jobs.len(), JOBS);
    let submit = each(200, |i| {
        let spec = Box::new(job(&paths[1 + i % (SCOPES - 1)]));
        ask(&mut core, now, Request::Submit(spec));
    });
    let mut conn = 1000;
    let visit = each(100_000, |i| {
        conn += 1;
        let entered = Input::Entered {
            conn: ConnId(conn),
            uid: 1000,
            path: paths[i % SCOPES].clone(),
            job: None,
        };
        core.handle(now, entered);
        core.handle(now, Input::Closed(ConnId(conn)));
    });
    core.take();
    let view = each(100, |_| {
        assert_eq!(core.scopes(&ScopeFilter::default()).len(), SCOPES);
    });
    // Everybody is there when the leases are next looked at, then nobody any more.
    for (i, path) in paths.iter().enumerate() {
        let entered = Input::Entered {
            conn: ConnId(i as u64),
            uid: 1000,
            path: path.clone(),
            job: None,
        };
        core.handle(now, entered);
    }
    now = now + LEASE + Span::from_secs(1);
    let started = Instant::now();
    core.handle(now, Input::Closed(ConnId(u64::MAX)));
    core.settle(now);
    let pass = started.elapsed();
    let ended = |e: &Event| matches!(e, Event::ScopeEnded { .. });
    assert_eq!(core.take().events.into_iter().find(ended), None);
    for i in 0..SCOPES {
        core.handle(now, Input::Closed(ConnId(i as u64)));
    }
    now = now + LEASE + Span::from_secs(1);
    let started = Instant::now();
    core.handle(now, Input::Closed(ConnId(u64::MAX)));
    core.settle(now);
    let lapse = started.elapsed();
    let events = core.take().events;
    assert!(events.iter().any(ended), "the leases did lapse");
    let events = events.len();
    println!(
        "state machine, {SCOPES} scopes and {JOBS} jobs:\n\
         \x20 one submission under all limits  {submit:?}\n\
         \x20 one connection entering and going  {visit:?}\n\
         \x20 one look at all leases, everybody there  {pass:?}\n\
         \x20 all leases lapsing at once  {lapse:?} ({events} events)\n\
         \x20 one listing of all scopes  {view:?}"
    );
}

fn stats(client: &mut Client) -> StatsView {
    match client.query(Query::Stats) {
        Answer::Stats(stats) => *stats,
        other => panic!("{other:?}"),
    }
}

fn controller() {
    let paths = paths();
    let cluster = Cluster::start();
    let mut boss = cluster.client();
    for path in &paths {
        assert_eq!(boss.request(open(path)), Reply::Failed(Vec::new()));
    }
    // Without waiting for each, or the disk is waited for 5000 times.
    for i in 0..JOBS {
        boss.send(&ClientMsg::Submit {
            spec: Box::new(job(&paths[1 + i % (SCOPES - 1)])),
            script: Some(b"#!/bin/sh\ntrue\n".to_vec()),
            env: b"A=1\0".to_vec(),
            test: false,
            strict: false,
        });
    }
    for _ in 0..JOBS {
        assert!(matches!(
            boss.recv(),
            ServerMsg::Reply(Reply::Submitted { .. })
        ));
    }
    boss.send(&ClientMsg::ResetStats);
    boss.recv();
    let before = stats(&mut boss).rss_kb;
    let visit = |i: usize, submit: bool| {
        let mut client = cluster.client();
        let path = &paths[1 + i % (SCOPES - 1)];
        client.conn.queue(&ClientMsg::Enter {
            scope: path.clone(),
            job: None,
        });
        if submit {
            client.send(&ClientMsg::Submit {
                spec: Box::new(job(path)),
                script: Some(b"#!/bin/sh\ntrue\n".to_vec()),
                env: b"A=1\0".to_vec(),
                test: false,
                strict: false,
            });
        } else {
            client.send(&ClientMsg::Query(Query::Ping));
        }
        assert!(matches!(client.recv(), ServerMsg::Done(Ok(()))));
        client.recv();
    };
    let asks = each(20_000, |i| visit(i, false));
    let visited = stats(&mut boss).rss_kb;
    each(40_000, |i| visit(i, false));
    let again = stats(&mut boss).rss_kb;
    let started = Instant::now();
    let threads = 8;
    std::thread::scope(|scope| {
        for t in 0..threads {
            let visit = &visit;
            scope.spawn(move || {
                for i in 0..250 {
                    visit(t * 250 + i, true);
                }
            });
        }
    });
    let submissions = started.elapsed();
    let after = stats(&mut boss);
    println!(
        "controller, {SCOPES} scopes and {JOBS} jobs:\n\
         \x20 connect, enter, ping, close, one after another  {asks:?}\n\
         \x20 2000 times connect, enter, submit, close, 8 at once  {submissions:?}\n\
         \x20 resident memory {before} KB before, {visited} KB after 20000 such connections,\n\
         \x20   {again} KB after 60000, {} KB after the submissions\n\
         \x20 in the event loop, per request:",
        after.rss_kb
    );
    for (kind, count, us) in after.requests {
        println!("    {kind}: {count} at {} us", us / count.max(1));
    }
}

#[test]
#[ignore = "a measurement, not a check"]
fn many_scopes_jobs_and_connections() {
    state_machine();
    controller();
}
