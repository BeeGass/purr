//! The fake sysfs tree is injected directly. The command has no path override.
use super::*;

const OWNER: &str = "0123456789abcdef0123456789abcdef";

fn grant() -> Grant {
    Grant {
        owner: OWNER.to_owned(),
        run: Run {
            job: purr_core::ids::JobId(72),
            attempt: 3,
        },
        boot: "first".to_owned(),
        attached: 384,
    }
}

fn tree() -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    let region = tmp.path().join("bus/cxl/devices/region2");
    fs::create_dir_all(&region).unwrap();
    for (name, data) in [
        ("resource", "0x20000000"),
        ("size", "0x18000000"),
        ("commit", "1"),
        ("mode", "ram"),
    ] {
        fs::write(region.join(name), data).unwrap();
    }
    let mem = tmp.path().join("devices/system/memory");
    for i in 4..7 {
        let block = mem.join(format!("memory{i}"));
        fs::create_dir_all(&block).unwrap();
        fs::write(block.join("state"), "offline").unwrap();
        fs::write(block.join("valid_zones"), "Movable").unwrap();
    }
    fs::write(mem.join("block_size_bytes"), "8000000").unwrap();
    tmp
}

fn manager(path: &Path) -> Manager<'_> {
    Manager {
        dir: path,
        sys: path,
        span: Range::load(path, "region2", 4, 3).unwrap(),
        boot: "first".into(),
    }
}

fn write(path: &Path, on: bool) -> io::Result<()> {
    fs::write(path, if on { "online" } else { "offline" })
}

fn wanted() -> Device {
    Device::read(&format!("{OWNER} 0 0 - 384")).unwrap()
}

#[test]
fn checked_geometry_and_generation_fence_every_operation() {
    let t = tree();
    let d = manager(t.path());
    for (first, n) in [(3, 2), (6, 2), (4, 0), (u64::MAX, 2)] {
        assert!(Range::load(t.path(), "region2", first, n).is_err());
    }
    for region in ["../region2", "region", "region2/.."] {
        assert!(Range::load(t.path(), region, 4, 1).is_err());
    }
    let free = d.inspect().unwrap();
    let next = wanted();
    for attached in [0, 1, 127, 129, 512, u32::MAX] {
        let invalid = Device {
            attached,
            ..next.clone()
        };
        assert!(
            d.change(
                &Grant {
                    attached,
                    ..grant()
                },
                &free,
                &invalid,
                write
            )
            .is_err()
        );
        assert_eq!(d.inspect().unwrap(), free);
    }
    d.change(&grant(), &free, &next, write).unwrap();
    let stale = Device {
        owner: "f".repeat(32),
        ..next.clone()
    };
    assert!(d.change(&grant(), &stale, &free, write).is_err());
    let mut wrong = manager(t.path());
    wrong.boot = "other".into();
    assert!(wrong.inspect().is_err());
    assert_eq!(d.inspect().unwrap(), next);
    d.change(&grant(), &next, &free, write).unwrap();
    assert_eq!(d.inspect().unwrap(), free);
    assert!(!d.intent().exists());
    write(&d.path(0).join("state"), true).unwrap();
    assert!(d.inspect().is_err());
}

#[test]
fn every_interrupted_prefix_is_restorable_without_taking_unowned_blocks() {
    for fail in 0..3 {
        for acquiring in [true, false] {
            let t = tree();
            let d = manager(t.path());
            let free = d.inspect().unwrap();
            let next = wanted();
            let mut calls = 0;
            let interrupted = |path: &Path, on| {
                if calls == fail {
                    return Err(invalid("interrupted"));
                }
                calls += 1;
                write(path, on)
            };
            if acquiring {
                assert!(d.change(&grant(), &free, &next, interrupted).is_err());
            } else {
                d.change(&grant(), &free, &next, write).unwrap();
                assert!(d.change(&grant(), &next, &free, interrupted).is_err());
            }
            let recovered = manager(t.path());
            let held = recovered.inspect().unwrap();
            assert_eq!(held.owner, OWNER);
            assert_eq!(held.attached, 128 * if acquiring { fail } else { 3 - fail });
            recovered.change(&grant(), &held, &free, write).unwrap();
            assert_eq!(recovered.inspect().unwrap(), free);
        }
    }
}

#[test]
fn silent_driver_and_unexpected_zone_never_give_a_grant() {
    let t = tree();
    let d = manager(t.path());
    let free = d.inspect().unwrap();
    assert!(d.change(&grant(), &free, &wanted(), |_, _| Ok(())).is_err());
    let pending = d.inspect().unwrap();
    assert_eq!(pending.attached, 0);
    d.change(&grant(), &pending, &free, write).unwrap();
    fs::write(d.path(0).join("valid_zones"), "Normal").unwrap();
    let second = Grant {
        owner: "d".repeat(32),
        ..grant()
    };
    let next = Device {
        owner: second.owner.clone(),
        ..wanted()
    };
    assert!(d.change(&second, &free, &next, write).is_err());
    assert!(d.intent().exists());
    assert!(d.inspect().is_err());
}

#[test]
fn retired_and_misdirected_requests_never_reach_the_block_writer() {
    let t = tree();
    let d = manager(t.path());
    let free = d.inspect().unwrap();
    let stale = grant();
    let next = wanted();
    let rejected = |_: &Path, _: bool| -> io::Result<()> { panic!("unauthorized CXL mutation") };
    let mut other = grant();
    other.owner = "b".repeat(32);
    other.run.attempt += 1;
    let later = Device {
        owner: other.owner.clone(),
        ..next.clone()
    };
    assert!(d.change(&other, &free, &next, rejected).is_err());
    let wrong_size = Device {
        attached: 128,
        ..next.clone()
    };
    assert!(d.change(&stale, &free, &wrong_size, rejected).is_err());
    d.change(&stale, &free, &next, write).unwrap();
    let mut wrong_run = stale.clone();
    wrong_run.run.attempt += 1;
    assert!(d.change(&wrong_run, &next, &free, rejected).is_err());
    d.change(&stale, &next, &free, write).unwrap();
    let d = manager(t.path());
    assert!(d.change(&stale, &free, &next, rejected).is_err());
    assert!(d.change(&other, &free, &next, rejected).is_err());
    d.change(&other, &free, &later, write).unwrap();
    assert!(d.change(&stale, &next, &free, rejected).is_err());
    assert!(d.change(&other, &next, &free, rejected).is_err());
    assert_eq!(d.inspect().unwrap(), later);
}

#[test]
fn incomplete_acquisition_never_adopts_an_unattempted_online_neighbor() {
    let t = tree();
    let d = manager(t.path());
    let free = d.inspect().unwrap();
    let extra = d.path(1).join("state");
    assert!(
        d.change(&grant(), &free, &wanted(), |p, on| {
            write(p, on)?;
            write(&extra, true)
        })
        .is_err()
    );
    // The next block is online, but the journal authorizes only the first.
    assert!(d.inspect().is_err());
    assert!(
        d.change(&grant(), &wanted(), &free, |_, _| panic!(
            "took someone else's block"
        ))
        .is_err()
    );
    assert_eq!(fs::read_to_string(&extra).unwrap(), "online");
    write(&extra, false).unwrap();
    let prefix = d.inspect().unwrap();
    assert_eq!(prefix.attached, 128);
    d.change(&grant(), &prefix, &free, write).unwrap();
}

#[test]
fn vanished_or_corrupt_progress_cannot_be_used_to_restore_a_different_range() {
    let t = tree();
    let d = manager(t.path());
    let free = d.inspect().unwrap();
    d.change(&grant(), &free, &wanted(), write).unwrap();
    let last = d.path(2).join("state");
    write(&last, false).unwrap();
    assert!(d.inspect().is_err());
    write(&last, true).unwrap();
    let mut bytes = fs::read(d.intent()).unwrap();
    *bytes.last_mut().unwrap() ^= 1;
    fs::write(d.intent(), bytes).unwrap();
    assert!(d.inspect().is_err());
    assert!(
        d.change(&grant(), &wanted(), &free, |_, _| panic!("damaged receipt"))
            .is_err()
    );
}

#[test]
fn legacy_claim_can_only_be_retired_by_its_matching_grant() {
    let t = tree();
    let d = manager(t.path());
    let free = d.inspect().unwrap();
    let old = format!("{OWNER}\n3\n{}\nfirst\n", d.span.identity());
    spool::write(&d.intent(), old.as_bytes()).unwrap();
    write(&d.path(0).join("state"), true).unwrap();
    let prefix = d.inspect().unwrap();
    let wrong = Grant {
        attached: 128,
        ..grant()
    };
    assert!(d.change(&wrong, &prefix, &free, write).is_err());
    d.change(&grant(), &prefix, &free, write).unwrap();
    assert_eq!(d.inspect().unwrap(), free);
    assert!(d.change(&grant(), &free, &wanted(), write).is_err());
}

#[test]
fn recovery_can_finish_retirement_but_cannot_reacquire_after_unlink() {
    let t = tree();
    let d = manager(t.path());
    let free = d.inspect().unwrap();
    d.prepare(&grant(), 0, 1).unwrap();
    persist(d.dir, &d.retired(), OWNER.as_bytes()).unwrap();
    let interrupted = d.inspect().unwrap();
    assert_eq!(interrupted.attached, 0);
    d.change(&grant(), &interrupted, &free, |_, _| {
        panic!("no blocks remain")
    })
    .unwrap();
    assert_eq!(d.inspect().unwrap(), free);
    assert!(d.change(&grant(), &free, &wanted(), write).is_err());
}

#[test]
fn interrupted_writes_are_reconciled_on_both_sides_of_the_effect() {
    for fail in 0..3 {
        for acquiring in [true, false] {
            let t = tree();
            let d = manager(t.path());
            let free = d.inspect().unwrap();
            let next = wanted();
            let mut calls = 0;
            let interrupted = |path: &Path, on| {
                write(path, on)?;
                calls += 1;
                if calls == fail + 1 {
                    return Err(invalid("lost confirmation"));
                }
                Ok(())
            };
            if acquiring {
                assert!(d.change(&grant(), &free, &next, interrupted).is_err());
            } else {
                d.change(&grant(), &free, &next, write).unwrap();
                assert!(d.change(&grant(), &next, &free, interrupted).is_err());
            }
            let recovered = manager(t.path());
            let held = recovered.inspect().unwrap();
            assert_eq!(
                held.attached,
                128 * if acquiring { fail + 1 } else { 2 - fail }
            );
            recovered.change(&grant(), &held, &free, write).unwrap();
            assert_eq!(recovered.inspect().unwrap(), free);
        }
    }
}

#[test]
fn authorization_requires_a_matching_launch_and_empty_recovery_group() {
    use crate::equipment::{INTENT, Phase, Saved, boot};
    use purr_core::cluster::{SelectBy, Sharing};
    use purr_core::equipment::{Caps, Driver, MemoryPool, Profile};
    use purr_core::job::{Alloc, NodeAlloc};
    use purr_core::msg::{Launch, RunInfo};
    use purr_core::time::{Span, Time};
    use std::sync::Arc;

    let t = tree();
    let root = t.path();
    spool::make_dir(root, 0o700).unwrap();
    let run = grant().run;
    crate::equipment::clearance::enroll(root, spool::epoch(root).unwrap()).unwrap();
    crate::equipment::clearance::offer(root, run).unwrap();
    let profile = Profile {
        partition: "main".into(),
        name: "grow".into(),
        default: true,
        driver: Driver::Program("/opt/site/wrapper".into()),
        caps: Caps::default(),
        peak: None,
        layout: None,
        attach_mib: Some(384),
        timeout: 30,
    };
    let pool = MemoryPool {
        name: "rack".into(),
        capacity_mib: 384,
        profiles: vec![("main".into(), "grow".into())],
    };
    let alloc = Alloc {
        nodes: vec![NodeAlloc {
            mem_mb: 640,
            ..NodeAlloc::default()
        }],
        licenses: vec![(pool.key(), 384)],
        ..Alloc::default()
    };
    let info = RunInfo {
        run,
        cluster: "test".into(),
        partition: "main".into(),
        array: None,
        spec: Arc::default(),
        alloc: Arc::new(alloc),
        peers: vec![],
        gres_names: vec![],
        select: SelectBy::default(),
        started: Time::default(),
        limit: Span::default(),
        mem: None,
        sharing: Sharing::default(),
        resume_from: None,
    };
    let mut order = crate::proto::Order {
        launch: Launch {
            info: Arc::new(info),
            rank: 0,
            script: None,
            env: vec![],
        },
        run_dir: root.to_owned(),
        params: purr_core::cluster::NodeParams {
            constrain_ram: true,
            hardware: vec![profile.clone()],
            memory_pools: vec![pool],
            ..Default::default()
        },
        cgroups: Some(crate::cgroup::Tree {
            memory: true,
            ..Default::default()
        }),
        topology: crate::hardware::Topology::default(),
        gpus: vec![],
        slices: vec![],
    };
    let mut saved = Saved {
        run,
        owner: OWNER.into(),
        boot: boot().unwrap(),
        phase: Phase::Preparing,
        profile,
        baseline: manager(root).inspect().unwrap(),
        paths: (None, None),
    };
    let save = |value: &Saved| {
        spool::write(&root.join(INTENT), &postcard::to_stdvec(value).unwrap()).unwrap();
    };
    let launch = root.join(spool::run_name(run));
    fs::create_dir(&launch).unwrap();
    let issue = |value: &crate::proto::Order| {
        spool::write(
            &launch.join(spool::LAUNCH),
            &postcard::to_stdvec(value).unwrap(),
        )
        .unwrap();
    };
    assert!(authorize(root, true).is_err());
    save(&saved);
    crate::equipment::clearance::activate(root, &saved).unwrap();
    assert!(authorize(root, true).is_err());
    issue(&order);
    let expected = authorize(root, true).unwrap();
    assert_eq!(expected.attached, 384);
    order.params.constrain_ram = false;
    issue(&order);
    assert!(authorize(root, true).is_err());
    order.params.constrain_ram = true;
    let allocation = Arc::make_mut(&mut Arc::make_mut(&mut order.launch.info).alloc);
    allocation.licenses[0].1 = 128;
    issue(&order);
    assert!(authorize(root, true).is_err());
    saved.phase = Phase::Live(Some(launch.clone()));
    save(&saved);
    let state = launch.join("cgroup.events");
    fs::write(&state, "populated 1\n").unwrap();
    assert!(authorize(root, false).is_err());
    fs::write(&state, "populated 0\n").unwrap();
    assert_eq!(authorize(root, false).unwrap(), expected);
    assert!(authorize(root, true).is_err());
}
