use super::*;

fn location(root: &str, path: &[&str], switches: &[&str], numa: u32) -> Endpoint {
    Endpoint {
        root: Some(root.into()),
        path: path.iter().map(|s| (*s).to_owned()).collect(),
        switches: Some(switches.iter().map(|s| (*s).to_owned()).collect()),
        numa: Some(numa),
    }
}

#[test]
fn shared_paths_and_unknowns_are_distinct() {
    let a = location("a", &["r", "s", "x", "a"], &["s"], 0);
    let b = location("a", &["r", "s", "y", "b"], &["s"], 0);
    let c = location("a", &["r", "s", "z", "t", "d", "c"], &["s", "t"], 0);
    let remote = location("b", &["other", "b"], &[], 1);
    assert_eq!(a.distance(&a).switches, Some(0));
    assert_eq!(a.distance(&a).edges, Some(0));
    assert_eq!(a.distance(&b).switches, Some(1));
    assert_eq!(a.distance(&c).switches, Some(2));
    assert_eq!(a.distance(&c), c.distance(&a));
    assert_eq!(a.distance(&remote).edges, None);
    assert_eq!(a.distance(&remote).switches, None);
    assert_eq!(a.distance(&remote).same_numa, Some(false));
    assert_eq!(a.distance(&Endpoint::default()), Distance::default());
    assert_eq!(tree_distance(2, 3, 4, false), None);
    assert_eq!(tree_distance(usize::MAX, 2, 0, true), None);
    assert!(a.distance(&b).cost() < a.distance(&c).cost());
    assert!(a.distance(&c).cost() < a.distance(&remote).cost());
}

#[test]
fn unmeasured_paths_cannot_fabricate_a_nearest_port() {
    let topology = IoTopology {
        ports: vec![Hca {
            name: "ib0".into(),
            port: 1,
            transport: Transport::InfiniBand,
            endpoint: Endpoint::default(),
            cores: BitSet::new(),
        }],
        ..IoTopology::default()
    };
    assert!(
        topology
            .nearest(&["missing"], &BitSet::first(4), |_| true)
            .is_none()
    );
}

#[test]
fn old_hardware_has_no_fabric_and_does_not_consume_the_following_field() {
    use crate::msg::Hardware;
    // Five counts, two empty lists, four empty strings, boot time and four enforcement flags.
    let mut old = vec![0; 16];
    old.push(91);
    for v in 1..=3 {
        let (got, rest) =
            crate::format::read_as(v, || postcard::take_from_bytes::<(Hardware, u8)>(&old))
                .unwrap();
        assert_eq!(got, (Hardware::default(), 91));
        assert_eq!(rest, []);
    }
    let mut hw = Hardware::default();
    std::sync::Arc::make_mut(&mut hw.io_topology)
        .gpus
        .insert("card".into(), location("host", &["bridge", "gpu"], &[], 3));
    let new = postcard::to_stdvec(&hw).unwrap();
    assert_eq!(postcard::from_bytes::<Hardware>(&new).unwrap(), hw);
}
