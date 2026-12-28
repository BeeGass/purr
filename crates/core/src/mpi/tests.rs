//! Fences over nodes in any order, groups of their own, pieces and names.

use proptest::prelude::*;

use super::*;

fn fence(hub: &mut Hub, from: u32, group: &[u32], among: &[u32], data: &[u8]) -> Vec<(u32, Down)> {
    let said = Up::Fence {
        group: group.to_vec(),
        among: among.to_vec(),
        data: data.to_vec(),
    };
    hub.hear(from, said)
}

/// What each node was told, its pieces put together.
fn told(messages: &[(u32, Down)]) -> BTreeMap<u32, (Vec<u32>, Vec<u8>)> {
    let mut out = BTreeMap::<u32, (Vec<u32>, Vec<u8>)>::new();
    let mut last = BTreeMap::new();
    for (node, message) in messages {
        let Down::Fence { group, data, more } = message else {
            panic!("{message:?}");
        };
        assert_ne!(
            last.insert(*node, *more),
            Some(false),
            "after the last piece"
        );
        let entry = out
            .entry(*node)
            .or_insert_with(|| (group.clone(), Vec::new()));
        entry.1.extend_from_slice(data);
    }
    assert!(last.values().all(|more| !more), "a last piece is missing");
    out
}

#[test]
fn a_fence_ends_when_every_node_is_there() {
    let mut hub = Hub::default();
    assert_eq!(fence(&mut hub, 2, &[], &[0, 1, 2], b"c"), []);
    assert_eq!(fence(&mut hub, 0, &[], &[0, 1, 2], b"a"), []);
    let done = fence(&mut hub, 1, &[], &[0, 1, 2], b"b");
    let all = told(&done);
    assert_eq!(all.len(), 3);
    for node in 0..3 {
        assert_eq!(
            all[&node],
            (Vec::new(), b"abc".to_vec()),
            "in the order of the nodes"
        );
    }
}

#[test]
fn a_node_that_is_at_the_next_fence_does_not_end_this_one() {
    let mut hub = Hub::default();
    assert_eq!(fence(&mut hub, 0, &[], &[0, 1], b"1"), []);
    assert_eq!(fence(&mut hub, 0, &[], &[0, 1], b"2"), []);
    let first = told(&fence(&mut hub, 1, &[], &[0, 1], b"3"));
    assert_eq!(first[&0].1, b"13");
    let second = told(&fence(&mut hub, 1, &[], &[0, 1], b"4"));
    assert_eq!(second[&1].1, b"24");
    assert!(hub.fences.is_empty());
}

#[test]
fn groups_of_ranks_fence_apart() {
    let mut hub = Hub::default();
    assert_eq!(fence(&mut hub, 0, &[0, 2], &[0, 1], b"x"), []);
    assert_eq!(fence(&mut hub, 1, &[1, 3], &[0, 1], b"y"), []);
    let done = told(&fence(&mut hub, 1, &[0, 2], &[0, 1], b"z"));
    assert_eq!(done[&0], (vec![0, 2], b"xz".to_vec()));
}

#[test]
fn a_fence_of_one_node_and_an_empty_one() {
    let mut hub = Hub::default();
    let done = told(&fence(&mut hub, 4, &[], &[4], b""));
    assert_eq!(done[&4], (Vec::new(), Vec::new()));
}

#[test]
fn large_data_comes_in_pieces() {
    let mut hub = Hub::default();
    assert_eq!(fence(&mut hub, 0, &[], &[0, 1], &vec![1; PIECE]), []);
    let done = fence(&mut hub, 1, &[], &[0, 1], &vec![2; PIECE + 5]);
    assert!(done.len() > 4);
    assert!(
        done.iter()
            .all(|(_, m)| matches!(m, Down::Fence { data, .. } if data.len() <= PIECE))
    );
    let all = told(&done);
    assert_eq!(all[&1].1.len(), 2 * PIECE + 5);
}

#[test]
fn a_message_goes_to_its_node_with_the_name_of_the_sender() {
    let mut hub = Hub::default();
    let data = vec![7];
    let done = hub.hear(
        3,
        Up::To {
            node: 1,
            data: data.clone(),
        },
    );
    assert_eq!(done, [(1, Down::From { node: 3, data })]);
}

#[test]
fn names_are_published_once_looked_up_and_withdrawn() {
    let mut hub = Hub::default();
    let mut ask = |tag, op| {
        let done = hub.hear(
            1,
            Up::Name {
                tag,
                name: "s".into(),
                op,
            },
        );
        let [(1, Down::Name { tag: back, port })] = done.as_slice() else {
            panic!("{done:?}");
        };
        assert_eq!(*back, tag);
        port.clone()
    };
    assert_eq!(ask(1, NameOp::Lookup), None);
    assert_eq!(ask(2, NameOp::Publish("p".into())), Some("p".into()));
    assert_eq!(ask(3, NameOp::Publish("q".into())), None, "taken");
    assert_eq!(ask(4, NameOp::Lookup), Some("p".into()));
    assert_eq!(ask(5, NameOp::Unpublish), Some("p".into()));
    assert_eq!(ask(6, NameOp::Unpublish), None);
    assert_eq!(ask(7, NameOp::Lookup), None);
}

#[test]
fn an_abort_is_for_the_client_alone() {
    let mut hub = Hub::default();
    let abort = Up::Abort {
        rank: 1,
        code: None,
        why: "w".into(),
    };
    assert_eq!(hub.hear(0, abort), []);
}

#[test]
fn names_of_pmi_types() {
    assert_eq!(Mpi::from_name("pmix_v5"), Some(Mpi::Pmix(Some(5))));
    assert_eq!(Mpi::from_name("pmi2"), Some(Mpi::Pmi2));
    for wrong in ["", "pmix_v2", "PMI2", "openmpi", "pmi"] {
        assert_eq!(Mpi::from_name(wrong), None, "{wrong}");
    }
}

proptest! {
    /// Whatever order the nodes arrive in, and however many fences they run ahead, every node
    /// hears every fence once, in order, with all of the parts.
    #[test]
    fn fences_end_in_order_whatever_the_interleaving(
        nodes in 1_u32..6,
        rounds in 1_usize..5,
        turns in proptest::collection::vec(any::<prop::sample::Index>(), 0..40),
    ) {
        let among: Vec<u32> = (0..nodes).collect();
        let mut hub = Hub::default();
        let mut next = vec![0; nodes as usize];
        let mut heard = vec![Vec::new(); nodes as usize];
        let mut turns = turns.into_iter();
        // Every node arrives at each round, picked in turns; the ones left arrive at the end.
        loop {
            let waiting: Vec<u32> = among.iter().copied().filter(|&n| next[n as usize] < rounds).collect();
            if waiting.is_empty() {
                break;
            }
            let pick = turns.next().map_or(0, |i| i.index(waiting.len()));
            let node = waiting[pick];
            let round = next[node as usize];
            next[node as usize] += 1;
            let data = vec![round as u8, node as u8];
            for (to, message) in fence(&mut hub, node, &[], &among, &data) {
                let Down::Fence { data, more, .. } = message else { panic!() };
                prop_assert!(!more);
                heard[to as usize].push(data.to_vec());
            }
        }
        for all in heard {
            prop_assert_eq!(all.len(), rounds);
            for (round, data) in all.into_iter().enumerate() {
                let want: Vec<u8> = among.iter().flat_map(|&n| [round as u8, n as u8]).collect();
                prop_assert_eq!(data, want);
            }
        }
        prop_assert!(hub.fences.is_empty());
    }
}
