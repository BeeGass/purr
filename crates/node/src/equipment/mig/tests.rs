use super::transaction::{Board, Compute, Created, Hardware, Instance, free};
use super::*;
use purr_core::ids::JobId;

const GPU: &str = "GPU-00000000-0000-0000-0000-000000000001";

fn id(n: u32) -> String {
    format!("MIG-00000000-0000-0000-0000-{n:012x}")
}

fn plan() -> Plan {
    Plan {
        gpu: GPU.into(),
        name: "tiny".into(),
        slots: (0..2).map(|start| Slot { profile: 19, start }).collect(),
        keep: vec![id(9)],
    }
}

fn grant(n: u32) -> Generation {
    Generation {
        owner: format!("{n:032x}"),
        run: Run {
            job: JobId(21),
            attempt: n,
        },
        boot: super::super::boot().unwrap(),
    }
}

fn target(n: u32) -> Device {
    Device {
        owner: grant(n).owner,
        layout: "tiny".into(),
        ..free()
    }
}

fn row(start: u32) -> Instance {
    Instance {
        id: 7 + start,
        slot: Slot { profile: 19, start },
        size: 1,
        compute: Some(Compute {
            id: 0,
            uuid: id(7 + start),
        }),
    }
}

// GUARDRAIL-ALLOW(DESIGN-BOOL-STATE-MATRIX): owner=API-DESIGN reason=orthogonal flags (no_receipt, wrong_ci, lost_delete_reply)
#[derive(Default)]
struct Fake {
    board: Board,
    no_receipt: bool,
    wrong_ci: bool,
    partial: Option<u32>,
    lost_delete_reply: bool,
    removals: Vec<(u32, Option<u32>)>,
}

impl Fake {
    fn new() -> Self {
        Self {
            board: Board {
                index: 0,
                minor: 3,
                instances: vec![row(2)],
            },
            ..Self::default()
        }
    }
}

impl Hardware for Fake {
    fn inventory(&mut self) -> io::Result<Board> {
        self.board.validate()?;
        Ok(self.board.clone())
    }

    fn create(&mut self, slot: Slot) -> io::Result<Created> {
        let mut instance = row(slot.start);
        let success = self.partial != Some(slot.start);
        if !success {
            instance.compute = None;
        }
        let id = instance.id;
        self.board.instances.push(instance);
        if self.no_receipt {
            return Err(invalid("lost create response"));
        }
        Ok(Created {
            id,
            gpu: 0,
            ci: success.then_some(u32::from(self.wrong_ci)),
            success,
        })
    }

    fn remove(&mut self, gpu: u32, compute: Option<u32>) -> io::Result<()> {
        assert_ne!(gpu, 9, "touched the retained slice");
        self.removals.push((gpu, compute));
        let pos = self
            .board
            .instances
            .iter()
            .position(|i| i.id == gpu)
            .unwrap();
        assert_eq!(
            self.board.instances[pos].compute.as_ref().map(|c| c.id),
            compute
        );
        if compute.is_some() {
            self.board.instances[pos].compute = None;
        } else {
            self.board.instances.remove(pos);
        }
        if self.lost_delete_reply {
            return Err(invalid("lost delete response"));
        }
        Ok(())
    }
}

#[test]
fn generations_fence_replays_and_map_only_confirmed_owned_slices() {
    let dir = tempfile::tempdir().unwrap();
    let manager = Manager {
        dir: dir.path(),
        plan: &plan(),
    };
    let mut hw = Fake::new();
    assert_eq!(manager.inspect(&mut hw).unwrap(), free());
    assert!(
        manager
            .exchange(&mut hw, &grant(2), &free(), &target(1))
            .is_err()
    );
    manager
        .exchange(&mut hw, &grant(1), &free(), &target(1))
        .unwrap();
    assert_eq!(
        manager.slices(&mut hw, &grant(1)).unwrap(),
        (3, vec![row(0), row(1)])
    );
    assert!(manager.slices(&mut hw, &grant(2)).is_err());
    assert!(
        manager
            .exchange(&mut hw, &grant(2), &target(1), &free())
            .is_err()
    );
    assert_eq!(hw.removals, []);
    manager
        .exchange(&mut hw, &grant(1), &target(1), &free())
        .unwrap();
    assert_eq!(hw.board, Fake::new().board);
    assert_eq!(
        hw.removals,
        [(8, Some(0)), (8, None), (7, Some(0)), (7, None)]
    );
    assert!(
        manager
            .exchange(&mut hw, &grant(1), &free(), &target(1))
            .is_err()
    );
    manager
        .exchange(&mut hw, &grant(2), &free(), &target(2))
        .unwrap();
    assert!(
        manager
            .exchange(&mut hw, &grant(1), &target(1), &free())
            .is_err()
    );
    let mut other = grant(2);
    other.run.attempt += 1;
    assert!(
        manager
            .exchange(&mut hw, &other, &target(2), &free())
            .is_err()
    );
    other = grant(2);
    other.boot.push('x');
    assert!(
        manager
            .exchange(&mut hw, &other, &target(2), &free())
            .is_err()
    );
    assert_eq!(hw.removals.len(), 4);
}

#[test]
fn incomplete_apply_is_never_exposed_and_deletions_resume_after_lost_replies() {
    let dir = tempfile::tempdir().unwrap();
    let manager = Manager {
        dir: dir.path(),
        plan: &plan(),
    };
    let mut hw = Fake::new();
    hw.partial = Some(1);
    assert!(
        manager
            .exchange(&mut hw, &grant(1), &free(), &target(1))
            .is_err()
    );
    assert!(manager.slices(&mut hw, &grant(1)).is_err());
    hw.lost_delete_reply = true;
    for _ in 0..3 {
        let partial = manager.inspect(&mut hw).unwrap();
        assert_eq!(
            partial,
            Device {
                owner: grant(1).owner,
                ..free()
            }
        );
        assert!(
            manager
                .exchange(&mut hw, &grant(1), &partial, &free())
                .is_err()
        );
    }
    let last = manager.inspect(&mut hw).unwrap();
    manager
        .exchange(&mut hw, &grant(1), &last, &free())
        .unwrap();
    assert_eq!(hw.removals, [(8, None), (7, Some(0)), (7, None)]);
    assert_eq!(hw.board, Fake::new().board);
}

#[test]
fn no_adoption_or_deletion_of_unrecognized_instances_or_damaged_claims() {
    let dir = tempfile::tempdir().unwrap();
    let manager = Manager {
        dir: dir.path(),
        plan: &plan(),
    };
    let mut hw = Fake::new();
    hw.board.instances.push(row(3));
    assert!(
        manager
            .exchange(&mut hw, &grant(1), &free(), &target(1))
            .is_err()
    );
    hw.board.instances.pop();
    hw.no_receipt = true;
    assert!(
        manager
            .exchange(&mut hw, &grant(1), &free(), &target(1))
            .is_err()
    );
    assert!(manager.inspect(&mut hw).is_err());
    assert!(
        manager
            .exchange(&mut hw, &grant(1), &target(1), &free())
            .is_err()
    );
    assert_eq!(hw.removals, []);
    hw = Fake::new();
    let partial = manager.inspect(&mut hw).unwrap();
    manager
        .exchange(&mut hw, &grant(1), &partial, &free())
        .unwrap();
    manager
        .exchange(&mut hw, &grant(2), &free(), &target(2))
        .unwrap();
    hw.board.instances[0].compute.as_mut().unwrap().uuid = id(41);
    assert!(
        manager
            .exchange(&mut hw, &grant(2), &target(2), &free())
            .is_err()
    );
    hw.board.instances[0] = row(0);
    let path = dir.path().join("mig-owner-v1");
    let mut data = fs::read(&path).unwrap();
    *data.last_mut().unwrap() ^= 1;
    fs::write(path, &data).unwrap();
    assert!(
        manager
            .exchange(&mut hw, &grant(2), &target(2), &free())
            .is_err()
    );
    assert_eq!(hw.removals, []);
}

#[test]
fn empty_baseline_and_occupied_start_are_handled_before_adoption() {
    let dir = tempfile::tempdir().unwrap();
    let mut empty = plan();
    empty.keep.clear();
    let manager = Manager {
        dir: dir.path(),
        plan: &empty,
    };
    let mut hw = Fake::default();
    manager
        .exchange(&mut hw, &grant(1), &free(), &target(1))
        .unwrap();
    manager
        .exchange(&mut hw, &grant(1), &target(1), &free())
        .unwrap();
    assert_eq!(hw.board, Board::default());

    let mut overlap = plan();
    overlap.slots[0].start = 3;
    let manager = Manager {
        dir: dir.path(),
        plan: &overlap,
    };
    hw = Fake::new();
    hw.board.instances[0].size = 2;
    let baseline = hw.board.clone();
    assert!(
        manager
            .exchange(&mut hw, &grant(2), &free(), &target(2))
            .is_err()
    );
    let partial = manager.inspect(&mut hw).unwrap();
    manager
        .exchange(&mut hw, &grant(2), &partial, &free())
        .unwrap();
    assert_eq!(hw.board, baseline);
    assert_eq!(hw.removals, []);
}

#[test]
fn a_different_compute_receipt_cannot_authorize_rollback() {
    let dir = tempfile::tempdir().unwrap();
    let manager = Manager {
        dir: dir.path(),
        plan: &plan(),
    };
    let mut hw = Fake::new();
    hw.wrong_ci = true;
    assert!(
        manager
            .exchange(&mut hw, &grant(1), &free(), &target(1))
            .is_err()
    );
    assert!(manager.inspect(&mut hw).is_err());
    assert!(
        manager
            .exchange(&mut hw, &grant(1), &target(1), &free())
            .is_err()
    );
    assert_eq!(hw.removals, []);
}

#[test]
fn parsing_rejects_ambiguous_tables_receipts_and_site_arguments() {
    let table = "| GPU instances: |\n| GPU Name Profile Instance Placement |\n| ID ID Start:Size |\n| 0 MIG 1g.5gb 19 7 0:1 |\n";
    let mut expected = row(0);
    expected.compute = None;
    assert_eq!(nvidia::instances(table, 0).unwrap(), [expected]);
    assert!(nvidia::instances(table, 1).is_err());
    assert!(nvidia::instances(table.split("| 0").next().unwrap(), 0).is_err());
    assert_eq!(nvidia::instances("No GPU instances found.", 0).unwrap(), []);
    for extra in ["| 1 MIG 1g.5gb 19 9 2:1 |", "truncated", "| 0 MIG nope |"] {
        assert!(nvidia::instances(&format!("{table}{extra}"), 0).is_err());
    }
    let ok = "Successfully created GPU instance ID  7 on GPU  0 using profile MIG 1g.5gb (ID 19)";
    assert_eq!(nvidia::receipt(ok, 19, false).unwrap().id, 7);
    assert!(nvidia::receipt(ok, 18, false).is_err());
    assert!(nvidia::receipt(&format!("{ok}\n{ok}"), 19, false).is_err());
    let ci = "Successfully created compute instance ID 0 on GPU 0 GPU instance ID 7 using profile MIG 1g.5gb (ID 0)";
    assert!(nvidia::receipt(ci, 19, true).is_err());
    assert!(nvidia::receipt(&format!("{ok}\n{ci}\n{ci}"), 19, true).is_err());
    let got = nvidia::receipt(&format!("{ok}\n{ci}"), 19, true).unwrap();
    assert_eq!((got.gpu, got.id, got.ci), (0, 7, Some(0)));
    assert!(nvidia::receipt(&format!("{ok}\n{}", ci.replace("ID 7", "ID 9")), 19, true).is_err());
    let parse_site = |args: &str| {
        let line = format!("--state /var/lib/mig --gpu {GPU} --layout tiny --slots {args}");
        parse(
            &line
                .split_ascii_whitespace()
                .map(str::to_owned)
                .collect::<Vec<_>>(),
        )
        .is_ok()
    };
    assert!(parse_site("19:0,19:1 inspect"));
    for bad in [
        "19:1,18:1 inspect",
        "19:0 --smi relative inspect",
        "19:1 cas",
        "19:0 --keep MIG-0 inspect",
        "19:+2 inspect",
        "19:64 inspect",
    ] {
        assert!(!parse_site(bad), "{bad}");
    }
}
