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
    let mut t = Tenants::new(0);
    join(&mut t, A, false, 8);
    let start = Instant::now();
    let at = |n| start + Duration::from_secs(n);
    assert_eq!(t.deltas(at(0), &sample(100)), Deltas::new());
    let once = Energy {
        mj: 77,
        observed_us: 1_000_000,
    };
    let job_and_step = BTreeMap::from([(A, vec![(Some(StepId::Batch), once)])]);
    // A CPU-only launch repeats the inventory without changing ownership.
    t.device(0, 8, Path::new("/dev/null"));
    assert_eq!(t.deltas(at(1), &sample(177)), job_and_step);
    let mut overlap = sample(254);
    overlap.uses.push(Use {
        step: Some(StepId::Num(1)),
        ..overlap.uses[0]
    });
    let job_only = BTreeMap::from([(A, vec![(None, once)])]);
    assert_eq!(t.deltas(at(2), &overlap), job_only);
    assert_eq!(t.deltas(at(3), &sample(331)), job_only);
    // A guest joined and left between meter ticks. No part of that
    // interval can be billed even though the owner stayed the same.
    join(&mut t, B, true, 8);
    t.gone(B);
    assert_eq!(t.deltas(at(4), &sample(408)), Deltas::new());
    assert_eq!(t.deltas(at(5), &sample(485)), job_and_step);
    assert_eq!(t.deltas(at(6), &sample(17)), Deltas::new());
    assert_eq!(t.deltas(at(20), &sample(94)), Deltas::new());
    let mut outside = sample(170);
    outside.uses.push(Use {
        run: None,
        ..outside.uses[0]
    });
    assert_eq!(t.deltas(at(21), &outside), Deltas::new());
    assert_eq!(t.deltas(at(22), &sample(247)), Deltas::new());
    assert_eq!(t.deltas(at(23), &sample(324)), job_and_step);
    join(&mut t, B, true, 8);
    assert_eq!(t.deltas(at(24), &sample(401)), Deltas::new());
    t.gone(A);
    t.gone(B);
    for (guest, units) in [(false, 1), (true, 8)] {
        join(&mut t, A, guest, units);
        for n in 30..33 {
            assert_eq!(t.deltas(at(n), &sample(n)), Deltas::new());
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
    let mut t = Tenants::new(0);
    join(&mut t, A, false, 8);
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
