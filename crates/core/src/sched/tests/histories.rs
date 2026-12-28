//! Random histories: the scheduler against itself without any shortcut, and against a
//! book-keeper that recounts every resource at every step.

use proptest::prelude::*;

use super::*;

/// The same in many calls, each of which may only look at so much.
fn run_in_pieces(s: &mut Scheduler, now: i64, budget: usize) -> Vec<Start> {
    let (mut starts, mut waiting) = (Vec::new(), Vec::new());
    loop {
        s.refill(budget);
        s.run(Time(now), usize::MAX, &mut starts, &mut waiting);
        if !s.is_stale() {
            return starts;
        }
        assert!(s.is_tired(), "it stopped too early");
    }
}

/// Makes the next run start from the head of the queue.
fn begin_again(s: &mut Scheduler) {
    let usable = s.nodes[0].usable;
    s.set_usable(NodeIdx(0), !usable);
    s.set_usable(NodeIdx(0), usable);
}

/// Something that happens to a cluster.
#[derive(Clone, Debug)]
enum Op {
    Submit {
        cores: u32,
        mem_gb: u64,
        limit: i64,
        nodes: u32,
        gpu: u32,
        shard: u32,
        priority: u32,
    },
    /// The n-th running job ends early.
    Finish(usize),
    /// The n-th waiting job is cancelled.
    Cancel(usize),
    /// Time passes, and jobs that reach their limit end.
    Wait(i64),
    /// A node goes out of or into service.
    Toggle(u32),
}

/// Values from a wide range, or from a few so that jobs are often alike.
fn few_or_any<T: Clone + std::fmt::Debug + 'static>(
    few: &'static [T],
    any: impl Strategy<Value = T>,
) -> impl Strategy<Value = T> {
    prop_oneof![proptest::sample::select(few), any]
}

fn op(nodes: u32) -> impl Strategy<Value = Op> {
    let submit = (
        few_or_any(&[2, 8, 16], 1..33_u32),
        few_or_any(&[1, 8], 1..49_u64),
        few_or_any(&[100, 1000], 1..2000_i64),
        few_or_any(&[1], 1..=nodes),
        few_or_any(&[0], 0..3_u32),
        few_or_any(&[20, 50, 90], 0..97_u32),
        prop_oneof![9 => Just(1_u32), 1 => 2..4_u32],
    )
        .prop_map(
            |(cores, mem_gb, limit, nodes, gpu, shard, priority)| Op::Submit {
                cores,
                mem_gb,
                limit,
                nodes,
                gpu,
                shard,
                priority,
            },
        );
    prop_oneof![
        6 => submit,
        3 => any::<usize>().prop_map(Op::Finish),
        1 => any::<usize>().prop_map(Op::Cancel),
        2 => (1..800_i64).prop_map(Op::Wait),
        1 => (0..nodes).prop_map(Op::Toggle),
    ]
}

/// Recounts everything independently of the scheduler.
#[derive(Default)]
struct Books {
    running: BTreeMap<u32, (i64, Alloc)>,
    waiting: Vec<u32>,
    down: BTreeSet<u32>,
    asked: BTreeMap<u32, (Resources, i64)>,
}

impl Books {
    /// The job got everything it asked for, for as long as it asked.
    fn check_grant(&self, start: &Start, held: Span) {
        let (res, limit) = &self.asked[&start.job.0];
        assert_eq!(held.0, *limit);
        let nodes = &start.alloc.nodes;
        assert_eq!(nodes.len() as u32, res.min_nodes);
        assert_eq!(start.alloc.tasks(), res.ntasks.unwrap());
        for n in nodes {
            let cores = (n.tasks * res.cpus_per_task.unwrap()).div_ceil(2);
            assert_eq!(n.cores.len() as u32, cores);
            assert_eq!(Some(MemReq::PerNode(n.mem_mb)), res.mem);
            let got = |kind| n.devices.iter().filter(move |d| d.kind == kind);
            for g in &res.gres {
                if g.kind == "gpu" {
                    assert_eq!(got(GPU).count() as u32, g.count);
                    assert!(got(GPU).all(|d| d.units == 96), "a whole GPU is all of it");
                } else {
                    assert_eq!(got(SHARD).map(|d| d.units).sum::<u32>(), g.count);
                    assert!(got(SHARD).count() <= 1, "shards come from one GPU");
                }
            }
        }
    }

    fn check(&self, nodes: u32, gpus: usize) {
        for n in 0..nodes {
            let here = || {
                self.running
                    .values()
                    .flat_map(|(_, a)| a.nodes.iter())
                    .filter(move |a| a.node.0 == n)
            };
            let mut cores = BitSet::new();
            for a in here() {
                assert!(!cores.intersects(&a.cores), "a core was given away twice");
                assert_eq!(a.cores.len() as u32 * 2, a.cpus);
                cores.union_with(&a.cores);
            }
            assert!(cores.iter().all(|c| c < 16));
            assert!(here().map(|a| a.mem_mb).sum::<u64>() <= 49_152);
            for g in 0..gpus {
                let units: u32 = here()
                    .flat_map(|a| &a.devices)
                    .filter(|d| usize::from(d.device) == g)
                    .map(|d| d.units)
                    .sum();
                assert!(units <= 96, "GPU {g} oversubscribed: {units}");
            }
        }
    }
}

/// Plays a history. Returns the starts after each step and the time at the end.
fn play(s: &mut Scheduler, nodes: u32, gpus: usize, ops: &[Op]) -> (Vec<Vec<Start>>, i64) {
    play_with(s, nodes, gpus, ops, run)
}

fn play_with(
    s: &mut Scheduler,
    nodes: u32,
    gpus: usize,
    ops: &[Op],
    run: impl Fn(&mut Scheduler, i64) -> Vec<Start>,
) -> (Vec<Vec<Start>>, i64) {
    let mut books = Books::default();
    let mut now = 0;
    let mut next = 1;
    let mut log = Vec::new();
    for op in ops {
        match op {
            Op::Submit {
                cores,
                mem_gb,
                limit,
                nodes: want,
                gpu,
                shard,
                priority,
            } => {
                let mut res = Resources {
                    min_nodes: *want,
                    max_nodes: Some(*want),
                    ntasks: Some(*want),
                    ..cpus(*cores, *mem_gb)
                };
                if gpus > 0 && *gpu > 0 {
                    res = with_gres(res, "gpu", (*gpu).min(gpus as u32));
                } else if gpus > 0 {
                    res = with_gres(res, "shard", *shard);
                }
                s.enqueue(
                    JobId(next),
                    *priority,
                    &[PartIdx(0)],
                    &res,
                    Span(*limit),
                    false,
                    None,
                    Time(0),
                    &gres,
                    &node_name,
                );
                books.waiting.push(next);
                books.asked.insert(next, (res, *limit));
                next += 1;
            }
            Op::Finish(n) if !books.running.is_empty() => {
                let id = *books.running.keys().nth(n % books.running.len()).unwrap();
                books.running.remove(&id);
                finish(s, id, now);
            }
            Op::Cancel(n) if !books.waiting.is_empty() => {
                let id = books.waiting.remove(n % books.waiting.len());
                assert!(s.dequeue(JobId(id)));
            }
            Op::Wait(d) => {
                now += d;
                let over: Vec<u32> = books
                    .running
                    .iter()
                    .filter(|(_, (until, _))| *until <= now)
                    .map(|(id, _)| *id)
                    .collect();
                for id in over {
                    books.running.remove(&id);
                    finish(s, id, now);
                }
            }
            Op::Toggle(n) => {
                let up = books.down.remove(n);
                if !up {
                    books.down.insert(*n);
                }
                s.set_usable(NodeIdx(*n), up);
            }
            Op::Finish(_) | Op::Cancel(_) => {}
        }
        let before = now;
        let starts = run(s, now);
        for start in &starts {
            let until = s.held[&start.job].until.0;
            books.check_grant(start, Time(until) - Time(before));
            assert!(
                start
                    .alloc
                    .nodes
                    .iter()
                    .all(|n| !books.down.contains(&n.node.0))
            );
            books.waiting.retain(|j| *j != start.job.0);
            books
                .running
                .insert(start.job.0, (until, start.alloc.clone()));
        }
        books.check(nodes, gpus);
        log.push(starts);
    }
    (log, now)
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(2000))]

    /// Remembering failures leaves every decision unchanged, on one node and on several.
    #[test]
    fn remembering_failures_does_not_change_decisions(
        nodes in 1..4_u32,
        gpus in 0..3_usize,
        depth in 1..6_u32,
        compare_above in prop_oneof![Just(0_usize), Just(8)],
        ops in proptest::collection::vec(op(3), 1..60),
    ) {
        let ops: Vec<Op> = ops.into_iter().map(|o| match o {
            Op::Toggle(n) => Op::Toggle(n % nodes),
            Op::Submit { cores, mem_gb, limit, nodes: w, gpu, shard, priority } =>
                Op::Submit { cores, mem_gb, limit, nodes: w.min(nodes), gpu, shard, priority },
            o => o,
        }).collect();
        let devices = vec![96; gpus];
        let mut fast = cluster(nodes, &devices, depth);
        fast.compare_above = compare_above;
        let mut plain = cluster(nodes, &devices, depth);
        plain.set_plain(true);
        let a = play(&mut fast, nodes, gpus, &ops);
        let b = play(&mut plain, nodes, gpus, &ops);
        prop_assert_eq!(a, b);
        prop_assert_eq!(plain.stats().remembered, 0);
    }

    /// Running after every submission gives the same starts, in the same places, and the same
    /// plans as submitting everything first and running once.
    #[test]
    fn a_continued_pass_equals_one_pass(
        before in proptest::collection::vec(op(3), 0..12),
        jobs in proptest::collection::vec(
            (few_or_any(&[2, 8, 16], 1..33_u32), few_or_any(&[1, 8], 1..49_u64), 1..2000_i64, 1..4_u32, few_or_any(&[20, 50], 0..97_u32)),
            1..25,
        ),
        depth in 1..6_u32,
    ) {
        let result = |one_by_one: bool| {
            let mut s = cluster(3, &[96, 96], depth);
            s.compare_above = 0;
            let (_, now) = play(&mut s, 3, 2, &before);
            begin_again(&mut s);
            let mut starts = run(&mut s, now);
            for (i, (c, m, l, n, sh)) in jobs.iter().enumerate() {
                let res = Resources { min_nodes: *n, max_nodes: Some(*n), ntasks: Some(*n), ..cpus(*c, *m) };
                submit(&mut s, 5000 + i as u32, &with_gres(res, "shard", *sh), *l);
                if one_by_one {
                    starts.extend(run(&mut s, now));
                }
            }
            starts.extend(run(&mut s, now));
            (starts, s.planned().to_vec())
        };
        prop_assert_eq!(result(true), result(false));
    }

    /// It makes no difference if a pass is interrupted again and again.
    #[test]
    fn a_pass_in_pieces_equals_one_pass(
        ops in proptest::collection::vec(op(3), 1..60),
        depth in 1..6_u32,
        budget in 1..40_usize,
    ) {
        let mut whole = cluster(3, &[96, 96], depth);
        let mut pieces = whole.clone();
        let a = play(&mut whole, 3, 2, &ops);
        let b = play_with(&mut pieces, 3, 2, &ops, |s, now| run_in_pieces(s, now, budget));
        prop_assert_eq!(a, b);
        prop_assert_eq!(whole.planned(), pieces.planned());
    }

    /// The plan of a job depends only on the jobs ahead of it.
    #[test]
    fn later_jobs_do_not_change_earlier_plans(
        jobs in proptest::collection::vec((1..33_u32, 1..49_u64, 1..2000_i64), 2..25),
        cut in 1..24_usize,
    ) {
        let cut = cut.min(jobs.len() - 1);
        let plan = |n: usize| {
            let mut s = cluster(2, &[], 100);
            for (i, (c, m, l)) in jobs[..n].iter().enumerate() {
                submit(&mut s, i as u32 + 1, &cpus(*c, *m), *l);
            }
            let starts = run(&mut s, 0);
            let mut all: BTreeMap<u32, i64> = starts.iter().map(|s| (s.job.0, 0)).collect();
            all.extend(s.planned().iter().map(|(j, t)| (j.0, t.0)));
            all
        };
        let (short, long) = (plan(cut), plan(jobs.len()));
        for (job, at) in &short {
            prop_assert_eq!(long.get(job), Some(at));
        }
    }

    /// The job at the head of the queue starts no later than promised. Only a running job that
    /// overstays its limit moves the promise, and then the new one counts. That holds whatever
    /// is submitted behind it, whenever running jobs end, and in whatever order the ends are
    /// reported.
    #[test]
    fn the_first_job_waits_only_for_jobs_that_overstay(
        running in proptest::collection::vec((1..20_u32, 1..25_u64, few_or_any(&[500], 1..2000_i64)), 1..10),
        later in proptest::collection::vec((1..33_u32, 1..49_u64, 1..3000_i64), 1..40),
        // When a job ends: early by some part of its limit, in time, or late.
        ends in proptest::collection::vec(prop_oneof![1 => -9..0_i64, 2 => Just(0), 2 => 1..60_i64], 50),
        steps in proptest::collection::vec(1..300_i64, 40),
    ) {
        let mut s = cluster(1, &[], 1);
        // Limit and real end of the jobs that run.
        let mut live: BTreeMap<u32, (i64, i64)> = BTreeMap::new();
        let note = |s: &Scheduler, live: &mut BTreeMap<u32, (i64, i64)>, starts: &[Start], now: i64| {
            for st in starts {
                let limit = s.held[&st.job].until.0;
                let end = match ends[st.job.0 as usize % ends.len()] {
                    early if early < 0 => now + (limit - now) * (10 + early) / 10,
                    late => limit + late,
                };
                live.insert(st.job.0, (limit, end));
            }
        };
        for (i, (c, m, l)) in running.iter().enumerate() {
            submit(&mut s, i as u32 + 1, &cpus(*c, *m), *l);
        }
        let starts = run(&mut s, 0);
        note(&s, &mut live, &starts, 0);
        let Some(&(head, mut promised)) = s.planned().first() else { return Ok(()); };

        let mut now = 0;
        let mut later = (1000..).zip(later).zip(steps);
        let mut next_submit = 0;
        loop {
            // The next thing that happens: a job ends or another one is submitted.
            let end = live.iter().map(|(j, (_, end))| (*end, *j)).min();
            match end {
                Some((at, job)) if at <= next_submit => {
                    now = now.max(at);
                    live.remove(&job);
                    finish(&mut s, job, now);
                }
                _ => {
                    now = now.max(next_submit);
                    if let Some(((id, (c, m, l)), step)) = later.next() {
                        submit(&mut s, id, &cpus(c, m), l);
                        next_submit = now + step;
                    } else {
                        next_submit = i64::MAX;
                    }
                }
            }
            let starts = run(&mut s, now);
            note(&s, &mut live, &starts, now);
            if starts.iter().any(|s| s.job == head) {
                break;
            }
            prop_assert_eq!(s.planned()[0].0, head);
            if live.values().any(|(limit, _)| *limit <= now) {
                promised = promised.max(s.planned()[0].1);
            }
            prop_assert!(now < promised.0, "waits at {now}, promised {}", promised.0);
            prop_assert!(!live.is_empty() || next_submit < i64::MAX, "never started");
        }
    }

    /// A scheduler rebuilt from the running jobs, as after a restart, decides what the
    /// original would decide in its next full pass.
    #[test]
    fn a_rebuilt_scheduler_decides_the_same(
        jobs in proptest::collection::vec((1..33_u32, 1..49_u64, 1..2000_i64), 1..20),
        next in (1..33_u32, 1..49_u64, 1..2000_i64),
    ) {
        let mut s = cluster(2, &[], 100);
        for (i, (c, m, l)) in jobs.iter().enumerate() {
            submit(&mut s, i as u32 + 1, &cpus(*c, *m), *l);
        }
        let starts = run(&mut s, 0);
        let mut again = cluster(2, &[], 100);
        for st in &starts {
            again.hold(st.job, &st.alloc, Time(0), s.held[&st.job].until, None);
        }
        for (i, (c, m, l)) in jobs.iter().enumerate() {
            let id = i as u32 + 1;
            if !starts.iter().any(|s| s.job.0 == id) {
                submit(&mut again, id, &cpus(*c, *m), *l);
            }
        }
        begin_again(&mut s);
        prop_assert_eq!(run(&mut s, 0), run(&mut again, 0));
        prop_assert_eq!(s.planned(), again.planned());
        submit(&mut s, 999, &cpus(next.0, next.1), next.2);
        submit(&mut again, 999, &cpus(next.0, next.1), next.2);
        prop_assert_eq!(run(&mut s, 0), run(&mut again, 0));
    }
}
