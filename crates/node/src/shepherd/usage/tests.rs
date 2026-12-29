use super::*;

fn process(parent: u32, session: u32, ticks: u64, resident: u64) -> Process {
    Process {
        parent,
        session,
        ticks,
        resident_kb: resident,
        ..Process::default()
    }
}

#[test]
fn a_process_counts_for_the_task_whose_session_or_child_it_is() {
    // Task 10 leads session 10, task 20 session 20. 11 was left by its parent to the
    // shepherd (5), 12 has a session of its own below 10, 30 belongs to nobody.
    let all: HashMap<u32, Process> = [
        (10, process(5, 10, 100, 1000)),
        (11, process(5, 10, 50, 500)),
        (12, process(10, 12, 7, 70)),
        (20, process(5, 20, 1, 1)),
        (30, process(1, 30, 9, 9)),
    ]
    .into();
    let tasks: HashMap<u32, usize> = [(10, 0), (20, 1)].into();
    assert_eq!(owner(10, &all, &tasks), Some(0));
    assert_eq!(owner(11, &all, &tasks), Some(0));
    assert_eq!(owner(12, &all, &tasks), Some(0));
    assert_eq!(owner(20, &all, &tasks), Some(1));
    assert_eq!(owner(30, &all, &tasks), None);
    assert_eq!(owner(99, &all, &tasks), None);

    let mut out = vec![TaskUsage::default(), TaskUsage::default()];
    add_up(&mut out, &tasks, &all);
    let hertz = rustix::param::clock_ticks_per_second().max(1);
    assert_eq!(out[0].cpu_us, 157 * 1_000_000 / hertz);
    assert_eq!(out[0].rss_kb, 1570);
    assert_eq!(out[0].pids, [10, 11, 12]);
    assert_eq!(out[1].rss_kb, 1);
}

#[test]
fn chains_that_go_round_end() {
    // A made-up map in which two processes are each other's parent.
    let all: HashMap<u32, Process> = [(1, process(2, 1, 1, 1)), (2, process(1, 2, 1, 1))].into();
    assert_eq!(owner(1, &all, &HashMap::new()), None);
}
