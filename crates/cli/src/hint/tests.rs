use std::sync::Arc;

use purr_core::job::{Job, JobState};
use purr_core::time::{Span, Time};

use super::book::Book;
use super::note;
use crate::facts::fixture::{NOW, job};

/// A run that is over: what it used and how long it ran, in minutes.
fn run(id: u32, state: JobState, memory_mb: u64, minutes: i64) -> Arc<Job> {
    let mut run = job(id, state);
    run.start = Some(Time::from_secs(NOW - 100_000 + i64::from(id)));
    run.end = run.start.map(|t| t + Span::from_mins(minutes));
    run.usage.max_rss_kb = memory_mb * 1024;
    Arc::new(run)
}

/// The job that was just submitted, asking for a day.
fn new_job() -> Job {
    let mut new = job(100, JobState::Pending);
    new.limit = Span::from_mins(24 * 60);
    new
}

fn done(memory_mb: u64, minutes: i64) -> Vec<Arc<Job>> {
    (1..=12)
        .map(|id| run(id, JobState::Completed, memory_mb, minutes))
        .collect()
}

#[test]
fn the_note_says_what_is_far_above_what_was_used() {
    let new = new_job();
    let said = note::about(&new, Some(65_536), &done(9 * 1024, 41));
    assert_eq!(
        said.as_deref(),
        Some(
            "the last 12 runs of \"train\" used at most 9G of memory (asks for 64G) and 41 \
             minutes (asks for 1 day)"
        )
    );
    // Only what is far above is named.
    let said = note::about(&new, Some(12_288), &done(9 * 1024, 41));
    assert_eq!(
        said.as_deref(),
        Some("the last 12 runs of \"train\" used at most 41 minutes (asks for 1 day)")
    );
    let said = note::about(&new, Some(65_536), &done(9 * 1024, 23 * 60));
    assert_eq!(
        said.as_deref(),
        Some("the last 12 runs of \"train\" used at most 9G of memory (asks for 64G)")
    );
    assert_eq!(
        note::about(&new, Some(12_288), &done(9 * 1024, 7 * 60)),
        None
    );
    // Without a number for the request nothing is said about it.
    assert_eq!(note::about(&new, None, &done(9 * 1024, 7 * 60)), None);
}

#[test]
fn too_few_runs_or_too_short_ones_say_nothing() {
    let new = new_job();
    let two = done(1024, 5).into_iter().take(2).collect::<Vec<_>>();
    assert_eq!(note::about(&new, Some(65_536), &two), None);
    assert_eq!(note::about(&new, Some(65_536), &done(1024, 0)), None);
    let failed: Vec<Arc<Job>> = (1..=5)
        .map(|id| run(id, JobState::Failed, 1024, 5))
        .collect();
    assert_eq!(note::about(&new, Some(65_536), &failed), None);
    // Neither the new job itself nor runs that are not over count.
    let mut runs = done(1024, 5);
    runs.truncate(2);
    runs.push(run(100, JobState::Completed, 1024, 5));
    let mut open = run(13, JobState::Completed, 1024, 5);
    Arc::make_mut(&mut open).end = None;
    runs.push(open);
    assert_eq!(note::about(&new, Some(65_536), &runs), None);
}

#[test]
fn what_runs_ran_out_of_is_left_alone() {
    let new = new_job();
    let mut runs = done(1024, 5);
    runs.push(run(30, JobState::OutOfMemory, 60_000, 5));
    let said = note::about(&new, Some(65_536), &runs).unwrap_or_default();
    assert!(
        !said.contains("memory") && said.contains("5 minutes"),
        "{said}"
    );
    runs.push(run(31, JobState::Timeout, 1024, 5));
    assert_eq!(note::about(&new, Some(65_536), &runs), None);
    // Long ago, past the last runs, it no longer counts.
    let mut old = vec![run(1, JobState::Timeout, 1024, 5)];
    old.extend((2..=30).map(|id| run(id, JobState::Completed, 1024, 5)));
    let said = note::about(&new, Some(65_536), &old).unwrap_or_default();
    assert!(said.starts_with("the last 20 runs"), "{said}");
    assert!(said.contains("5 minutes (asks for 1 day)"), "{said}");
}

#[test]
fn matching_programs_explain_both_cpu_and_gpu_slack() {
    use purr_core::ids::BlobId;
    use purr_core::spec::{GresReq, Per};
    let mut current = new_job();
    let spec = Arc::make_mut(&mut current.spec);
    spec.script = Some(BlobId([7; 16]));
    spec.res.cpus_per_task = Some(8);
    spec.res.ntasks = Some(1);
    spec.res.gres = vec![GresReq {
        kind: "gpu".into(),
        model: None,
        count: 1,
        per: Per::Job,
    }];
    let mut runs = done(1024, 60);
    for run in &mut runs {
        let run = Arc::make_mut(run);
        run.spec = Arc::clone(&current.spec);
        run.usage.user_us = 3_600_000_000;
        run.usage.sys_us = 0;
        run.usage.gpu_us = 360_000_000;
        run.usage.gpu_mem_mb = 3072;
    }
    let said = note::about(&current, None, &runs).unwrap();
    assert!(
        said.contains("1.000 busy CPUs")
            && said.contains("3072 MiB of GPU memory")
            && said.contains("10%"),
        "{said}"
    );
    Arc::make_mut(&mut current.spec)
        .argv
        .push("different".into());
    let said = note::about(&current, None, &runs).unwrap();
    assert!(!said.contains("CPU") && !said.contains("GPU"));
}

#[test]
fn the_book_remembers_for_a_day() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("purr/hints");
    let now = Time::from_secs(NOW);
    let day = Span::from_secs(86_400);
    let mut book = Book::read(path.clone());
    assert!(book.due("", "train", "64G", now));
    book.looked("", "train", "64G", now);
    let book = Book::read(path.clone());
    assert!(!book.due("", "train", "64G", now));
    // Another request, another work and another cluster are looked for.
    assert!(book.due("", "train", "8G", now));
    assert!(book.due("", "eval", "64G", now));
    assert!(book.due("other", "train", "64G", now));
    assert!(book.due("", "train", "64G", now + day));
    // Once told, nothing is looked for until a day is over.
    let mut book = Book::read(path.clone());
    book.told("", "train", now);
    let book = Book::read(path.clone());
    assert!(!book.due("", "train", "8G", now));
    assert!(book.due("", "train", "8G", now + day));
    // Old entries go when the book is written.
    let mut book = Book::read(path.clone());
    book.looked("", "a\tb\nc", "x", now + day + day);
    let text = std::fs::read_to_string(&path).unwrap();
    assert_eq!(text.lines().count(), 1, "{text:?}");
    assert!(!Book::read(path).due("", "a\tb\nc", "x", now + day + day));
}
