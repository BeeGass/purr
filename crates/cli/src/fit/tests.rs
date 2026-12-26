use super::*;

use crate::facts::fixture::{self, NOW};
use crate::nodes::fixture as node_fixture;

fn finished(id: u32, name: &str, state: JobState, ran: i64, cpu_s: u64, rss_gb: u64) -> Job {
    let mut job = fixture::job(id, state);
    fixture::start(&mut job, 0, NOW - 10_000);
    Arc::make_mut(&mut job.spec).name = name.into();
    job.end = Some(Time::from_secs(NOW - 10_000 + ran));
    job.usage.user_us = cpu_s * 1_000_000;
    job.usage.max_rss_kb = rss_gb * 1024 * 1024;
    job
}

fn report(jobs: Vec<Job>) -> Vec<Line> {
    let view = fixture::view(jobs);
    let cluster = ClusterView {
        nodes: vec![node_fixture::node(0, 0)],
        ..ClusterView::default()
    };
    lines(&view, &cluster, &People::of(&[(1000, "alice")]))
}

#[test]
fn each_name_is_summed_up_and_the_most_wasteful_comes_first() {
    // Ids are even, so that no GPU is held: four CPUs and 8 GB each.
    let jobs = vec![
        finished(2, "idle", JobState::Completed, 3600, 0, 1),
        finished(4, "idle", JobState::Completed, 3600, 7200, 2),
        finished(6, "busy", JobState::Completed, 600, 2400, 8),
        finished(8, "idle", JobState::Failed, 3600, 0, 8),
        finished(10, "idle", JobState::Completed, 5, 0, 8),
        finished(12, "idle", JobState::OutOfMemory, 3600, 0, 8),
    ];
    let lines = report(jobs);
    let names: Vec<&str> = lines.iter().map(|l| l.name.as_str()).collect();
    assert_eq!(names, ["idle", "busy"]);
    let idle = &lines[0];
    assert_eq!((idle.jobs, idle.out_of_memory), (2, 1));
    assert_eq!(idle.cpus, (2.0, 2.0));
    assert_eq!(idle.mem, (2048.0, 2048.0));
    // 7 of 8 GB unused for an hour and 6 of 8 for another, of 32 GB; CPUs weigh more in the
    // first: 4 of 16 idle.
    assert!(
        (idle.unused - (0.25 + 0.1875)).abs() < 1e-9,
        "{}",
        idle.unused
    );
    assert!(lines[1].unused < 1e-9);
    let text = render(&lines);
    assert!(text.contains("alice  idle"), "{text}");
    assert!(text.contains("4/2.0/2.0"), "{text}");
    assert!(text.contains("8G/2G/2G"), "{text}");
    assert!(text.contains("01:00:00/01:00:00/01:00:00"), "{text}");
    assert!(text.contains("1 out of memory"), "{text}");
}

#[test]
fn the_95th_percentile_is_the_nearest_rank() {
    assert_eq!(typical_and_most((1..=100).map(f64::from)), (95.0, 100.0));
    assert_eq!(typical_and_most([5.0, 1.0].into_iter()), (5.0, 5.0));
    assert_eq!(typical_and_most(std::iter::empty()), (0.0, 0.0));
}

#[test]
fn a_gpu_job_reports_how_busy_it_kept_its_cards() {
    let mut job = finished(3, "train", JobState::Completed, 1000, 1000, 4);
    job.usage.gpu_us = 250_000_000;
    job.usage.gpu_mem_mb = 1024;
    let lines = report(vec![job]);
    assert_eq!(lines[0].gpu_busy, (25.0, 25.0));
    assert_eq!(lines[0].asked.gpus.map(|g| g.0), Some(1.0));
    let text = json(&lines, false);
    for part in [
        "\"gpu_busy_percent\": {",
        "\"typical\": 25.00",
        "\"gpus\": 1.00",
    ] {
        assert!(text.contains(part), "{part:?} in\n{text}");
    }
}

#[test]
fn the_window_and_the_user_come_from_the_line() {
    let now = Time::from_secs(NOW);
    let parsed = |line: &str| {
        let args = line.split_whitespace().map(str::to_owned).collect();
        parse(args, now)
    };
    let mine = parsed("").unwrap();
    assert_eq!(mine.uid, Some(rustix::process::getuid().as_raw()));
    assert_eq!(mine.since, now - Span::from_secs(7 * 86_400));
    assert_eq!(parsed("-a").unwrap().uid, None);
    assert_eq!(parsed("-u 42 -S now-1days").unwrap().uid, Some(42));
    assert!(parsed("-u nobody_of_that_name").is_err());
    assert!(parsed("extra").is_err());
}

#[test]
fn names_cannot_reach_the_terminal() {
    let done = finished(2, "a\nb\x1b[2J", JobState::Completed, 3600, 0, 1);
    let text = render(&report(vec![done]));
    assert!(text.contains("a?b?[2J"), "{text:?}");
    assert!(!text.contains('\x1b'), "{text:?}");
}
