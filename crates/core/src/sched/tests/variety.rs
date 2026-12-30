//! Every kind of request on unequal nodes. The scheduler with its shortcuts must decide like
//! the one without, and a book-keeper that shares no code with either must find that every
//! job got what it asked for and that nothing was given out twice.

use std::collections::BTreeMap;

use proptest::prelude::*;
use proptest::sample::select;

use super::super::*;
use crate::cluster::{CountConfig, DeviceConfig};
use crate::spec::{GresReq, MemReq, Per};

const UNITS: u32 = 96;

fn gres(name: &str) -> Option<GresIdx> {
    let known = ["gpu", "shard", "lic"];
    let at = known.iter().position(|k| *k == name);
    at.map(|i| GresIdx(i as u8))
}

fn node_name(name: &str) -> Option<NodeIdx> {
    name.strip_prefix('n')?.parse().ok().map(NodeIdx)
}

fn node_configs() -> Vec<NodeConfig> {
    let gpu = |model: &str| DeviceConfig {
        kind: "gpu".into(),
        model: Some(model.into()),
        file: None,
        units: UNITS,
        shared_as: Some("shard".into()),
    };
    let lic = |model: &str, count| CountConfig {
        kind: "lic".into(),
        model: Some(model.into()),
        count,
    };
    let mut n = vec![
        NodeConfig::simple("n0", 16, 2, 16_384),
        NodeConfig::simple("n1", 8, 2, 65_536),
        NodeConfig::simple("n2", 4, 1, 8192),
    ];
    n[0].devices = vec![gpu("a"), gpu("b")];
    n[1].counts = vec![lic("a", 2), lic("b", 3)];
    n[2].devices = vec![gpu("a")];
    n[2].counts = vec![lic("a", 1)];
    n
}

/// Times at which some of the nodes are kept, in units of `second` milliseconds.
fn reservations(second: i64) -> Vec<Holder> {
    let kept = |name: &str, from: i64, until: i64, every: Option<i64>, nodes: &[u32]| {
        let period = Period {
            from: Time(from * second),
            until: Time(until * second),
            every: every.map(|e| Span(e * second)),
        };
        Holder {
            name: name.to_owned(),
            period,
            nodes: nodes.iter().copied().map(NodeIdx).collect(),
            maintenance: name == "repair",
            anywhere: false,
            licenses: Vec::new(),
            core_cnt: Vec::new(),
        }
    };
    vec![
        kept("once", 700, 2200, None, &[1, 2]),
        kept("again", 300, 500, Some(1900), &[0]),
        // Over the first one.
        kept("repair", 1500, 1700, None, &[1]),
    ]
}

fn cluster(depth: u32) -> Scheduler {
    cluster_with(depth, 1)
}

fn cluster_with(depth: u32, second: i64) -> Scheduler {
    let mut s = open_cluster(depth);
    s.set_reservations(reservations(second));
    s
}

/// Without reservations.
fn open_cluster(depth: u32) -> Scheduler {
    let configs = node_configs();
    let names = configs.iter().map(|c| c.name.clone()).collect();
    let all = (0..configs.len() as u32).map(NodeIdx).collect();
    let input = |cfg| NodeInput {
        cfg: Some(Arc::new(cfg)),
        caches: Vec::new(),
        usable: true,
    };
    let nodes: Vec<NodeInput> = configs.into_iter().map(input).collect();
    let part = PartitionConfig::simple("main", names);
    let mut s = Scheduler::new(
        &nodes,
        &[Some((part, all))],
        SelectBy::Core,
        true,
        depth,
        &gres,
        Time(0),
    );
    s.compare_above = 0;
    s
}

type Wish = (&'static str, Option<&'static str>, u32, Per);

fn request() -> impl Strategy<Value = Resources> {
    let mem = prop_oneof![
        1 => Just(None),
        2 => Just(Some(MemReq::WholeNode)),
        4 => select(vec![1024, 4096, 12_000]).prop_map(|m| Some(MemReq::PerNode(m))),
        4 => select(vec![256, 1024, 3000]).prop_map(|m| Some(MemReq::PerCpu(m))),
        1 => Just(Some(MemReq::PerGpu(5000))),
    ];
    let wishes: Vec<Vec<Wish>> = vec![
        vec![],
        vec![("gpu", None, 1, Per::Node)],
        vec![("gpu", None, 2, Per::Node)],
        vec![("gpu", Some("a"), 1, Per::Node)],
        vec![("gpu", None, 1, Per::Task)],
        vec![("shard", None, 30, Per::Node)],
        vec![("shard", Some("b"), 60, Per::Node)],
        vec![("shard", None, 20, Per::Task)],
        vec![("lic", None, 1, Per::Node)],
        vec![("lic", None, 3, Per::Node)],
        vec![("lic", Some("a"), 1, Per::Node)],
        vec![
            ("lic", Some("b"), 2, Per::Node),
            ("lic", Some("a"), 1, Per::Node),
        ],
        vec![("gpu", None, 1, Per::Node), ("lic", None, 1, Per::Node)],
    ];
    let wishes = prop_oneof![3 => Just(Vec::new()), 2 => select(wishes)];
    let flag = |often| proptest::bool::weighted(often);
    (
        prop_oneof![select(vec![1, 4, 8]), 1..30_u32],
        prop_oneof![select(vec![1, 2]), 1..8_u32],
        select(vec![
            (1, None),
            (1, Some(1)),
            (1, Some(1)),
            (1, Some(2)),
            (2, Some(2)),
        ]),
        mem,
        wishes,
        (flag(0.2), flag(0.15), flag(0.1), 0..3_u32),
        prop_oneof![8 => Just(None), 2 => select(vec![Some("once"), Some("again")])],
    )
        .prop_map(|(tasks, cpus, nodes, mem, wishes, flags, reservation)| {
            let (exclusive, one_thread_per_core, picky, node) = flags;
            let wish = |(kind, model, count, per): Wish| GresReq {
                kind: kind.into(),
                model: model.map(str::to_owned),
                count,
                per,
            };
            Resources {
                ntasks: Some(tasks),
                cpus_per_task: Some(cpus),
                min_nodes: nodes.0,
                max_nodes: nodes.1,
                mem,
                gres: wishes.into_iter().map(wish).collect(),
                exclusive,
                one_thread_per_core,
                nodelist: picky.then(|| format!("n{node}")).into_iter().collect(),
                reservation: reservation.map(str::to_owned),
                ..Resources::default()
            }
        })
}

/// Almost the same request. Shortcuts compare requests, so it matters most to get these right.
fn vary(res: &Resources, how: usize) -> Resources {
    let mut r = res.clone();
    let double = |n: &mut Option<u32>| *n = n.map(|n| n * 2);
    match how {
        0 => r.one_thread_per_core = !r.one_thread_per_core,
        1 => r.exclusive = !r.exclusive,
        2 => double(&mut r.cpus_per_task),
        3 => double(&mut r.ntasks),
        4 => (r.ntasks, r.cpus_per_task) = (r.cpus_per_task, r.ntasks),
        5 => r.mem = Some(MemReq::WholeNode),
        6 => r.nodelist = vec!["n0".into()],
        7 => r.gres.iter_mut().for_each(|g| g.count += 1),
        8 => r.gres.iter_mut().for_each(|g| g.model = Some("a".into())),
        9 => r.gres.iter_mut().for_each(|g| g.model = None),
        10 => r.gres.iter_mut().for_each(|g| g.per = Per::Task),
        11 => r.gres.iter_mut().for_each(|g| g.per = Per::Node),
        12 => r.reservation = r.reservation.is_none().then(|| "once".into()),
        _ => {}
    }
    r
}

#[derive(Clone, Debug)]
enum Op {
    Submit(Resources, i64, u32),
    /// The n-th running job ends early.
    Finish(usize),
    /// Time passes, and jobs that reach their limit end.
    Wait(i64),
    /// The n-th waiting job is cancelled.
    Cancel(usize),
    /// A node goes out of service or comes back. Jobs on it go on.
    Serve(u32, bool),
    /// It is said that it will be back any moment, or no longer.
    Expect(u32, bool),
}

fn op() -> impl Strategy<Value = Op> {
    let limit = prop_oneof![select(vec![100, 1000]), 1..2000_i64];
    let priority = prop_oneof![9 => Just(1_u32), 1 => 2..4_u32];
    let submit = (request(), limit, priority);
    prop_oneof![
        6 => submit.prop_map(|(r, l, p)| Op::Submit(r, l, p)),
        2 => any::<usize>().prop_map(Op::Finish),
        1 => (1..800_i64).prop_map(Op::Wait),
        1 => any::<usize>().prop_map(Op::Cancel),
        1 => (0..3_u32, any::<bool>()).prop_map(|(n, on)| Op::Serve(n, on)),
        1 => (0..3_u32, any::<bool>()).prop_map(|(n, on)| Op::Expect(n, on)),
    ]
}

/// A history in which most requests are variations of a few.
fn history(length: std::ops::Range<usize>) -> impl Strategy<Value = Vec<Op>> {
    let pool = proptest::collection::vec(request(), 1..4);
    let pick = proptest::option::weighted(0.8, (any::<usize>(), 0..18_usize));
    let ops = proptest::collection::vec((op(), pick), length);
    (pool, ops).prop_map(|(pool, ops)| {
        let varied = |(op, pick)| match (op, pick) {
            (Op::Submit(_, limit, priority), Some((n, how))) => {
                Op::Submit(vary(&pool[n % pool.len()], how), limit, priority)
            }
            (op, _) => op,
        };
        ops.into_iter().map(varied).collect()
    })
}

/// Queues a job unless it is impossible. Says whether it was queued.
fn submit(s: &mut Scheduler, id: u32, res: &Resources, limit: i64, priority: u32) -> bool {
    let main = PartIdx(0);
    let possible = s.check(main, res, Span(limit), false, &gres, &node_name);
    if possible.is_err() {
        return false;
    }
    s.enqueue(
        JobId(id),
        priority,
        &[main],
        res,
        Span(limit),
        false,
        None,
        Time(0),
        &gres,
        &node_name,
    );
    true
}

fn run(s: &mut Scheduler, now: i64) -> (Vec<Start>, Vec<Waiting>) {
    let (mut starts, mut waiting) = (Vec::new(), Vec::new());
    s.run(Time(now), usize::MAX, &mut starts, &mut waiting);
    (starts, waiting)
}

fn finish(s: &mut Scheduler, id: u32, now: i64) {
    for n in 0..3 {
        s.free_node(JobId(id), NodeIdx(n), Time(now));
    }
}

/// The job got what it asked for.
fn check_grant(res: &Resources, alloc: &Alloc) {
    let configs = node_configs();
    let nodes = alloc.nodes.len() as u32;
    assert!(nodes >= res.min_nodes && nodes <= res.max_nodes.unwrap_or(u32::MAX));
    assert_eq!(alloc.tasks(), res.ntasks.unwrap().max(res.min_nodes));
    for name in &res.nodelist {
        assert!(alloc.nodes.iter().any(|n| node_name(name) == Some(n.node)));
    }
    for n in &alloc.nodes {
        let cfg = &configs[n.node.idx()];
        let (cores, threads) = (n.cores.len() as u32, u32::from(cfg.threads_per_core));
        let usable = if res.one_thread_per_core { 1 } else { threads };
        assert!(cores * usable >= n.tasks * res.cpus_per_task.unwrap());
        assert_eq!(n.cpus, cores * threads);
        assert!(!res.exclusive || cores == cfg.cores());
        let want = |g: &GresReq| match g.per {
            Per::Task => g.count * n.tasks,
            Per::Node | Per::Job => g.count,
        };
        let gpus: u32 = (res.gres.iter().filter(|g| g.kind == "gpu"))
            .map(want)
            .sum();
        let mem = match res.mem {
            None | Some(MemReq::WholeNode) => cfg.mem_mb,
            Some(MemReq::PerNode(m)) => m,
            Some(MemReq::PerCpu(m)) => m * u64::from(n.cpus),
            Some(MemReq::PerGpu(m)) => m * u64::from(gpus),
        };
        assert_eq!(n.mem_mb, mem);
        for g in &res.gres {
            let right = |model: &Option<String>| g.model.is_none() || *model == g.model;
            let kind = gres(&g.kind).unwrap();
            let devices = n.devices.iter().filter(|d| {
                let is = d.kind == kind || (res.exclusive && g.kind == "shard");
                is && right(&cfg.devices[usize::from(d.device)].model)
            });
            let units: Vec<u32> = devices.map(|d| d.units).collect();
            let counts = n.counts.iter().filter(|c| c.kind == kind);
            match g.kind.as_str() {
                "gpu" => {
                    assert!(
                        units.iter().all(|u| *u == UNITS),
                        "a whole GPU is all of it"
                    );
                    let got = units.len() as u32;
                    assert!(got == want(g) || (res.exclusive && got > want(g)));
                }
                "shard" if res.exclusive => assert!(units.iter().any(|u| *u >= want(g))),
                "shard" => assert_eq!(units, [want(g)], "shares come from one GPU"),
                _ => {
                    let counts = counts.filter(|c| right(&cfg.counts[usize::from(c.item)].model));
                    assert_eq!(counts.map(|c| c.units).sum::<u32>(), want(g));
                }
            }
        }
    }
}

/// No node gives out more than it has.
fn check_nodes(running: &BTreeMap<u32, (i64, Alloc)>) {
    for (i, cfg) in node_configs().iter().enumerate() {
        let mut cores = BitSet::new();
        let mut mem = 0;
        let mut devices = vec![0; cfg.devices.len()];
        let mut counts = vec![0; cfg.counts.len()];
        let held = running.values().flat_map(|(_, a)| &a.nodes);
        for a in held.filter(|a| a.node.idx() == i) {
            assert!(!cores.intersects(&a.cores), "a core was given away twice");
            cores.union_with(&a.cores);
            mem += a.mem_mb;
            for d in &a.devices {
                devices[usize::from(d.device)] += d.units;
            }
            for c in &a.counts {
                counts[usize::from(c.item)] += c.units;
            }
        }
        assert!(cores.iter().all(|c| c < cfg.cores() as usize));
        assert!(mem <= cfg.mem_mb, "{mem} MB of {} on n{i}", cfg.mem_mb);
        assert!(devices.iter().all(|u| *u <= UNITS), "n{i}: {devices:?}");
        assert!(counts.iter().zip(&cfg.counts).all(|(u, c)| *u <= c.count));
    }
}

/// A job is where nobody else is expected, and nowhere but in its reservation if it has one.
fn check_reservation(res: &Resources, alloc: &Alloc, now: i64, limit: i64, second: i64) {
    let lasts = lasts(res, now, limit, second);
    for holder in reservations(second) {
        let name = &holder.name;
        let own = res.reservation.as_ref() == Some(name);
        for n in &alloc.nodes {
            let kept = holder.nodes.contains(&n.node);
            let next = holder.period.next(Time(now)).filter(|_| kept);
            let (from, until) = next.map_or((i64::MAX, i64::MAX), |(a, b)| (a.0, b.0));
            if own {
                let short = until - from <= 60_000;
                let least = limit.min(if short { 1000 } else { 60_000 });
                assert!(from <= now && now + least <= until, "not in {name}");
            } else {
                assert!(now + lasts <= from, "in the way of {name}");
            }
        }
    }
}

/// True if a job may start as far as its own reservation goes, if it has one.
fn is_on(res: &Resources, now: i64, limit: i64) -> bool {
    let own = |h: &Holder| res.reservation.as_ref() == Some(&h.name);
    let Some(holder) = reservations(1).into_iter().find(own) else {
        return true;
    };
    // They are all short, so they are used to the end, but for a last second.
    let next = holder.period.next(Time(now));
    next.is_some_and(|(from, until)| from.0 <= now && now + limit.min(1000) <= until.0)
}

/// True if a node is in service or will be back any moment.
fn is_there(s: &Scheduler, node: usize) -> bool {
    s.nodes[node].usable || s.nodes[node].expected
}

/// True if a job would not be refused for ever if the nodes that are out of service did not
/// exist.
fn could_run(s: &Scheduler, res: &Resources, limit: i64) -> bool {
    could_run_on(&|i| is_there(s, i), res, limit)
}

/// The same if there are only some nodes.
fn could_run_on(is_there: &dyn Fn(usize) -> bool, res: &Resources, limit: i64) -> bool {
    let mut configs = node_configs();
    let all: Vec<NodeIdx> = (0..configs.len() as u32).map(NodeIdx).collect();
    let left: Vec<NodeIdx> = all.into_iter().filter(|i| is_there(i.idx())).collect();
    let names = left.iter().map(|i| configs[i.idx()].name.clone()).collect();
    let part = PartitionConfig::simple("main", names);
    let mut nodes = Vec::new();
    for (i, cfg) in configs.drain(..).enumerate() {
        nodes.push(NodeInput {
            cfg: is_there(i).then(|| Arc::new(cfg)),
            caches: Vec::new(),
            usable: true,
        });
    }
    let parts = [Some((part, left))];
    let (by, memory, at) = (SelectBy::Core, true, Time(0));
    let mut rest = Scheduler::new(&nodes, &parts, by, memory, 1, &gres, at);
    rest.set_reservations(reservations(1));
    let main = PartIdx(0);
    let possible = rest.check(main, res, Span(limit), false, &gres, &node_name);
    possible.is_ok()
}

/// How long a job runs that starts now: its reservation may end before its limit.
fn lasts(res: &Resources, now: i64, limit: i64, second: i64) -> i64 {
    let own = |h: &Holder| res.reservation.as_ref() == Some(&h.name);
    let own = reservations(second).into_iter().find(own);
    let until = own.and_then(|h| h.period.next(Time(now)));
    until.map_or(limit, |(_, until)| limit.min(until.0 - now))
}

/// Plays the same history on several schedulers and lets them take the same decisions.
fn play(all: &mut [Scheduler], ops: &[Op], second: i64) -> i64 {
    let mut now = 0;
    let mut running: BTreeMap<u32, (i64, Alloc)> = BTreeMap::new();
    let mut asked = BTreeMap::new();
    for (id, op) in (1..).zip(ops) {
        let mut over: Vec<u32> = Vec::new();
        match op {
            Op::Submit(res, limit, priority) => {
                for s in &mut *all {
                    submit(s, id, res, *limit, *priority);
                }
                asked.insert(id, (res, *limit));
            }
            Op::Finish(n) => over.extend(running.keys().nth(n % running.len().max(1))),
            Op::Wait(d) => {
                now += d;
                let due = running.iter().filter(|(_, (until, _))| *until <= now);
                over.extend(due.map(|(id, _)| id));
                // A reservation may have begun or ended.
                for s in &mut *all {
                    s.pass.valid = false;
                }
            }
            Op::Cancel(n) => {
                let waiting: Vec<JobId> = all[0].queue.iter().map(|e| e.job).collect();
                if let Some(id) = waiting.get(n % waiting.len().max(1)) {
                    for s in &mut *all {
                        assert!(s.dequeue(*id));
                    }
                }
            }
            Op::Serve(n, on) => {
                for s in &mut *all {
                    s.set_usable(NodeIdx(*n), *on);
                }
            }
            Op::Expect(n, on) => {
                for s in &mut *all {
                    s.set_expected(NodeIdx(*n), *on);
                }
            }
        }
        for id in over {
            running.remove(&id);
            for s in &mut *all {
                finish(s, id, now);
            }
        }
        let decided = run(&mut all[0], now);
        for s in &mut all[1..] {
            assert_eq!(run(s, now), decided);
        }
        for s in &all[1..] {
            assert_eq!(s.planned(), all[0].planned());
        }
        for start in decided.0 {
            let (res, limit) = asked[&start.job.0];
            check_grant(res, &start.alloc);
            if !all[0].holders.is_empty() {
                check_reservation(res, &start.alloc, now, limit, second);
            }
            running.insert(
                start.job.0,
                (now + lasts(res, now, limit, second), start.alloc),
            );
        }
        check_nodes(&running);
    }
    now
}

#[test]
fn what_each_task_needs_adds_up() {
    let mut s = cluster(5);
    let with = |tasks, cpus, count, per| Resources {
        ntasks: Some(tasks),
        cpus_per_task: Some(cpus),
        max_nodes: Some(1),
        mem: Some(MemReq::PerNode(1024)),
        gres: vec![GresReq {
            kind: "lic".into(),
            model: None,
            count,
            per,
        }],
        ..Resources::default()
    };
    // Two of five are in use. Four tasks with one each have to wait, two tasks do not, even
    // though they have as many CPUs.
    submit(&mut s, 1, &with(2, 1, 2, Per::Node), 500, 1);
    submit(&mut s, 2, &with(4, 1, 1, Per::Task), 500, 1);
    submit(&mut s, 3, &with(2, 2, 1, Per::Task), 500, 1);
    let started: Vec<u32> = run(&mut s, 0).0.iter().map(|s| s.job.0).collect();
    assert_eq!(started, [1, 3]);
}

fn changed(res: &Resources, limit: i64, change: Change, more: u64) -> (Resources, i64) {
    let mut r = res.clone();
    let n = |n: u32| n + more as u32;
    match change {
        Change::Limit(l) => return (r, l.0 + more as i64 * 1000),
        Change::Memory(MemReq::PerNode(m)) => r.mem = Some(MemReq::PerNode(m + more)),
        Change::Memory(MemReq::PerCpu(m)) => r.mem = Some(MemReq::PerCpu(m + more)),
        Change::Memory(MemReq::PerGpu(m)) => r.mem = Some(MemReq::PerGpu(m + more)),
        Change::Memory(MemReq::WholeNode) => unreachable!("an amount"),
        Change::CpusPerTask(c) => r.cpus_per_task = Some(n(c)),
        Change::Tasks(t) => r.ntasks = Some(n(t)),
        Change::Nodes(c) => (r.min_nodes, r.max_nodes) = (n(c), Some(n(c))),
        Change::Gres(i, c) => r.gres[usize::from(i)].count = n(c),
        Change::Shared => r.exclusive = more > 0,
    }
    (r, limit)
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(2000))]

    /// The start that is explained is the planned one, and every change that is suggested
    /// works, but nothing that goes further.
    #[test]
    fn explanations_are_true(ops in history(1..40)) {
        // Limits in whole seconds, as jobs have them.
        let in_seconds = |op| match op {
            Op::Submit(res, limit, priority) => Op::Submit(res, limit * 1000, priority),
            Op::Wait(d) => Op::Wait(d * 1000),
            op => op,
        };
        let ops: Vec<Op> = ops.into_iter().map(in_seconds).collect();
        let mut all = [cluster_with(100, 1000)];
        let now = play(&mut all, &ops, 1000);
        let [s] = all;
        // What the next pass will do, if it starts from the head of the queue.
        let mut fresh = s.clone();
        fresh.pass.valid = false;
        let started = run(&mut fresh, now).0;
        for (id, op) in (1..).zip(&ops) {
            let Op::Submit(res, limit, priority) = op else { continue };
            let lookups: Lookups = (&gres, &node_name);
            let told = s.explain(JobId(id), res, Span(*limit), false, lookups, Time(now));
            if !s.is_queued(JobId(id)) {
                prop_assert_eq!(told, []);
                continue;
            }
            let [told] = &told[..] else { panic!("one partition") };
            if started.iter().any(|s| s.job == JobId(id)) {
                prop_assert_eq!(told.start.as_ref().unwrap().0, Time(now));
                continue;
            }
            let plan = fresh.planned().iter().find(|p| p.0 == JobId(id)).map(|p| p.1);
            prop_assert_eq!(told.start.as_ref().map(|s| s.0), plan);
            // There are 1700 seconds between one repair of n0 and the next. The other
            // reservations are over some day.
            let never = res.reservation.is_some() || *limit > 1_700_000;
            let again = res.reservation.as_deref() == Some("again");
            let away = !could_run(&s, res, *limit);
            prop_assert_eq!(told.blocked, away.then_some(Reason::ReqNodeNotAvail));
            let gone = |i| !is_there(&s, i) && told.missing.contains(&NodeIdx(i as u32));
            let back = |i| is_there(&s, i) || gone(i);
            prop_assert!(!away || could_run_on(&back, res, *limit), "{:?}", told.missing);
            let expects = s.nodes.iter().any(|n| !n.usable);
            let some_day = plan.is_some() || expects || never && !again;
            prop_assert!(some_day, "it could run some day");
            let mut turns = reservations(1000).into_iter().map(|h| h.period);
            let turn = plan.is_none_or(|at| turns.any(|p| p.turn(at - INSTANT) == Some(at)));
            prop_assert!(turn || !told.after.is_empty(), "a start is always the end of something");
            for change in &told.changes {
                for more in 0..2 {
                    let (res, limit) = changed(res, *limit, *change, more);
                    let mut again = s.clone();
                    again.dequeue(JobId(id));
                    let queued = submit(&mut again, id, &res, limit, *priority);
                    let starts = queued && run(&mut again, now).0.iter().any(|s| s.job == JobId(id));
                    prop_assert_eq!(starts, more == 0, "{:?} and {} more", change, more);
                }
            }
        }
    }

    /// Every job is told what it waits for: its reservation, nodes that are out of service or
    /// kept for others, or its turn, and one of these is next.
    #[test]
    fn reasons_are_true(depth in 1..5_u32, kept in any::<bool>(), ops in history(1..60)) {
        let cluster = if kept { cluster } else { open_cluster };
        let mut all = [cluster(depth)];
        let now = play(&mut all, &ops, 1);
        let [mut s] = all;
        let mut first = true;
        let waiting: Vec<Entry> = s.queue.iter().copied().collect();
        // Nothing runs here.
        let mut empty = cluster(depth);
        for n in 0..3 {
            empty.set_usable(NodeIdx(n), is_there(&s, n as usize));
        }
        for entry in &waiting {
            let Some(Op::Submit(res, limit, _)) = ops.get(entry.job.0 as usize - 1) else {
                panic!("a job without a request");
            };
            let main = PartIdx(0);
            let (gres, names) = (&gres, &node_name);
            let asked = (main, 0);
            let at = empty.estimate(asked, res, Span(*limit), false, gres, names, Time(now));
            let expected = if !is_on(res, now, *limit) {
                Reason::Reservation
            } else if !could_run(&s, res, *limit) {
                Reason::ReqNodeNotAvail
            } else if at.is_none_or(|(at, ..)| at > Time(now)) {
                Reason::NodesReserved
            } else if std::mem::take(&mut first) {
                Reason::Resources
            } else {
                Reason::Priority
            };
            prop_assert_eq!(entry.reason, expected, "job {}", entry.job);
        }
        prop_assert!(!s.is_stale());
        let away = (0..3).map(NodeIdx).filter(|n| !is_there(&s, n.idx()));
        prop_assert!(away.eq(s.out_of_service().iter().copied()));
        // Whoever misses nodes hears which: with them there would be room, and for a job of one
        // node each of them would do.
        let absent = waiting.iter().filter(|e| e.reason.is_for_absent_nodes());
        let reaches = s.reaches();
        prop_assert!(absent.clone().map(|e| e.job).eq(reaches.iter().map(|r| r.0)));
        for (entry, (_, list)) in absent.zip(&reaches) {
            let Some(Op::Submit(res, limit, _)) = ops.get(entry.job.0 as usize - 1) else {
                panic!("a job without a request");
            };
            prop_assert!(list.is_sorted());
            let gone = |i: usize| !is_there(&s, i) && list.contains(&NodeIdx(i as u32));
            if entry.reason == Reason::ReqNodeNotAvail {
                let back = |i| is_there(&s, i) || gone(i);
                prop_assert!(could_run_on(&back, res, *limit), "{:?}", list);
                let one = res.max_nodes == Some(1);
                for n in (0..3).filter(|i| one && gone(*i)) {
                    prop_assert!(could_run_on(&|i| i == n, res, *limit), "not on n{}", n);
                }
            }
        }
        let (starts, waiting) = run(&mut s, now);
        prop_assert!(starts.is_empty() && waiting.is_empty());
    }

    #[test]
    fn shortcuts_change_no_decision(depth in 1..5_u32, ops in history(1..60)) {
        let mut plain = cluster(depth);
        plain.set_plain(true);
        play(&mut [cluster(depth), plain], &ops, 1);
    }

    #[test]
    fn a_pass_can_be_continued_with_any_request(
        depth in 1..5_u32,
        before in history(0..12),
        jobs in proptest::collection::vec((request(), 1..2000_i64), 1..20),
    ) {
        let result = |one_by_one: bool| {
            let mut all = [cluster(depth)];
            let now = play(&mut all, &before, 1);
            let [mut s] = all;
            s.pass.valid = false;
            let (mut starts, _) = run(&mut s, now);
            for (id, (res, limit)) in (1000..).zip(&jobs) {
                submit(&mut s, id, res, *limit, 1);
                if one_by_one {
                    starts.extend(run(&mut s, now).0);
                }
            }
            starts.extend(run(&mut s, now).0);
            (starts, s.planned().to_vec())
        };
        prop_assert_eq!(result(true), result(false));
    }
}

/// Two partitions over the same nodes, one with limits of its own.
fn limited_cluster() -> Scheduler {
    let configs = node_configs();
    let names = configs.iter().map(|c| c.name.clone()).collect();
    let all: Vec<NodeIdx> = (0..configs.len() as u32).map(NodeIdx).collect();
    let input = |cfg| NodeInput {
        cfg: Some(Arc::new(cfg)),
        caches: Vec::new(),
        usable: true,
    };
    let nodes: Vec<NodeInput> = configs.into_iter().map(input).collect();
    let mut limited = PartitionConfig::simple("short", names);
    limited.max_time = Span(1000);
    limited.max_nodes = Some(1);
    limited.max_mem = Some(MemReq::PerNode(4096));
    let open = PartitionConfig::simple("main", limited.nodes.clone());
    let mut s = Scheduler::new(
        &nodes,
        &[Some((open, all.clone())), Some((limited, all))],
        SelectBy::Core,
        true,
        3,
        &gres,
        Time(0),
    );
    s.set_grace(Span(7));
    s
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(500))]

    /// What is remembered about a request must be what working it out again gives, whatever
    /// was remembered before, for any limit.
    #[test]
    fn a_remembered_request_equals_a_fresh_one(
        jobs in proptest::collection::vec(
            (request(), 0..2000_i64, any::<bool>(), 0..2_u16, proptest::option::of(0..12_usize)),
            1..30,
        ),
    ) {
        let mut s = limited_cluster();
        let mut before: Vec<Resources> = Vec::new();
        for (res, limit, one_client, part, again) in jobs {
            // Often ask what was asked before, or nearly that.
            let res = match again.filter(|_| !before.is_empty()) {
                Some(n) => vary(&before[n % before.len()], n),
                None => res,
            };
            before.push(res.clone());
            let ask = |s: &Scheduler| {
                s.shape(PartIdx(part), &res, Span(limit), one_client, &gres, &node_name)
            };
            let mut fresh = s.clone();
            fresh.templates.clear();
            let expected = ask(&fresh);
            prop_assert_eq!(ask(&s), expected.clone());
            s.learn(PartIdx(part), &res, one_client, &gres, &node_name);
            prop_assert!(s.templates.contains_key(&res));
            prop_assert_eq!(ask(&s), expected);
        }
    }
}
