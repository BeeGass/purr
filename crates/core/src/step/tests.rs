use super::*;
use crate::ids::JobId;

// Produced by the 0.1.0 client protocol for step 9 on two nodes. The bytes after each
// nested record matter: reading one extra field there shifts the rest of the layout.
const GRANT_V1: &[u8] = &[
    1, 42, 0, 1, 99, 4, 109, 97, 105, 110, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2, 0, 0, 4, 128, 32, 2, 0, 0, 1, 0, 2,
    128, 32, 1, 0, 0, 0, 0, 2, 0, 2, 110, 49, 0, 0, 0, 1, 2, 110, 50, 0, 0, 0, 0, 0, 128, 137, 122,
    128, 211, 14, 0, 0, 0, 0, 0, 0, 9, 2, 0, 0, 2, 4, 1, 2, 1, 2,
];

#[test]
fn a_grant_crosses_an_upgrade_in_either_direction() {
    let mut grant = postcard::from_bytes::<FromStep>(GRANT_V1).unwrap();
    let FromStep::Granted { info, step, layout } = &mut grant else {
        panic!("expected a grant");
    };
    assert_eq!(info.run.job, JobId(42));
    assert_eq!((*step, layout[1].first_task), (9, 2));
    assert_eq!(info.peers[1].name, "n2");
    assert_eq!(info.alloc.nodes[1].mem_mb, 4096);
    assert_eq!(
        (info.spec.assoc, info.alloc.assoc, info.alloc.billing),
        (0, 0, 0)
    );
    assert!(info.spec.qos.is_none());

    let run = Arc::make_mut(info);
    let spec = Arc::make_mut(&mut run.spec);
    spec.assoc = 13;
    spec.qos = Some("short".into());
    let alloc = Arc::make_mut(&mut run.alloc);
    alloc.assoc = 14;
    alloc.billing = 2048;
    let full = info.clone();

    // These fields never belonged to the direct step protocol.
    assert_eq!(postcard::to_stdvec(&grant).unwrap(), GRANT_V1);
    // The following ordinary message must keep all four fields.
    let bytes = postcard::to_stdvec(&full).unwrap();
    assert_eq!(postcard::from_bytes::<RunInfo>(&bytes).unwrap(), *full);
}
