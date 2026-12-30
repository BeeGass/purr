//! Stage-1 exhaustive BFS model checks, non-canonical restore checks, and property-based
//! conformance tests for Format-7 and operational resource books in `purr-core`.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use proptest::prelude::*;
use purr_core::acct::wckey::{WckeyBook, WckeyError, WckeyUsage};
use purr_core::dynamic_nodes::{
    DynamicNodeError, DynamicNodeEvent, DynamicNodeRecord, DynamicNodeState,
    apply as apply_dynamic_node,
};
use purr_core::ids::{JobId, NodeIdx};
use purr_core::machine::burst_buffer::{BbError, BbPhase, BurstBufferBook};
use purr_core::machine::power_save::{PowerSaveBook, PowerState};
use purr_core::sched::remote_license::RemoteLicenseBook;
use purr_core::time::{Span, Time};

const POOL_NAME: &str = "nvme";
const POOL_CAPACITY_GIB: u64 = 2;
const STATIC_NODE: &str = "n0";
const DYNAMIC_NODE: &str = "dyn1";
const POWER_NODE: NodeIdx = NodeIdx(0);
const SUSPEND_AFTER_SECS: i64 = 10;
const CLOCK_HORIZON_SECS: i64 = 30;
const CLOCK_QUANTUM_SECS: i64 = 5;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BurstOp {
    Reserve(u64),
    BeginStageIn,
    FinishStageIn(bool),
    BeginStageOut,
    FinishStageOut(bool),
    Teardown(bool),
}

fn apply_burst_op(book: &mut BurstBufferBook, job: JobId, op: BurstOp) -> Result<(), BbError> {
    match op {
        BurstOp::Reserve(gib) => book.reserve(job, POOL_NAME, gib),
        BurstOp::BeginStageIn => book.begin_stage_in(job),
        BurstOp::FinishStageIn(ok) => book.finish_stage_in(job, ok),
        BurstOp::BeginStageOut => book.begin_stage_out(job),
        BurstOp::FinishStageOut(ok) => book.finish_stage_out(job, ok),
        BurstOp::Teardown(force) => book.teardown(job, force),
    }
}

fn active_claimed_gib(book: &BurstBufferBook, jobs: &[JobId]) -> u64 {
    let mut claimed = 0_u64;
    for &job in jobs {
        if let Some(claim) = book.claim(job) {
            assert_eq!(claim.pool, POOL_NAME);
            assert!(claim.gib > 0 && claim.gib <= POOL_CAPACITY_GIB);
            assert_ne!(claim.phase, BbPhase::Released);
            claimed += claim.gib;
        }
    }
    claimed
}

fn check_burst_state_invariants(
    book: &BurstBufferBook,
    jobs: &[JobId],
) -> Result<(), Box<dyn std::error::Error>> {
    let claimed = active_claimed_gib(book, jobs);
    let free = book.free_gib(POOL_NAME);
    assert_eq!(
        free + claimed,
        POOL_CAPACITY_GIB,
        "burst-buffer capacity leak: free={free}, claimed={claimed}"
    );

    for &job in jobs {
        let before = book.clone();
        match book.claim(job).map(|c| (c.phase, c.gib)) {
            Some((BbPhase::StageOutFailed, gib)) => {
                let mut probe = before.clone();
                let res = probe.teardown(job, false);
                assert!(matches!(
                    res,
                    Err(BbError::InvalidPhase {
                        job: got,
                        phase: BbPhase::StageOutFailed,
                        ..
                    }) if got == job
                ));
                assert_eq!(probe, before, "refused teardown mutated burst-buffer state");
                assert_eq!(probe.claim(job).map(|c| c.gib), Some(gib));
            }
            Some((BbPhase::StageInFailed, gib)) => {
                let mut stage_out_probe = before.clone();
                assert!(matches!(
                    stage_out_probe.begin_stage_out(job),
                    Err(BbError::InvalidPhase {
                        job: got,
                        phase: BbPhase::StageInFailed,
                        ..
                    }) if got == job
                ));
                assert_eq!(stage_out_probe, before);

                let mut teardown_probe = before.clone();
                teardown_probe.teardown(job, false)?;
                assert_eq!(teardown_probe.claim(job), None);
                assert_eq!(teardown_probe.free_gib(POOL_NAME), free + gib);
            }
            Some((_, _)) => {
                let mut dup_probe = before.clone();
                assert_eq!(
                    dup_probe.reserve(job, POOL_NAME, 1),
                    Err(BbError::AlreadyReserved(job))
                );
                assert_eq!(dup_probe, before);
            }
            None => {
                let mut zero_probe = before.clone();
                assert!(matches!(
                    zero_probe.reserve(job, POOL_NAME, 0),
                    Err(BbError::InsufficientCapacity { want: 0, .. })
                ));
                assert_eq!(zero_probe, before);

                let mut unknown_probe = before.clone();
                assert!(matches!(
                    unknown_probe.reserve(job, "unconfigured", 1),
                    Err(BbError::InsufficientCapacity { free: 0, .. })
                ));
                assert_eq!(unknown_probe, before);

                if free < 1 {
                    let mut full_probe = before.clone();
                    assert!(matches!(
                        full_probe.reserve(job, POOL_NAME, 1),
                        Err(BbError::InsufficientCapacity {
                            want: 1,
                            free: 0,
                            ..
                        })
                    ));
                    assert_eq!(full_probe, before);
                }
            }
        }
    }
    Ok(())
}

#[test]
fn burst_buffer_exhaustive_bfs_conservation_and_fencing() -> Result<(), Box<dyn std::error::Error>>
{
    let jobs = [JobId(1), JobId(2)];
    let ops = [
        BurstOp::Reserve(1),
        BurstOp::Reserve(2),
        BurstOp::BeginStageIn,
        BurstOp::FinishStageIn(true),
        BurstOp::FinishStageIn(false),
        BurstOp::BeginStageOut,
        BurstOp::FinishStageOut(true),
        BurstOp::FinishStageOut(false),
        BurstOp::Teardown(false),
        BurstOp::Teardown(true),
    ];

    let mut initial = BurstBufferBook::default();
    initial.set_pool(POOL_NAME, POOL_CAPACITY_GIB);

    let mut queue = VecDeque::new();
    let mut visited = BTreeSet::new();
    let initial_key = (false, false, postcard::to_stdvec(&initial)?);
    visited.insert(initial_key);
    queue.push_back((false, false, initial));

    let mut reachable_states = 0_usize;
    let mut saw_stage_in_failed = 0_usize;
    let mut saw_stage_out_failed = 0_usize;
    let mut saw_forced_recovery = 0_usize;
    let mut saw_clean_stage_out_release = 0_usize;
    let mut saw_stage_in_failed_teardown = 0_usize;
    let mut saw_both_jobs_active = 0_usize;
    let mut saw_full_pool_reuse = 0_usize;

    while let Some((pool_was_full, emptied_after_full, book)) = queue.pop_front() {
        reachable_states += 1;
        check_burst_state_invariants(&book, &jobs)?;

        if book.claim(jobs[0]).is_some() && book.claim(jobs[1]).is_some() {
            saw_both_jobs_active += 1;
        }
        for job in jobs {
            if let Some(claim) = book.claim(job) {
                if claim.phase == BbPhase::StageInFailed {
                    saw_stage_in_failed += 1;
                }
                if claim.phase == BbPhase::StageOutFailed {
                    saw_stage_out_failed += 1;
                }
            }
        }

        for job in jobs {
            let prev_phase = book.claim(job).map(|c| c.phase);
            for op in ops {
                let mut next_book = book.clone();
                match apply_burst_op(&mut next_book, job, op) {
                    Ok(()) => {
                        if prev_phase == Some(BbPhase::StageOutFailed)
                            && op == BurstOp::Teardown(true)
                        {
                            saw_forced_recovery += 1;
                        }
                        if prev_phase == Some(BbPhase::StagingOut)
                            && op == BurstOp::FinishStageOut(true)
                        {
                            saw_clean_stage_out_release += 1;
                        }
                        if prev_phase == Some(BbPhase::StageInFailed)
                            && op == BurstOp::Teardown(false)
                        {
                            saw_stage_in_failed_teardown += 1;
                        }
                        if emptied_after_full && matches!(op, BurstOp::Reserve(_)) {
                            saw_full_pool_reuse += 1;
                        }

                        let next_free = next_book.free_gib(POOL_NAME);
                        let next_was_full = pool_was_full || next_free == 0;
                        let next_emptied =
                            emptied_after_full || (pool_was_full && next_free == POOL_CAPACITY_GIB);
                        let key = (
                            next_was_full,
                            next_emptied,
                            postcard::to_stdvec(&next_book)?,
                        );
                        if visited.insert(key) {
                            queue.push_back((next_was_full, next_emptied, next_book));
                        }
                    }
                    Err(_) => {
                        assert_eq!(
                            next_book, book,
                            "failed burst-buffer op {op:?} mutated book"
                        );
                    }
                }
            }
        }
    }

    assert!(reachable_states > 100);
    assert!(saw_stage_in_failed > 0);
    assert!(saw_stage_out_failed > 0);
    assert!(saw_forced_recovery > 0);
    assert!(saw_clean_stage_out_release > 0);
    assert!(saw_stage_in_failed_teardown > 0);
    assert!(saw_both_jobs_active > 0);
    assert!(saw_full_pool_reuse > 0);
    eprintln!(
        "BFS burst_buffer: states={reachable_states} stage_in_failed={saw_stage_in_failed} \
         stage_out_failed={saw_stage_out_failed} forced_recovery={saw_forced_recovery} \
         full_pool_reuse={saw_full_pool_reuse}"
    );
    Ok(())
}

#[test]
fn burst_buffer_non_canonical_restore_multistep() -> Result<(), Box<dyn std::error::Error>> {
    // Seed a valid restored snapshot directly in fenced phases (not replayed from empty).
    let mut seed = BurstBufferBook::default();
    seed.set_pool(POOL_NAME, POOL_CAPACITY_GIB);
    seed.reserve(JobId(11), POOL_NAME, 1)?;
    seed.begin_stage_in(JobId(11))?;
    seed.finish_stage_in(JobId(11), true)?;
    seed.begin_stage_out(JobId(11))?;
    seed.finish_stage_out(JobId(11), false)?;
    seed.reserve(JobId(12), POOL_NAME, 1)?;
    seed.begin_stage_in(JobId(12))?;
    seed.finish_stage_in(JobId(12), false)?;

    let wire = postcard::to_stdvec(&seed)?;
    let mut restored: BurstBufferBook = postcard::from_bytes(&wire)?;
    assert_eq!(restored.free_gib(POOL_NAME), 0);

    // Step 1: automatic teardown on StageOutFailed stays refused.
    assert!(matches!(
        restored.teardown(JobId(11), false),
        Err(BbError::InvalidPhase {
            phase: BbPhase::StageOutFailed,
            ..
        })
    ));
    // Step 2: stage-out on StageInFailed stays refused.
    assert!(matches!(
        restored.begin_stage_out(JobId(12)),
        Err(BbError::InvalidPhase {
            phase: BbPhase::StageInFailed,
            ..
        })
    ));
    // Step 3: release StageInFailed normally, force-release StageOutFailed, reuse full pool.
    restored.teardown(JobId(12), false)?;
    assert_eq!(restored.free_gib(POOL_NAME), 1);
    restored.teardown(JobId(11), true)?;
    assert_eq!(restored.free_gib(POOL_NAME), POOL_CAPACITY_GIB);
    restored.reserve(JobId(13), POOL_NAME, POOL_CAPACITY_GIB)?;
    assert_eq!(restored.free_gib(POOL_NAME), 0);
    let after_wire = postcard::to_stdvec(&restored)?;
    let roundtrip: BurstBufferBook = postcard::from_bytes(&after_wire)?;
    assert_eq!(roundtrip, restored);
    Ok(())
}

#[derive(Clone, Debug)]
struct ClusterPowerState {
    power: PowerSaveBook,
    records: Vec<DynamicNodeRecord>,
    now_secs: i64,
    expected_power: PowerState,
    expected_idle_since: Option<i64>,
    expected_runs: u32,
}

fn check_power_and_dynamic_invariants(st: &ClusterPowerState, static_names: &[String]) {
    assert_eq!(st.power.state(POWER_NODE), st.expected_power);
    let now = Time::from_secs(st.now_secs);
    let expected_eligible = st.expected_power == PowerState::Awake
        && st.expected_runs == 0
        && st
            .expected_idle_since
            .is_some_and(|since| st.now_secs - since >= SUSPEND_AFTER_SECS);
    assert_eq!(
        st.power.eligible_to_suspend(POWER_NODE, now),
        expected_eligible
    );

    if !expected_eligible {
        let mut suspend_probe = st.power.clone();
        assert!(!suspend_probe.begin_suspend(POWER_NODE, now));
        assert_eq!(suspend_probe, st.power);
    }

    // Static node name shadowing and empty names must always fail closed.
    let mut static_probe = st.records.clone();
    let shadow_event = DynamicNodeEvent::Join {
        name: STATIC_NODE.to_owned(),
        partitions: vec!["batch".to_owned()],
        cpus: 4,
        mem_mb: 8_192,
        at: now,
    };
    assert_eq!(
        apply_dynamic_node(&mut static_probe, static_names, &shadow_event),
        Err(DynamicNodeError::InvalidName(STATIC_NODE.to_owned()))
    );
    assert_eq!(static_probe, st.records);

    let mut empty_probe = st.records.clone();
    let empty_event = DynamicNodeEvent::Join {
        name: String::new(),
        partitions: vec!["batch".to_owned()],
        cpus: 4,
        mem_mb: 8_192,
        at: now,
    };
    assert_eq!(
        apply_dynamic_node(&mut empty_probe, static_names, &empty_event),
        Err(DynamicNodeError::InvalidName(String::new()))
    );
    assert_eq!(empty_probe, st.records);

    if let Some(rec) = st.records.first() {
        assert_eq!(rec.active_runs, st.expected_runs);
        if rec.active_runs > 0 {
            let mut evict_probe = st.records.clone();
            let res = apply_dynamic_node(
                &mut evict_probe,
                static_names,
                &DynamicNodeEvent::Evict {
                    name: DYNAMIC_NODE.to_owned(),
                },
            );
            if rec.state == DynamicNodeState::Draining {
                assert_eq!(
                    res,
                    Err(DynamicNodeError::Busy {
                        name: DYNAMIC_NODE.to_owned(),
                        active_runs: rec.active_runs,
                    })
                );
            } else {
                assert!(matches!(
                    res,
                    Err(DynamicNodeError::InvalidTransition { .. })
                ));
            }
            assert_eq!(evict_probe, st.records);
        }
        if rec.state != DynamicNodeState::Evicted {
            let mut dup_probe = st.records.clone();
            let dup_event = DynamicNodeEvent::Join {
                name: DYNAMIC_NODE.to_owned(),
                partitions: vec!["batch".to_owned()],
                cpus: 4,
                mem_mb: 8_192,
                at: now,
            };
            assert_eq!(
                apply_dynamic_node(&mut dup_probe, static_names, &dup_event),
                Err(DynamicNodeError::InvalidName(DYNAMIC_NODE.to_owned()))
            );
            assert_eq!(dup_probe, st.records);
        }
    }
}

fn push_if_new(
    queue: &mut VecDeque<ClusterPowerState>,
    visited: &mut BTreeSet<Vec<u8>>,
    next: ClusterPowerState,
) -> Result<(), Box<dyn std::error::Error>> {
    let key = postcard::to_stdvec(&(
        &next.power,
        &next.records,
        next.now_secs,
        next.expected_idle_since,
        next.expected_runs,
    ))?;
    if visited.insert(key) {
        queue.push_back(next);
    }
    Ok(())
}

#[test]
fn power_save_and_dynamic_nodes_exhaustive_bfs() -> Result<(), Box<dyn std::error::Error>> {
    // Disabled suspend threshold and unknown node always refuse suspension.
    let mut disabled = PowerSaveBook::new(Span::from_secs(0));
    disabled.set_runs(POWER_NODE, 0, Time::from_secs(0));
    assert!(!disabled.eligible_to_suspend(POWER_NODE, Time::from_secs(10_000)));
    assert!(!disabled.begin_suspend(POWER_NODE, Time::from_secs(10_000)));
    let enabled_only = PowerSaveBook::new(Span::from_secs(SUSPEND_AFTER_SECS));
    assert!(!enabled_only.eligible_to_suspend(NodeIdx(99), Time::from_secs(10_000)));

    let static_names = vec![STATIC_NODE.to_owned()];
    let mut initial_power = PowerSaveBook::new(Span::from_secs(SUSPEND_AFTER_SECS));
    initial_power.set_runs(POWER_NODE, 0, Time::from_secs(0));
    let initial = ClusterPowerState {
        power: initial_power,
        records: Vec::new(),
        now_secs: 0,
        expected_power: PowerState::Awake,
        expected_idle_since: Some(0),
        expected_runs: 0,
    };

    let mut queue = VecDeque::new();
    let mut visited = BTreeSet::new();
    push_if_new(&mut queue, &mut visited, initial)?;

    let mut reachable_states = 0_usize;
    let mut saw_busy_evict_refused = 0_usize;
    let mut saw_idle_suspend_refused_early = 0_usize;
    let mut saw_suspend_failed_fallback = 0_usize;
    let mut saw_suspended = 0_usize;
    let mut saw_resuming = 0_usize;
    let mut saw_resume_failed_fallback = 0_usize;
    let mut saw_full_resume_to_awake = 0_usize;
    let mut saw_evicted_after_drain = 0_usize;
    let mut saw_rejoined_after_evict = 0_usize;

    while let Some(st) = queue.pop_front() {
        reachable_states += 1;
        check_power_and_dynamic_invariants(&st, &static_names);

        if st.expected_power == PowerState::Awake
            && st.expected_runs == 0
            && st
                .expected_idle_since
                .is_some_and(|since| st.now_secs - since < SUSPEND_AFTER_SECS)
        {
            saw_idle_suspend_refused_early += 1;
        }
        if st.expected_power == PowerState::Suspended {
            saw_suspended += 1;
        }
        if st.expected_power == PowerState::Resuming {
            saw_resuming += 1;
        }
        if st
            .records
            .first()
            .is_some_and(|rec| rec.state == DynamicNodeState::Draining && rec.active_runs > 0)
        {
            saw_busy_evict_refused += 1;
        }

        let now = Time::from_secs(st.now_secs);
        let dyn_state = st.records.first().map(|r| r.state);

        // 1. Dynamic node lifecycle actions.
        if dyn_state.is_none() || dyn_state == Some(DynamicNodeState::Evicted) {
            let mut next = st.clone();
            let event = DynamicNodeEvent::Join {
                name: DYNAMIC_NODE.to_owned(),
                partitions: vec!["batch".to_owned()],
                cpus: 4,
                mem_mb: 8_192,
                at: now,
            };
            apply_dynamic_node(&mut next.records, &static_names, &event)?;
            if dyn_state == Some(DynamicNodeState::Evicted) {
                saw_rejoined_after_evict += 1;
            }
            push_if_new(&mut queue, &mut visited, next)?;
        }
        if dyn_state == Some(DynamicNodeState::Joining) {
            let mut next = st.clone();
            apply_dynamic_node(
                &mut next.records,
                &static_names,
                &DynamicNodeEvent::Activate {
                    name: DYNAMIC_NODE.to_owned(),
                },
            )?;
            push_if_new(&mut queue, &mut visited, next)?;
        }
        if matches!(
            dyn_state,
            Some(DynamicNodeState::Joining | DynamicNodeState::Active)
        ) {
            let mut next = st.clone();
            apply_dynamic_node(
                &mut next.records,
                &static_names,
                &DynamicNodeEvent::Drain {
                    name: DYNAMIC_NODE.to_owned(),
                },
            )?;
            push_if_new(&mut queue, &mut visited, next)?;
        }
        if dyn_state == Some(DynamicNodeState::Draining) && st.expected_runs == 0 {
            let mut next = st.clone();
            apply_dynamic_node(
                &mut next.records,
                &static_names,
                &DynamicNodeEvent::Evict {
                    name: DYNAMIC_NODE.to_owned(),
                },
            )?;
            saw_evicted_after_drain += 1;
            push_if_new(&mut queue, &mut visited, next)?;
        }
        if let Some(ds) = dyn_state
            && ds != DynamicNodeState::Evicted
        {
            for runs in [0_u32, 1_u32] {
                if runs == st.expected_runs {
                    continue;
                }
                let increasing = runs > st.expected_runs;
                if increasing
                    && (st.expected_power != PowerState::Awake || ds != DynamicNodeState::Active)
                {
                    continue;
                }
                let mut next = st.clone();
                apply_dynamic_node(
                    &mut next.records,
                    &static_names,
                    &DynamicNodeEvent::SetActiveRuns {
                        name: DYNAMIC_NODE.to_owned(),
                        runs,
                    },
                )?;
                next.power.set_runs(POWER_NODE, runs, now);
                next.expected_runs = runs;
                if runs == 0 {
                    next.expected_idle_since.get_or_insert(st.now_secs);
                } else {
                    next.expected_idle_since = None;
                }
                push_if_new(&mut queue, &mut visited, next)?;
            }
        }

        // 2. Power-save state machine actions.
        match st.expected_power {
            PowerState::Awake => {
                let mut next = st.clone();
                if next.power.begin_suspend(POWER_NODE, now) {
                    next.expected_power = PowerState::Suspending;
                    push_if_new(&mut queue, &mut visited, next)?;
                }
            }
            PowerState::Suspending => {
                for ok in [true, false] {
                    let mut next = st.clone();
                    next.power.finish_suspend(POWER_NODE, ok);
                    next.expected_power = if ok {
                        PowerState::Suspended
                    } else {
                        saw_suspend_failed_fallback += 1;
                        PowerState::Awake
                    };
                    push_if_new(&mut queue, &mut visited, next)?;
                }
            }
            PowerState::Suspended => {
                let mut next = st.clone();
                assert!(next.power.begin_resume(POWER_NODE));
                next.expected_power = PowerState::Resuming;
                push_if_new(&mut queue, &mut visited, next)?;
            }
            PowerState::Resuming => {
                for ok in [true, false] {
                    let mut next = st.clone();
                    next.power.finish_resume(POWER_NODE, ok, now);
                    if ok {
                        saw_full_resume_to_awake += 1;
                        next.expected_power = PowerState::Awake;
                        if next.expected_runs == 0 {
                            next.expected_idle_since = Some(st.now_secs);
                        }
                    } else {
                        saw_resume_failed_fallback += 1;
                        next.expected_power = PowerState::Suspended;
                    }
                    push_if_new(&mut queue, &mut visited, next)?;
                }
            }
        }

        // 3. Monotonic clock advance up to bounded horizon.
        if st.now_secs + CLOCK_QUANTUM_SECS <= CLOCK_HORIZON_SECS {
            let mut next = st;
            next.now_secs += CLOCK_QUANTUM_SECS;
            push_if_new(&mut queue, &mut visited, next)?;
        }
    }

    assert!(reachable_states > 100);
    assert!(saw_busy_evict_refused > 0);
    assert!(saw_idle_suspend_refused_early > 0);
    assert!(saw_suspend_failed_fallback > 0);
    assert!(saw_suspended > 0);
    assert!(saw_resuming > 0);
    assert!(saw_resume_failed_fallback > 0);
    assert!(saw_full_resume_to_awake > 0);
    assert!(saw_evicted_after_drain > 0);
    assert!(saw_rejoined_after_evict > 0);
    eprintln!(
        "BFS power_save+dynamic_nodes: states={reachable_states} busy_evict_refused={saw_busy_evict_refused} \
         suspend_fail={saw_suspend_failed_fallback} resume_fail={saw_resume_failed_fallback} \
         evicted={saw_evicted_after_drain} rejoined={saw_rejoined_after_evict}"
    );
    Ok(())
}

#[test]
fn dynamic_node_non_canonical_restore_multistep() -> Result<(), Box<dyn std::error::Error>> {
    let static_names = vec![STATIC_NODE.to_owned()];
    let seed = vec![DynamicNodeRecord {
        name: "dyn-restored".to_owned(),
        partitions: vec!["gpu".to_owned()],
        cpus: 8,
        mem_mb: 32_768,
        state: DynamicNodeState::Draining,
        active_runs: 2,
        registered_at: Time::from_secs(500),
    }];
    let wire = postcard::to_stdvec(&seed)?;
    let mut records: Vec<DynamicNodeRecord> = postcard::from_bytes(&wire)?;

    // Busy draining node refuses eviction across decreasing non-zero run counts.
    assert_eq!(
        apply_dynamic_node(
            &mut records,
            &static_names,
            &DynamicNodeEvent::Evict {
                name: "dyn-restored".to_owned(),
            },
        ),
        Err(DynamicNodeError::Busy {
            name: "dyn-restored".to_owned(),
            active_runs: 2,
        })
    );
    apply_dynamic_node(
        &mut records,
        &static_names,
        &DynamicNodeEvent::SetActiveRuns {
            name: "dyn-restored".to_owned(),
            runs: 1,
        },
    )?;
    assert_eq!(
        apply_dynamic_node(
            &mut records,
            &static_names,
            &DynamicNodeEvent::Evict {
                name: "dyn-restored".to_owned(),
            },
        ),
        Err(DynamicNodeError::Busy {
            name: "dyn-restored".to_owned(),
            active_runs: 1,
        })
    );
    apply_dynamic_node(
        &mut records,
        &static_names,
        &DynamicNodeEvent::SetActiveRuns {
            name: "dyn-restored".to_owned(),
            runs: 0,
        },
    )?;
    apply_dynamic_node(
        &mut records,
        &static_names,
        &DynamicNodeEvent::Evict {
            name: "dyn-restored".to_owned(),
        },
    )?;
    assert_eq!(records[0].state, DynamicNodeState::Evicted);
    // Re-join resets active_runs and enters Joining cleanly.
    apply_dynamic_node(
        &mut records,
        &static_names,
        &DynamicNodeEvent::Join {
            name: "dyn-restored".to_owned(),
            partitions: vec!["gpu".to_owned()],
            cpus: 8,
            mem_mb: 32_768,
            at: Time::from_secs(600),
        },
    )?;
    apply_dynamic_node(
        &mut records,
        &static_names,
        &DynamicNodeEvent::Activate {
            name: "dyn-restored".to_owned(),
        },
    )?;
    assert_eq!(records[0].state, DynamicNodeState::Active);
    assert_eq!(records[0].active_runs, 0);
    Ok(())
}

#[derive(Clone, Debug)]
enum RemoteLicOp {
    Sync {
        pool_idx: usize,
        quota: u32,
        advance_secs: i64,
    },
    Disconnect {
        pool_idx: usize,
    },
    Acquire {
        job_id: u32,
        pool_idx: usize,
        count: u32,
        ttl_secs: i64,
    },
    Release {
        job_id: u32,
        pool_idx: usize,
    },
    Expire {
        advance_secs: i64,
    },
}

fn remote_lic_op_strategy() -> impl Strategy<Value = RemoteLicOp> {
    prop_oneof![
        (0_usize..2, 0_u32..=8, -3_i64..=10).prop_map(|(pool_idx, quota, advance_secs)| {
            RemoteLicOp::Sync {
                pool_idx,
                quota,
                advance_secs,
            }
        }),
        (0_usize..2).prop_map(|pool_idx| RemoteLicOp::Disconnect { pool_idx }),
        (1_u32..=4, 0_usize..2, 0_u32..=5, 0_i64..=12).prop_map(
            |(job_id, pool_idx, count, ttl_secs)| RemoteLicOp::Acquire {
                job_id,
                pool_idx,
                count,
                ttl_secs,
            }
        ),
        (1_u32..=4, 0_usize..2)
            .prop_map(|(job_id, pool_idx)| RemoteLicOp::Release { job_id, pool_idx }),
        (-3_i64..=15).prop_map(|advance_secs| RemoteLicOp::Expire { advance_secs }),
    ]
}

#[test]
fn remote_license_non_canonical_over_quota_multistep() -> Result<(), Box<dyn std::error::Error>> {
    let mut seed = RemoteLicenseBook::default();
    seed.sync_pool("matlab", "lic:7000", 6, Time::from_secs(10));
    assert!(seed.acquire(JobId(1), "matlab", 3, Time::from_secs(100)));
    assert!(seed.acquire(JobId(2), "matlab", 3, Time::from_secs(120)));
    seed.mark_disconnected("matlab");
    seed.sync_pool("matlab", "lic:7000", 4, Time::from_secs(20));
    seed.mark_disconnected("matlab");

    let wire = postcard::to_stdvec(&seed)?;
    let mut book: RemoteLicenseBook = postcard::from_bytes(&wire)?;
    assert_eq!(book.leased("matlab"), 6);
    assert_eq!(book.available("matlab"), 0);
    assert!(!book.acquire(JobId(3), "matlab", 1, Time::from_secs(120)));

    // Reconnect with quota=5 (< leased=6): still zero free tokens.
    book.sync_pool("matlab", "lic:7000", 5, Time::from_secs(30));
    assert_eq!(book.available("matlab"), 0);
    // Expiry of JobId(1) frees 3, leaving 3 leased under quota 5 => 2 available.
    assert_eq!(
        book.expire_at(Time::from_secs(100)),
        vec![(JobId(1), "matlab".to_owned(), 3)]
    );
    assert_eq!(book.leased("matlab"), 3);
    assert_eq!(book.available("matlab"), 2);
    assert!(book.acquire(JobId(4), "matlab", 2, Time::from_secs(200)));
    assert_eq!(book.available("matlab"), 0);
    Ok(())
}

#[derive(Clone, Debug)]
enum WckeyOp {
    Add {
        user_idx: usize,
        key_idx: usize,
        make_default: bool,
    },
    Charge {
        user_idx: usize,
        key_idx: usize,
        cpu_secs: u128,
    },
    Resolve {
        user_idx: usize,
        key_idx: Option<usize>,
    },
}

fn wckey_op_strategy() -> impl Strategy<Value = WckeyOp> {
    prop_oneof![
        (0_usize..7, 0_usize..6, any::<bool>()).prop_map(|(user_idx, key_idx, make_default)| {
            WckeyOp::Add {
                user_idx,
                key_idx,
                make_default,
            }
        }),
        (0_usize..7, 0_usize..6, 0_u128..=1_000_000_000_u128).prop_map(
            |(user_idx, key_idx, cpu_secs)| WckeyOp::Charge {
                user_idx,
                key_idx,
                cpu_secs,
            }
        ),
        (0_usize..7, proptest::option::of(0_usize..6))
            .prop_map(|(user_idx, key_idx)| WckeyOp::Resolve { user_idx, key_idx }),
    ]
}

fn normalize_ref(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_whitespace) {
        return None;
    }
    Some(trimmed.to_ascii_lowercase())
}

#[test]
fn wckey_saturation_boundary_does_not_panic() -> Result<(), WckeyError> {
    let mut book = WckeyBook::default();
    book.add("alice", "gpu-train", true)?;
    book.charge("alice", "gpu-train", u128::MAX - 5)?;
    book.charge("alice", "gpu-train", 10)?;
    assert_eq!(
        book.usage("ALICE", " GPU-TRAIN "),
        WckeyUsage {
            jobs: 2,
            cpu_secs: u128::MAX,
        }
    );
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(2_000))]

    #[test]
    fn remote_license_book_proptest_conservation(
        ops in prop::collection::vec(remote_lic_op_strategy(), 1..=28)
    ) {
        let pools = ["matlab", "vcs"];
        let mut book = RemoteLicenseBook::default();
        let mut model_pools: BTreeMap<&str, (u32, bool)> = BTreeMap::new();
        let mut model_leases: BTreeMap<(JobId, &str), (u32, Time)> = BTreeMap::new();
        let mut clock_secs = 100_i64;

        for op in ops {
            match op {
                RemoteLicOp::Sync { pool_idx, quota, advance_secs } => {
                    clock_secs = (clock_secs + advance_secs).max(0);
                    let pool = pools[pool_idx];
                    book.sync_pool(pool, "lic-srv:7000", quota, Time::from_secs(clock_secs));
                    model_pools.insert(pool, (quota, true));
                }
                RemoteLicOp::Disconnect { pool_idx } => {
                    let pool = pools[pool_idx];
                    book.mark_disconnected(pool);
                    if let Some((_, connected)) = model_pools.get_mut(pool) {
                        *connected = false;
                    }
                }
                RemoteLicOp::Acquire { job_id, pool_idx, count, ttl_secs } => {
                    let job = JobId(job_id);
                    let pool = pools[pool_idx];
                    let expires = Time::from_secs(clock_secs + ttl_secs);
                    let leased_before: u32 = model_leases
                        .iter()
                        .filter(|((_, p), _)| *p == pool)
                        .map(|(_, (c, _))| *c)
                        .sum();
                    let can_grant = model_pools.get(pool).is_some_and(|&(quota, connected)| {
                        connected
                            && count > 0
                            && !model_leases.contains_key(&(job, pool))
                            && quota.saturating_sub(leased_before) >= count
                    });
                    let got = book.acquire(job, pool, count, expires);
                    prop_assert_eq!(got, can_grant);
                    if got {
                        model_leases.insert((job, pool), (count, expires));
                    }
                }
                RemoteLicOp::Release { job_id, pool_idx } => {
                    let job = JobId(job_id);
                    let pool = pools[pool_idx];
                    let expected = model_leases.remove(&(job, pool)).map_or(0, |(c, _)| c);
                    prop_assert_eq!(book.release(job, pool), expected);
                }
                RemoteLicOp::Expire { advance_secs } => {
                    clock_secs = (clock_secs + advance_secs).max(0);
                    let now = Time::from_secs(clock_secs);
                    let mut expected: Vec<(JobId, String, u32)> = model_leases
                        .iter()
                        .filter(|(_, (_, exp))| *exp <= now)
                        .map(|(&(job, pool), &(count, _))| (job, pool.to_owned(), count))
                        .collect();
                    model_leases.retain(|_, (_, exp)| *exp > now);
                    let mut got = book.expire_at(now);
                    got.sort();
                    expected.sort();
                    prop_assert_eq!(got, expected);
                }
            }

            // Global conservation and fail-closed invariants after every step.
            for pool in pools {
                let expected_leased: u32 = model_leases
                    .iter()
                    .filter(|((_, p), _)| *p == pool)
                    .map(|(_, (c, _))| *c)
                    .sum();
                prop_assert_eq!(book.leased(pool), expected_leased);
                let expected_avail = match model_pools.get(pool) {
                    Some(&(quota, true)) => quota.saturating_sub(expected_leased),
                    _ => 0,
                };
                prop_assert_eq!(book.available(pool), expected_avail);
                if model_pools.get(pool).is_some_and(|&(_, connected)| !connected) {
                    prop_assert_eq!(book.available(pool), 0);
                }
            }
        }

        let wire = postcard::to_stdvec(&book).map_err(|e| TestCaseError::fail(e.to_string()))?;
        let restored: RemoteLicenseBook =
            postcard::from_bytes(&wire).map_err(|e| TestCaseError::fail(e.to_string()))?;
        prop_assert_eq!(restored, book);
    }

    #[test]
    fn wckey_book_proptest_exact_conservation(
        ops in prop::collection::vec(wckey_op_strategy(), 1..=28)
    ) {
        let users = ["alice", "ALICE", " bob ", "carol", "", "  ", "bad user"];
        let keys = ["LLM-Train", "llm-train", "Eval", " INFER ", "", "two words"];

        let mut book = WckeyBook::default();
        let mut entries: BTreeSet<(String, String)> = BTreeSet::new();
        let mut defaults: BTreeMap<String, String> = BTreeMap::new();
        let mut pair_usage: BTreeMap<(String, String), (u64, u128)> = BTreeMap::new();
        let mut expected_jobs = 0_u64;
        let mut expected_cpu = 0_u128;

        for op in ops {
            match op {
                WckeyOp::Add { user_idx, key_idx, make_default } => {
                    let raw_u = users[user_idx];
                    let raw_k = keys[key_idx];
                    match (normalize_ref(raw_u), normalize_ref(raw_k)) {
                        (Some(u), Some(k)) => {
                            let id = book
                                .add(raw_u, raw_k, make_default)
                                .map_err(|e| TestCaseError::fail(e.to_string()))?;
                            prop_assert_eq!(id.user.as_str(), u.as_str());
                            prop_assert_eq!(id.name.as_str(), k.as_str());
                            entries.insert((u.clone(), k.clone()));
                            if make_default {
                                defaults.insert(u, k);
                            }
                        }
                        _ => {
                            prop_assert!(matches!(
                                book.add(raw_u, raw_k, make_default),
                                Err(WckeyError::InvalidName(_))
                            ));
                        }
                    }
                }
                WckeyOp::Charge { user_idx, key_idx, cpu_secs } => {
                    let raw_u = users[user_idx];
                    let raw_k = keys[key_idx];
                    match (normalize_ref(raw_u), normalize_ref(raw_k)) {
                        (Some(u), Some(k)) => {
                            let pair = (u, k);
                            if entries.contains(&pair) {
                                book.charge(raw_u, raw_k, cpu_secs)
                                    .map_err(|e| TestCaseError::fail(e.to_string()))?;
                                let slot = pair_usage.entry(pair).or_insert((0, 0));
                                slot.0 += 1;
                                slot.1 += cpu_secs;
                                expected_jobs += 1;
                                expected_cpu += cpu_secs;
                            } else {
                                prop_assert!(matches!(
                                    book.charge(raw_u, raw_k, cpu_secs),
                                    Err(WckeyError::NotFound(_))
                                ));
                            }
                        }
                        _ => {
                            prop_assert!(matches!(
                                book.charge(raw_u, raw_k, cpu_secs),
                                Err(WckeyError::InvalidName(_))
                            ));
                        }
                    }
                }
                WckeyOp::Resolve { user_idx, key_idx } => {
                    let raw_u = users[user_idx];
                    let req = key_idx.map(|idx| keys[idx]);
                    let expected = match normalize_ref(raw_u) {
                        None => None,
                        Some(u) => match req {
                            Some(raw_k) => normalize_ref(raw_k)
                                .filter(|k| entries.contains(&(u.clone(), k.clone()))),
                            None => defaults.get(&u).cloned(),
                        },
                    };
                    prop_assert_eq!(book.resolve(raw_u, req), expected);
                }
            }

            // Exact conservation across report_by_key and per-pair usage.
            let report = book.report_by_key();
            let total_jobs: u64 = report.values().map(|u| u.jobs).sum();
            let total_cpu: u128 = report.values().map(|u| u.cpu_secs).sum();
            prop_assert_eq!(total_jobs, expected_jobs);
            prop_assert_eq!(total_cpu, expected_cpu);

            let mut expected_by_key: BTreeMap<String, WckeyUsage> = BTreeMap::new();
            for ((u, k), &(jobs, cpu_secs)) in &pair_usage {
                prop_assert_eq!(book.usage(u, k), WckeyUsage { jobs, cpu_secs });
                let acc = expected_by_key.entry(k.clone()).or_default();
                acc.jobs += jobs;
                acc.cpu_secs += cpu_secs;
            }
            prop_assert_eq!(report, expected_by_key);
        }

        let wire = postcard::to_stdvec(&book).map_err(|e| TestCaseError::fail(e.to_string()))?;
        let restored: WckeyBook =
            postcard::from_bytes(&wire).map_err(|e| TestCaseError::fail(e.to_string()))?;
        prop_assert_eq!(restored, book);
    }
}
