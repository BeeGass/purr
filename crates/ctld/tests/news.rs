//! Following the cluster: what is told, to whom, and what one who falls behind hears.

// Helpers of tests fail their test by panicking, as the tests themselves may.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use std::time::Duration;

use common::{Client, Cluster, Node, PATIENCE, batch, refusal, vouched};
use purr_core::ids::{JobId, Run};
use purr_core::msg::{ErrorCode, JobSel, Reply, Request};
use purr_core::news::{NewsFilter, NewsView, What};
use purr_core::view::{Answer, Query};
use purr_net::{ClientMsg, Role, ServerMsg};

/// The position reached and what was told, each job as id, attempt and step.
fn told(message: ServerMsg) -> (NewsView, Vec<(u32, u32, String)>) {
    let ServerMsg::Answer(Answer::News(view)) = message else {
        panic!("expected news, got {message:?}");
    };
    let mut last = 0;
    let brief = view.news.iter().filter_map(|n| {
        assert!(n.position > last && n.position <= view.position);
        last = n.position;
        match &n.what {
            What::Job {
                id, attempt, step, ..
            } => {
                let step = format!("{step:?}");
                let word = step.split([' ', '(']).next().unwrap_or_default();
                Some((id.0, *attempt, word.to_owned()))
            }
            _ => None,
        }
    });
    let brief = brief.collect();
    (view, brief)
}

/// Collects what one connection is told until it has heard `end` of a job.
fn hear(client: &mut Client, end: &str) -> (u64, Vec<(u32, u32, String)>) {
    let mut all = Vec::new();
    loop {
        let (view, brief) = told(client.recv());
        assert_eq!(view.gap, None);
        all.extend(brief);
        if all.iter().any(|(_, _, step)| step == end) {
            return (view.position, all);
        }
    }
}

#[test]
fn those_who_follow_hear_what_happens_also_after_a_restart() {
    let mut cluster = Cluster::start();
    let mut node = cluster.node();
    let mut client = cluster.client();
    let follow = |cluster: &Cluster, filter: NewsFilter| {
        let mut follower = cluster.client();
        follower.send(&ClientMsg::Query(Query::News(filter)));
        follower
    };
    let since = |position| NewsFilter {
        since: Some(position),
        ..NewsFilter::default()
    };
    let mut all = follow(&cluster, NewsFilter::default());
    let (start, brief) = told(all.recv());
    assert_eq!((start.gap, brief), (None, vec![]), "it is told where it is");

    let first = client.queue_job(batch("first"));
    let run = node.launch().info.run;
    node.report(run, 3);
    let second = client.queue_job(batch("second"));
    let life =
        |id: JobId| ["Submitted", "Started", "Finished"].map(|step| (id.0, 0, step.to_owned()));
    let (_, mut heard) = hear(&mut all, "Finished");
    while heard.len() < 5 {
        heard.extend(told(all.recv()).1);
    }
    assert_eq!(heard[..3], life(first));
    assert_eq!(heard[3..], life(second)[..2]);
    // One that comes later, and one that wants to hear of one job only.
    let mut later = follow(&cluster, since(start.position));
    let (now, brief) = told(later.recv());
    assert_eq!((now.gap, brief), (None, heard));
    let one = NewsFilter {
        jobs: vec![JobSel::job(first)],
        ..since(start.position)
    };
    assert_eq!(told(follow(&cluster, one.clone()).recv()).1, life(first));

    // An exact cursor is silent. Older cursors replay the same names, positions
    // and timestamps. Job selectors apply to recovered records too.
    drop(node);
    cluster.restart();
    let mut same = follow(&cluster, since(now.position));
    let (again, brief) = told(same.recv());
    assert_eq!((again.position, again.gap), (now.position, None));
    assert_eq!(brief, []);
    let (replayed, _) = told(follow(&cluster, since(start.position)).recv());
    assert_eq!(replayed, now);
    assert_eq!(told(follow(&cluster, one).recv()).1, life(first));
    let (ahead, _) = told(follow(&cluster, since(now.position + 1)).recv());
    assert_eq!(ahead.gap, Some((now.position + 1, now.position)));
    let run = Run {
        job: second,
        attempt: 0,
    };
    let mut node = Node::register(&cluster.run_dir(), vec![run], Vec::new());
    node.report(run, 0);
    assert_eq!(hear(&mut same, "Finished").1, life(second)[2..]);
}

#[test]
fn an_outcome_immediately_before_a_retry_belongs_to_the_attempt_that_reported_it() {
    use purr_core::job::Exit;
    use purr_core::msg::{NodeMsg, Report};
    use purr_core::outcome;

    let mut cluster = Cluster::with(|s| s.cluster.params.requeue_exit = vec![42]);
    let mut node = cluster.node();
    let id = cluster.client().queue_job(batch("retried"));
    let first = node.launch().info.run;
    let report = Report {
        run: first,
        exit: Exit {
            code: 42,
            signal: 0,
        },
        note: outcome::attach(None, &[("score".into(), "7".into())]),
        ..Report::default()
    };
    node.conn.send(&NodeMsg::Report(Box::new(report))).unwrap();
    assert_eq!(node.launch().info.run.attempt, 1);
    let read = |cluster: &Cluster| {
        let mut client = cluster.client();
        let filter = NewsFilter {
            since: Some(0),
            jobs: vec![JobSel::job(id)],
            ..NewsFilter::default()
        };
        client.send(&ClientMsg::Query(Query::News(filter)));
        told(client.recv())
    };
    let live = read(&cluster);
    let sequence = live
        .1
        .iter()
        .map(|(_, attempt, kind)| (*attempt, kind.as_str()));
    assert_eq!(
        sequence.collect::<Vec<_>>(),
        [
            (0, "Submitted"),
            (0, "Started"),
            (0, "Changed"),
            (0, "Requeued"),
            (1, "Started")
        ]
    );
    drop(node);
    cluster.restart();
    assert_eq!(read(&cluster), live);
}

/// A follower that takes nothing for a while gets everything once it does, and one that
/// falls too far behind hears what it has missed.
#[test]
fn a_follower_that_falls_behind_is_told_so() {
    let cluster = Cluster::start();
    let mut follower = cluster.client();
    follower.send(&ClientMsg::Query(Query::News(NewsFilter::default())));
    let (start, _) = told(follower.recv());
    let mut client = cluster.client();
    let job = client.queue_job(batch(&"long name ".repeat(80)));
    let mut toggle = |times: usize| {
        for _ in 0..times {
            let jobs = vec![JobSel::job(job)];
            let as_user = true;
            client.send(&ClientMsg::Request(Request::Hold { jobs, as_user }));
            let jobs = vec![JobSel::job(job)];
            client.send(&ClientMsg::Request(Request::Release(jobs)));
        }
        for _ in 0..2 * times {
            assert!(matches!(client.reply(), Reply::Failed(f) if f.is_empty()));
        }
    };
    toggle(1000);
    let mut heard = 0;
    let mut position = start.position;
    while heard < 2001 {
        let (view, brief) = told(follower.recv());
        assert_eq!(view.gap, None);
        heard += brief.len();
        position = view.position;
    }
    assert_eq!(heard, 2001);

    // Far more than what is remembered and what fits into the socket.
    for _ in 0..15 {
        toggle(1000);
    }
    let end = position + 30_000;
    let mut gap = None;
    while position < end {
        let (view, _) = told(follower.recv());
        if let Some((from, to)) = view.gap {
            assert!(gap.is_none() && from == position && to > from);
            gap = view.gap;
        }
        position = view.position;
    }
    assert_eq!(position, end);
    assert!(gap.is_some());
}

/// Holds a job and releases it, many times over, without waiting for the answers in between.
fn hold_and_release(client: &mut Client, job: JobId, times: usize) {
    for _ in 0..times {
        let jobs = vec![JobSel::job(job)];
        let as_user = true;
        client.send(&ClientMsg::Request(Request::Hold { jobs, as_user }));
        let jobs = vec![JobSel::job(job)];
        client.send(&ClientMsg::Request(Request::Release(jobs)));
    }
    for _ in 0..2 * times {
        assert!(matches!(client.reply(), Reply::Failed(f) if f.is_empty()));
    }
}

/// A follower of a job that does nothing hears nothing, and in time where the cluster is, so
/// that what it asks for next is not forgotten by then.
#[test]
fn a_follower_of_a_quiet_job_is_only_told_where_the_cluster_is() {
    let cluster = Cluster::start();
    let mut client = cluster.client();
    let busy = client.queue_job(batch("busy"));
    let quiet = client.queue_job(batch("quiet"));
    let mut follower = cluster.client();
    let filter = NewsFilter {
        jobs: vec![JobSel::job(quiet)],
        ..NewsFilter::default()
    };
    follower.send(&ClientMsg::Query(Query::News(filter)));
    let (start, brief) = told(follower.recv());
    assert_eq!(brief, []);

    hold_and_release(&mut client, busy, 100);
    let short = Some(Duration::from_millis(200));
    follower.conn.stream().set_read_timeout(short).unwrap();
    assert!(follower.conn.recv::<ServerMsg>().is_err(), "told too soon");
    follower
        .conn
        .stream()
        .set_read_timeout(Some(PATIENCE))
        .unwrap();

    hold_and_release(&mut client, busy, 4100);
    let (view, brief) = told(follower.recv());
    assert_eq!((view.gap, brief), (None, vec![]));
    assert!(view.position > start.position + 8000, "{}", view.position);
    // What concerns its job still comes.
    let jobs = vec![JobSel::job(quiet)];
    client.request(Request::Hold {
        jobs,
        as_user: true,
    });
    assert_eq!(told(follower.recv()).1, [(quiet.0, 0, "Held".to_owned())]);
}

#[test]
fn one_user_has_only_so_many_followers() {
    let cluster = Cluster::start();
    let own = rustix::process::geteuid().as_raw();
    // A guest matched with the controller's own user is served, but not trusted.
    let follow = || {
        let stream = vouched(&cluster, Role::Client, own, true);
        let mut client = Client {
            conn: purr_net::Conn::new(stream),
        };
        client.send(&ClientMsg::Query(Query::News(NewsFilter::default())));
        let answer = client.recv();
        (client, answer)
    };
    let followers: Vec<_> = (0..64).map(|_| follow()).collect();
    for (_, answer) in &followers {
        assert!(matches!(answer, ServerMsg::Answer(Answer::News(_))));
    }
    assert_eq!(refusal(follow().1), ErrorCode::Invalid);
    // Who runs the cluster may have as many as they like.
    let mut own = cluster.client();
    own.send(&ClientMsg::Query(Query::News(NewsFilter::default())));
    assert!(matches!(own.recv(), ServerMsg::Answer(Answer::News(_))));
}
