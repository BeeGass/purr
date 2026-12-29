use super::*;

use purr_core::cluster::{CountConfig, DeviceConfig};

#[test]
fn explicit_locality_only_and_gpu_device_and_count_shapes_are_bounded() {
    let mut node = NodeConfig::simple("SECRET", 8, 2, 32768);
    node.devices.push(DeviceConfig {
        kind: "gpu".into(),
        model: Some("SECRET".into()),
        file: Some("/dev/SECRET".into()),
        units: 64,
        shared_as: Some("shard".into()),
    });
    node.counts.push(CountConfig {
        kind: "gpu".into(),
        model: None,
        count: 2,
    });
    node.features = vec![
        "SECRET".into(),
        "data_red".into(),
        "fabric_fast".into(),
        "data_blue".into(),
    ];
    let mut partial = false;
    let report = profile(&node, &mut partial);
    assert!(!partial);
    assert_eq!(report.cpus, 16);
    assert_eq!(report.gpus, 3);
    assert_eq!(report.datasets, ["blue", "red"]);
    assert_eq!(report.fabrics, ["fast"]);
    assert!(!format!("{report:?}").contains("SECRET"));
    node.features.extend((1..20).map(|i| format!("fabric_{i}")));
    node.features.push("data_../path".into());
    let report = profile(&node, &mut partial);
    assert!(partial);
    assert_eq!(report.fabrics.len(), TAGS);
    assert_eq!(report.datasets, ["blue", "red"]);
}

#[test]
fn a_clock_step_or_disconnect_cannot_refresh_a_cached_observation() {
    let received = Instant::now();
    let mut peer = Peer {
        name: "beta".into(),
        cached: Some(Cached {
            sample: Summary {
                observed: Time(500),
                ..Summary::default()
            },
            initial_age: 500,
            received,
        }),
        active: None,
        reachable: Some(true),
    };
    peer.failed();
    let stale = peer.snapshot(Time(900), received + Duration::from_millis(5499));
    assert_eq!(stale.reachable, Some(false));
    assert_eq!(stale.sample.unwrap().1, 5999);
    assert!(
        peer.snapshot(Time(900), received + Duration::from_millis(5500))
            .sample
            .is_none()
    );
    assert!(peer.snapshot(Time(600), received).sample.is_none());
}

#[test]
fn a_partial_frame_retains_the_original_deadline_and_rejects_excessive_lengths() {
    let policy = Policy {
        name: "lab".into(),
        home: "a".into(),
        sites: vec!["a".into(), "b".into()],
    };
    let probe = Probe::new(&[18; 32], &policy, "a", "b", Time(10)).unwrap();
    let now = Instant::now();
    for oversized in [true, false] {
        let (mut feed, stream) = UnixStream::pair().unwrap();
        stream.set_nonblocking(true).unwrap();
        let mut pull = Pull {
            stream,
            probe,
            bytes: Vec::new(),
            deadline: now + TIMEOUT,
        };
        if oversized {
            feed.write_all(&u32::MAX.to_le_bytes()).unwrap();
            assert_eq!(
                pull.receive(now).unwrap_err().kind(),
                io::ErrorKind::InvalidData
            );
        } else {
            feed.write_all(&[32, 0, 0, 0, 1]).unwrap();
            assert!(pull.receive(now).unwrap().is_none());
            feed.write_all(&[2]).unwrap();
            assert_eq!(
                pull.receive(now + TIMEOUT).unwrap_err().kind(),
                io::ErrorKind::TimedOut
            );
        }
    }
}
