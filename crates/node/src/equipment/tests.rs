//! Synthetic power files. The test root is passed directly and cannot be
//! selected by a job or an environment variable.
use super::*;
use purr_core::equipment::{Driver, Window};
use purr_core::ids::JobId;

fn profile() -> Profile {
    Profile {
        name: "night".into(),
        partition: "power".into(),
        default: true,
        driver: Driver::Sysfs {
            cpu: Some("/sys/constraint_0_power_limit_uw".into()),
            gpu: Some("/sys/power1_cap".into()),
        },
        caps: Caps { cpu: 180, gpu: 220 },
        peak: Some((
            Window {
                start: 1380,
                end: 360,
            },
            Caps { cpu: 100, gpu: 150 },
        )),
        layout: None,
        attach_mib: None,
        timeout: 1,
    }
}

const RUN: Run = Run {
    job: JobId(142),
    attempt: 3,
};

fn fake() -> tempfile::TempDir {
    let d = tempfile::tempdir().unwrap();
    spool::make_dir(d.path(), 0o700).unwrap();
    fs::write(d.path().join("constraint_0_power_limit_uw"), "140000011\n").unwrap();
    fs::write(d.path().join("power1_cap"), "231000037\n").unwrap();
    clearance::enroll(d.path(), spool::epoch(d.path()).unwrap()).unwrap();
    clearance::offer(d.path(), RUN).unwrap();
    d
}

#[test]
fn midnight_changes_both_caps_and_restores_the_exact_non_integer_limits() {
    let d = fake();
    let mut claim = Claim::reserve(d.path(), &profile(), RUN, d.path()).unwrap();
    let inspect = || {
        let read = |name| {
            fs::read_to_string(d.path().join(name))
                .unwrap()
                .trim()
                .parse::<u64>()
                .unwrap()
        };
        (read("constraint_0_power_limit_uw"), read("power1_cap"))
    };
    let off = (140_000_011, 220_000_000);
    let peak = (100_000_000, 150_000_000);
    for (secs, expected) in [
        (82799, off),
        (82800, peak),
        (86399, peak),
        (86400, peak),
        (107_999, peak),
        (108_000, off),
        (-60, peak),
    ] {
        claim.retune(Time::from_secs(secs)).unwrap();
        assert_eq!(inspect(), expected);
    }
    assert_eq!(pending(d.path()).unwrap(), Some(RUN));
    claim.release().unwrap();
    assert_eq!(inspect(), (140_000_011, 231_000_037));
    assert_eq!(pending(d.path()).unwrap(), None);
}

#[test]
fn another_spool_or_an_external_change_cannot_take_or_lose_ownership() {
    let d = fake();
    let other = fake();
    let mut first = Claim::reserve(d.path(), &profile(), RUN, d.path()).unwrap();
    first.retune(Time(0)).unwrap();
    assert!(Claim::reserve(other.path(), &profile(), RUN, d.path()).is_err());
    fs::write(d.path().join("power1_cap"), "124000011\n").unwrap();
    assert!(first.release().is_err());
    assert_eq!(
        fs::read_to_string(d.path().join("power1_cap")).unwrap(),
        "124000011\n"
    );
    assert_eq!(pending(d.path()).unwrap(), Some(RUN));
    assert!(Claim::reserve(d.path(), &profile(), RUN, d.path()).is_err());
}

#[test]
fn only_idle_verified_hardware_can_be_recovered() {
    let d = fake();
    let mut claim = Claim::reserve(d.path(), &profile(), RUN, d.path()).unwrap();
    claim.live(None).unwrap();
    drop(claim);
    let other = Run { attempt: 4, ..RUN };
    assert!(
        recover(d.path(), other)
            .unwrap_err()
            .to_string()
            .contains("different attempt")
    );
    assert!(
        recover(d.path(), RUN)
            .unwrap_err()
            .to_string()
            .contains("without a cgroup")
    );
    fs::write(d.path().join(INTENT), b"broken").unwrap();
    assert!(pending(d.path()).is_err());
}

#[test]
fn initial_connection_failure_requires_evidence_before_classifying_a_retry() {
    let d = fake();
    let dir = d.path();
    assert!(clearance::before_payload(dir, RUN));
    let mut claim = Claim::reserve(dir, &profile(), RUN, dir).unwrap();
    assert!(clearance::before_payload(dir, RUN));
    claim.live(None).unwrap();
    assert!(!clearance::before_payload(dir, RUN));
    claim.release().unwrap();
    assert!(!clearance::before_payload(dir, RUN));
}

#[test]
fn independent_loss_of_the_hardware_intent_never_confirms_an_active_owner() {
    let d = fake();
    let dir = d.path();
    let epoch = spool::epoch(dir).unwrap();
    let mut claim = Claim::reserve(dir, &profile(), RUN, dir).unwrap();
    claim.retune(Time(0)).unwrap();
    fs::remove_file(dir.join(INTENT)).unwrap();
    assert!(claim.release().is_err());
    assert!(pending(dir).is_err());
    assert!(recover(dir, RUN).is_err());
    assert!(clearance::confirmed(dir, RUN, false).is_err());
    assert!(clearance::released(dir, epoch, RUN, false).is_err());
    let next = Run { attempt: 4, ..RUN };
    assert!(clearance::available(dir, next).is_err());
    assert!(clearance::offer(dir, next).is_err());
    assert_eq!(
        fs::read_to_string(dir.join("power1_cap")).unwrap().trim(),
        "150000000"
    );
}

#[test]
fn only_a_never_activated_offer_can_be_withdrawn_without_an_intent() {
    let d = fake();
    let dir = d.path();
    let epoch = spool::epoch(dir).unwrap();
    assert_eq!(pending(dir).unwrap(), Some(RUN));
    assert!(clearance::released(dir, epoch, RUN, true).is_err());
    let next = Run { attempt: 4, ..RUN };
    assert!(recover(dir, next).is_err());
    recover(dir, RUN).unwrap();
    assert!(clearance::confirmed(dir, RUN, true).is_err());
    clearance::confirmed(dir, RUN, false).unwrap();
    clearance::released(dir, epoch, RUN, true).unwrap();
    assert!(Claim::reserve(dir, &profile(), RUN, dir).is_err());
    assert!(!dir.join(INTENT).exists());
    clearance::offer(dir, next).unwrap();
    assert!(clearance::released(dir, epoch, RUN, false).is_err());
}

#[test]
fn losing_the_clearance_register_does_not_reenroll_the_same_spool() {
    let d = fake();
    let dir = d.path();
    let epoch = spool::epoch(dir).unwrap();
    let claim = Claim::reserve(dir, &profile(), RUN, dir).unwrap();
    claim.release().unwrap();
    clearance::confirmed(dir, RUN, true).unwrap();
    let mut wrong = epoch;
    wrong[0] ^= 1;
    assert!(clearance::released(dir, wrong, RUN, false).is_err());
    let file = dir.join("hardware-clearance-v1");
    let mut bytes = fs::read(&file).unwrap();
    *bytes.last_mut().unwrap() ^= 1;
    fs::write(&file, bytes).unwrap();
    assert!(clearance::released(dir, epoch, RUN, false).is_err());
    fs::remove_file(file).unwrap();
    assert!(clearance::enroll(dir, epoch).is_err());
    assert!(clearance::released(dir, epoch, RUN, false).is_err());
    assert!(pending(dir).is_err());
}

#[test]
fn the_never_delivered_case_requires_an_enrolled_locked_spool_and_seals_before_ack() {
    let d = tempfile::tempdir().unwrap();
    let dir = d.path();
    spool::make_dir(dir, 0o700).unwrap();
    let epoch = spool::epoch(dir).unwrap();
    assert!(clearance::released(dir, epoch, RUN, false).is_err());
    clearance::enroll(dir, epoch).unwrap();
    let guard = lock(dir).unwrap();
    assert!(clearance::released(dir, epoch, RUN, false).is_err());
    drop(guard);
    assert!(clearance::released(dir, epoch, RUN, true).is_err());
    clearance::released(dir, epoch, RUN, false).unwrap();
    clearance::enroll(dir, epoch).unwrap();
    assert!(clearance::available(dir, RUN).is_err());
    assert!(clearance::offer(dir, RUN).is_err());
    clearance::released(dir, epoch, RUN, false).unwrap();
}
