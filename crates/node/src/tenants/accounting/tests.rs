use std::time::Duration;

use super::*;
use crate::cards::{Card, Use};
use crate::proto::{Facts, HeldCard};
use purr_core::ids::JobId;

const A: Run = Run {
    job: JobId(4),
    attempt: 0,
};
const B: Run = Run {
    job: JobId(4),
    attempt: 1,
};

fn join(t: &mut Tenants, run: Run, guest: bool, units: u32) {
    let facts = Facts {
        guest,
        cards: vec![HeldCard {
            device: 0,
            units,
            of: 8,
            file: "/dev/null".into(),
        }],
        ..Facts::default()
    };
    t.join(run, &facts, Path::new("/unread"));
    t.runs.get_mut(&run).unwrap().watching.measured = true;
}

fn sample(mj: u64) -> Sample {
    Sample {
        cards: vec![Some(Card {
            by_process: true,
            energy_mj: Some(mj),
            ..Card::default()
        })],
        uses: vec![Use {
            card: 0,
            run: Some(A),
            step: Some(StepId::Batch),
            used_mb: 32,
            busy: Some(72),
        }],
    }
}

#[test]
fn energy_needs_two_consecutive_exclusive_readings() {
    let (mut t, start) = setup(&[(A, false, 8)]);
    assert_eq!(t.deltas(at(start, 0), &sample(100)), Deltas::new());
    let job_and_step = delta_map(A, Some(StepId::Batch), 77);
    // A CPU-only launch repeats the inventory without changing ownership.
    t.device(0, 8, Path::new("/dev/null"));
    assert_eq!(t.deltas(at(start, 1), &sample(177)), job_and_step);
    let mut overlap = sample(254);
    overlap.uses.push(Use {
        step: Some(StepId::Num(1)),
        ..overlap.uses[0]
    });
    let job_only = delta_map(A, None, 77);
    assert_eq!(t.deltas(at(start, 2), &overlap), job_only);
    assert_eq!(t.deltas(at(start, 3), &sample(331)), job_only);
    // A guest joined and left between meter ticks. No part of that
    // interval can be billed even though the owner stayed the same.
    join(&mut t, B, true, 8);
    t.gone(B);
    assert_eq!(t.deltas(at(start, 4), &sample(408)), Deltas::new());
    assert_eq!(t.deltas(at(start, 5), &sample(485)), job_and_step);
    assert_eq!(t.deltas(at(start, 6), &sample(17)), Deltas::new());
    assert_eq!(t.deltas(at(start, 20), &sample(94)), Deltas::new());
    let mut outside = sample(170);
    outside.uses.push(Use {
        run: None,
        ..outside.uses[0]
    });
    assert_eq!(t.deltas(at(start, 21), &outside), Deltas::new());
    assert_eq!(t.deltas(at(start, 22), &sample(247)), Deltas::new());
    assert_eq!(t.deltas(at(start, 23), &sample(324)), job_and_step);
    join(&mut t, B, true, 8);
    assert_eq!(t.deltas(at(start, 24), &sample(401)), Deltas::new());
    t.gone(A);
    t.gone(B);
    for (guest, units) in [(false, 1), (true, 8)] {
        join(&mut t, A, guest, units);
        for n in 30..33 {
            assert_eq!(t.deltas(at(start, n), &sample(n)), Deltas::new());
        }
        t.gone(A);
    }
}

#[test]
fn process_attribution_excludes_other_steps_and_foreign_jobs() {
    assert_eq!(step(Path::new("step_batch")), Some(StepId::Batch));
    assert_eq!(step(Path::new("step_12/descendant")), Some(StepId::Num(12)));
    for other in ["step_12bad", "step_001", "extern/step_batch", "files", ""] {
        assert_eq!(step(Path::new(other)), None);
    }
    let (t, _) = setup(&[(A, false, 8)]);
    let mut s = sample(0);
    let p = s.uses[0];
    s.uses.extend([
        Use {
            busy: Some(58),
            ..p
        },
        Use {
            step: Some(StepId::Num(1)),
            busy: None,
            ..p
        },
        Use { run: Some(B), ..p },
        Use { step: None, ..p },
    ]);
    let got = steps(&s, A, &t.runs[&A]);
    assert_eq!(got.len(), 2);
    assert_eq!((got[0].1[0].busy, got[0].1[0].used_mb), (Some(100), 64));
    assert_eq!((got[1].1[0].busy, got[1].1[0].used_mb), (None, 32));
}

const C: Run = Run {
    job: JobId(5),
    attempt: 0,
};

fn shared_sample(mj: u64, by_process: bool, uses: Vec<Use>) -> Sample {
    Sample {
        cards: vec![Some(Card {
            by_process,
            energy_mj: Some(mj),
            ..Card::default()
        })],
        uses,
    }
}

fn proc_use(run: Option<Run>, step: Option<StepId>, used_mb: u64, busy: Option<u8>) -> Use {
    Use {
        card: 0,
        run,
        step,
        used_mb,
        busy,
    }
}

fn setup(members: &[(Run, bool, u32)]) -> (Tenants, Instant) {
    let mut t = Tenants::new(0);
    for &(run, guest, units) in members {
        join(&mut t, run, guest, units);
    }
    (t, Instant::now())
}

fn at(start: Instant, secs: u64) -> Instant {
    start + Duration::from_secs(secs)
}

fn delta_map(run: Run, step: Option<StepId>, mj: u64) -> Deltas {
    BTreeMap::from([(
        run,
        vec![(
            step,
            Energy {
                mj,
                observed_us: 1_000_000,
            },
        )],
    )])
}

#[test]
fn single_shard_job_gets_proportional_delta() {
    let (mut t, start) = setup(&[(A, false, 2)]);
    let s = |mj| {
        shared_sample(
            mj,
            true,
            vec![proc_use(Some(A), Some(StepId::Batch), 1024, Some(60))],
        )
    };
    // Exclusive deltas() refuses partial-card allocations.
    assert_eq!(t.deltas(at(start, 0), &s(100)), Deltas::new());
    assert_eq!(t.shared_deltas(at(start, 0), &s(100)), Deltas::new());
    assert_eq!(t.deltas(at(start, 1), &s(220)), Deltas::new());
    assert_eq!(
        t.shared_deltas(at(start, 1), &s(220)),
        delta_map(A, Some(StepId::Batch), 120)
    );
    // Step change across endpoints clears step id while keeping job energy.
    let s_step1 = shared_sample(
        300,
        true,
        vec![proc_use(Some(A), Some(StepId::Num(1)), 1024, Some(60))],
    );
    assert_eq!(
        t.shared_deltas(at(start, 2), &s_step1),
        delta_map(A, None, 80)
    );
}

#[test]
fn two_concurrent_shard_jobs_split_delta_three_to_one_conserved() {
    let (mut t, start) = setup(&[(A, false, 4), (B, false, 4)]);
    let s = |mj| {
        shared_sample(
            mj,
            true,
            vec![
                proc_use(Some(A), Some(StepId::Batch), 1000, Some(75)),
                proc_use(Some(B), Some(StepId::Num(1)), 1000, Some(25)),
            ],
        )
    };
    assert_eq!(t.shared_deltas(at(start, 0), &s(1000)), Deltas::new());
    let got = t.shared_deltas(at(start, 1), &s(1200));
    assert_eq!(got[&A], delta_map(A, Some(StepId::Batch), 150)[&A]);
    assert_eq!(got[&B], delta_map(B, Some(StepId::Num(1)), 50)[&B]);
    // Odd delta floors cleanly with sum <= delta.
    let odd = t.shared_deltas(at(start, 2), &s(1301));
    let (a_mj, b_mj) = (odd[&A][0].1.mj, odd[&B][0].1.mj);
    assert_eq!((a_mj, b_mj), (75, 25));
    assert!(a_mj + b_mj <= 101);
}

#[test]
fn stranger_pid_discounts_weight_and_conserves_energy() {
    let (mut t, start) = setup(&[(A, false, 8)]);
    // Baseline matching physical-gpu-rtx6000.json: job busy=98/2500MB, stranger busy=0/500MB.
    let base = shared_sample(
        500,
        true,
        vec![
            proc_use(Some(A), Some(StepId::Num(0)), 2500, Some(98)),
            proc_use(None, None, 500, Some(0)),
        ],
    );
    assert_eq!(t.deltas(at(start, 0), &base), Deltas::new());
    assert_eq!(t.shared_deltas(at(start, 0), &base), Deltas::new());

    // (tick, mj, job_mem, job_busy, stranger_mem, stranger_busy, expected_mj)
    let cases = [
        (1, 600, 2500, Some(98), 500, Some(0), 100), // RTX baseline: stranger busy=0.
        (2, 720, 2500, Some(98), 500, None, 100),    // Mode 2 memory share (2500/3000).
        (3, 820, 2500, Some(98), 500, Some(2), 98),  // Mode 1 compute share (98/100).
        (4, 921, 0, Some(0), 0, Some(0), 50),        // Mode 3 equal fallback.
    ];
    for (tick, mj, j_mem, j_busy, s_mem, s_busy, expected) in cases {
        let s = shared_sample(
            mj,
            true,
            vec![
                proc_use(Some(A), Some(StepId::Num(0)), j_mem, j_busy),
                proc_use(None, None, s_mem, s_busy),
            ],
        );
        let got = t.shared_deltas(at(start, tick), &s)[&A][0].1.mj;
        assert!(got <= 100);
        assert_eq!(got, expected, "tick {tick}");
    }
}

#[test]
fn mid_interval_arrival_guest_reset_and_stale_gap_get_zero() {
    let (mut t, start) = setup(&[(A, false, 2)]);
    let s_a = |mj| {
        shared_sample(
            mj,
            true,
            vec![proc_use(Some(A), Some(StepId::Batch), 100, Some(50))],
        )
    };
    assert_eq!(t.shared_deltas(at(start, 0), &s_a(100)), Deltas::new());

    // B (eligible shard) and C (guest) join before tick 1: neither B nor C is billed on tick 1.
    // A keeps its discounted share (50 / 100 = 50% of 100 mJ).
    join(&mut t, B, false, 2);
    join(&mut t, C, true, 2);
    let s_abc = |mj| {
        shared_sample(
            mj,
            true,
            vec![
                proc_use(Some(A), Some(StepId::Batch), 100, Some(50)),
                proc_use(Some(B), Some(StepId::Batch), 100, Some(30)),
                proc_use(Some(C), Some(StepId::Batch), 100, Some(20)),
            ],
        )
    };
    let tick1 = t.shared_deltas(at(start, 1), &s_abc(200));
    assert_eq!(tick1[&A][0].1.mj, 50);
    assert!(!tick1.contains_key(&B));
    assert!(!tick1.contains_key(&C));

    // Tick 2: A and B are continuously active; guest C stays discounted and unbilled.
    let tick2 = t.shared_deltas(at(start, 2), &s_abc(300));
    assert_eq!((tick2[&A][0].1.mj, tick2[&B][0].1.mj), (50, 30));
    assert!(!tick2.contains_key(&C));

    // Counter reset (after < before) yields zero for everyone, then recovers.
    assert_eq!(t.shared_deltas(at(start, 3), &s_abc(50)), Deltas::new());
    let tick4 = t.shared_deltas(at(start, 4), &s_abc(150));
    assert_eq!((tick4[&A][0].1.mj, tick4[&B][0].1.mj), (50, 30));

    // Stale gap (> 5s) yields zero for everyone, then recovers.
    assert_eq!(t.shared_deltas(at(start, 10), &s_abc(250)), Deltas::new());
    let tick11 = t.shared_deltas(at(start, 11), &s_abc(350));
    assert_eq!((tick11[&A][0].1.mj, tick11[&B][0].1.mj), (50, 30));
}

#[test]
fn exclusive_to_shared_to_exclusive_never_double_bills_and_excludes_caps() {
    let (mut t, start) = setup(&[(A, false, 8)]);
    let s_only_a = |mj| {
        shared_sample(
            mj,
            true,
            vec![proc_use(Some(A), Some(StepId::Batch), 100, Some(80))],
        )
    };
    let s_stranger = |mj| {
        shared_sample(
            mj,
            true,
            vec![
                proc_use(Some(A), Some(StepId::Batch), 100, Some(80)),
                proc_use(None, None, 100, Some(20)),
            ],
        )
    };
    assert_eq!(t.deltas(at(start, 0), &s_only_a(100)), Deltas::new());
    assert_eq!(t.shared_deltas(at(start, 0), &s_only_a(100)), Deltas::new());
    // Exclusive tick: deltas bills 100, shared_deltas emits nothing.
    assert_eq!(t.deltas(at(start, 1), &s_only_a(200))[&A][0].1.mj, 100);
    assert_eq!(t.shared_deltas(at(start, 1), &s_only_a(200)), Deltas::new());
    // Stranger enters: transition tick establishes shared baseline without billing.
    assert_eq!(t.deltas(at(start, 2), &s_stranger(300)), Deltas::new());
    assert_eq!(
        t.shared_deltas(at(start, 2), &s_stranger(300)),
        Deltas::new()
    );
    // Second shared tick bills A 80 mJ via shared_deltas only.
    assert_eq!(t.deltas(at(start, 3), &s_stranger(400)), Deltas::new());
    assert_eq!(
        t.shared_deltas(at(start, 3), &s_stranger(400))[&A][0].1.mj,
        80
    );
    // Stranger exits: transition tick establishes exclusive baseline without double-billing.
    assert_eq!(t.deltas(at(start, 4), &s_only_a(500)), Deltas::new());
    assert_eq!(t.shared_deltas(at(start, 4), &s_only_a(500)), Deltas::new());
    // Subsequent exclusive tick bills via deltas only.
    assert_eq!(t.deltas(at(start, 5), &s_only_a(600))[&A][0].1.mj, 100);
    assert_eq!(t.shared_deltas(at(start, 5), &s_only_a(600)), Deltas::new());

    // /dev/nvidia-caps device files are excluded from shared attribution.
    let mut caps = Tenants::new(0);
    let facts = Facts {
        cards: vec![HeldCard {
            device: 0,
            units: 2,
            of: 8,
            file: "/dev/nvidia-caps/nvidia-cap12".into(),
        }],
        ..Facts::default()
    };
    caps.join(A, &facts, Path::new("/unread"));
    caps.runs.get_mut(&A).unwrap().watching.measured = true;
    assert_eq!(
        caps.shared_deltas(at(start, 0), &s_only_a(100)),
        Deltas::new()
    );
    assert_eq!(
        caps.shared_deltas(at(start, 1), &s_only_a(200)),
        Deltas::new()
    );

    // Departing shared co-tenant mid-interval resets shared baseline so survivor is never billed
    // for the departed co-tenant's burned energy.
    let (mut pair, _) = setup(&[(A, false, 4), (B, false, 4)]);
    let s_ab = |mj| {
        shared_sample(
            mj,
            true,
            vec![
                proc_use(Some(A), Some(StepId::Batch), 100, Some(10)),
                proc_use(Some(B), Some(StepId::Batch), 100, Some(90)),
            ],
        )
    };
    assert_eq!(
        pair.shared_deltas(at(start, 0), &s_ab(1_000)),
        Deltas::new()
    );
    // B exits after burning 90% of [t=0, t=0.99s] energy; t=1s must re-baseline cleanly.
    pair.gone(B);
    assert_eq!(
        pair.shared_deltas(at(start, 1), &s_only_a(2_000)),
        Deltas::new()
    );
    assert_eq!(
        pair.shared_deltas(at(start, 2), &s_only_a(2_100))[&A][0]
            .1
            .mj,
        100
    );
}
