use super::*;

fn policy() -> Policy {
    Policy {
        name: "lab".into(),
        home: "alpha".into(),
        sites: vec!["alpha".into(), "beta".into(), "gamma".into()],
    }
}

fn sample() -> Summary {
    let shape = Shape {
        cpus: 96,
        memory_mib: 524_288,
        gpus: 8,
        fabrics: vec!["fast".into()],
        datasets: vec!["warm".into()],
    };
    Summary {
        observed: Time(10000),
        queued: 77,
        partial: false,
        capacity: vec![Capacity {
            shape,
            nodes: 6,
            online: 4,
            idle: 3,
        }],
    }
}

#[test]
fn discovery_appends_wire_tags_after_the_existing_control_protocol() {
    use crate::{ClientMsg, Hello, Role, ServerMsg};
    let p = policy();
    let probe = Probe::new(&[1; 32], &p, "alpha", "beta", Time(555)).unwrap();
    let hello = Hello {
        protocol: 4,
        role: Role::SiteSummary(probe),
    };
    assert_eq!(&postcard::to_stdvec(&hello).unwrap()[..2], &[4, 4]);
    let query = ClientMsg::SiteDirectory { summaries: true };
    assert_eq!(postcard::to_stdvec(&query).unwrap(), [14, 1]);
    let reply = ServerMsg::SiteDirectory(Box::new(Directory {
        source: "alpha".into(),
        policy: p,
        sites: Vec::new(),
    }));
    assert_eq!(postcard::to_stdvec(&reply).unwrap()[0], 6);
}

#[test]
fn a_sample_requires_the_current_challenge_key_roster_target_and_time() {
    let key = &[31; 32];
    let roster = policy();
    let now = Time(10300);
    let local = sample();
    let pull = Probe::new(key, &roster, "alpha", "beta", now).unwrap();
    let other = Probe::new(key, &roster, "alpha", "beta", now).unwrap();
    assert_ne!(other, pull);
    assert_eq!(format!("{pull:?}"), "Probe(..)");
    let signed = pull.answer(key, &roster, "beta", now, &local).unwrap();
    let mut bytes = postcard::to_stdvec(&signed).unwrap();
    assert_eq!(pull.verify(key, &bytes, now), Some((local.clone(), 300)));
    assert_eq!(pull.verify(key, &bytes, Time(16000)), None);
    assert_eq!(pull.verify(&[30; 32], &bytes, now), None);
    assert_eq!(other.verify(key, &bytes, now), None);
    assert!(pull.answer(key, &roster, "gamma", now, &local).is_none());
    assert!(
        pull.answer(&[32; 32], &roster, "beta", now, &local)
            .is_none()
    );
    assert!(
        pull.answer(key, &roster, "beta", Time(12301), &local)
            .is_none()
    );
    let mut changed = roster.clone();
    changed.home = "gamma".into();
    assert!(pull.answer(key, &changed, "beta", now, &local).is_none());
    bytes.push(0);
    assert_eq!(pull.verify(key, &bytes, now), None);
    bytes.pop();
    bytes[5] ^= 1;
    assert_eq!(pull.verify(key, &bytes, now), None);
    assert_eq!(pull.verify(key, &vec![0; MAX_REPLY + 1], now), None);
}

#[test]
fn signed_malformed_profiles_are_discarded_and_the_largest_valid_shape_fits() {
    let key = &[41; 32];
    let now = Time(10300);
    let roster = policy();
    let pull = Probe::new(key, &roster, "alpha", "beta", now).unwrap();
    let mut local = sample();
    let tags: Vec<_> = (0..TAGS).map(|i| format!("{i:064}")).collect();
    let row = &mut local.capacity[0];
    row.shape.datasets.clone_from(&tags);
    row.shape.fabrics = tags;
    local.capacity.resize(SHAPES, local.capacity[0].clone());
    for (index, group) in local.capacity.iter_mut().enumerate() {
        group.shape.memory_mib = u64::MAX - index as u64;
        group.nodes = u32::MAX;
        group.online = u32::MAX;
        group.idle = u32::MAX;
    }
    let signed = pull.answer(key, &roster, "beta", now, &local).unwrap();
    let bytes = postcard::to_stdvec(&signed).unwrap();
    assert!(bytes.len() <= MAX_REPLY);
    assert!(pull.verify(key, &bytes, now).is_some());
    let mut cases = Vec::new();
    let mut invalid = sample();
    invalid.capacity[0].online = 2;
    cases.push(invalid);
    let mut invalid = sample();
    invalid.capacity[0].shape.cpus = 0;
    cases.push(invalid);
    let mut invalid = sample();
    invalid.capacity[0].shape.datasets.push("../private".into());
    cases.push(invalid);
    let mut invalid = sample();
    invalid
        .capacity
        .resize(SHAPES + 1, invalid.capacity[0].clone());
    cases.push(invalid);
    for invalid in cases {
        let signed = pull.answer(key, &roster, "beta", now, &invalid).unwrap();
        assert_eq!(
            pull.verify(key, &postcard::to_stdvec(&signed).unwrap(), now),
            None
        );
    }
}

#[test]
fn wall_clock_skew_and_monotonic_floor_match_the_lean_model() {
    use std::fmt::Write as _;
    use std::io::Write as _;
    use std::process::{Command, Stdio};
    let mut requests = String::new();
    let mut expected = String::new();
    let mut s = sample();
    for observed in [0, 1, 999, 1001, 10400, i64::MAX - 9000] {
        s.observed = Time(observed);
        for delta in [-1001, -1000, -999, -1, 0, 1, 5999, 6000, 6001] {
            let now = Time((observed + delta).max(0));
            for floor in [0, 1, 5900, 5999, 6000, 6001, u64::MAX] {
                let age = s.age(now, floor);
                let accepted = now.0 + 1000 >= observed && now.0 < observed + 6000 && floor < 6000;
                assert_eq!(age.is_some(), accepted);
                writeln!(requests, "site-age {} {observed} {floor}", now.0).unwrap();
                writeln!(
                    expected,
                    "{}",
                    age.map_or_else(|| "-".into(), |v| v.to_string())
                )
                .unwrap();
            }
        }
    }
    s.observed = Time(i64::MIN);
    assert_eq!(s.age(Time(i64::MAX), 0), None);
    if let Some(program) = std::env::var_os("PURR_CONFORM") {
        let mut child = Command::new(program)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(requests.as_bytes())
            .unwrap();
        let result = child.wait_with_output().unwrap();
        assert!(result.status.success());
        assert_eq!(String::from_utf8(result.stdout).unwrap(), expected);
    }
}
