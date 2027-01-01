//! Shared 3-node live TCP HA cluster fixture for integration tests.

use std::io;
use std::net::TcpListener;

use purr_ctld::ha::{
    HaNodeConfig, HaReplicaNode, HaSocketHandle, PeerEndpoint, service::HaPromotionPolicy,
};

/// Spawn a 3-node loopback HA cluster (`c1` initial leader, `c2` manual standby, `c3` follower).
///
/// # Errors
///
/// Returns an [`io::Error`] if binding any loopback listener or starting a node fails.
pub(crate) fn spawn_three_node_cluster(
    key: &[u8],
    heartbeat_ms: u64,
) -> io::Result<(HaSocketHandle, HaSocketHandle, HaSocketHandle)> {
    let l1 = TcpListener::bind("127.0.0.1:0")?;
    let l2 = TcpListener::bind("127.0.0.1:0")?;
    let l3 = TcpListener::bind("127.0.0.1:0")?;
    let a1 = l1.local_addr()?.to_string();
    let a2 = l2.local_addr()?.to_string();
    let a3 = l3.local_addr()?.to_string();

    let start = |id: &str,
                 bind_addr: String,
                 peers: Vec<PeerEndpoint>,
                 initial_leader: bool,
                 promotion_policy: HaPromotionPolicy,
                 listener: TcpListener| {
        HaReplicaNode::start_with_listener(
            HaNodeConfig {
                id: id.into(),
                bind_addr,
                peers,
                mac_key: key.to_vec(),
                lease_ms: 5_000,
                heartbeat_ms,
                read_wait_ms: 300,
                initial_leader,
                promotion_policy,
                total_voters: 3,
            },
            listener,
        )
    };

    let c1 = start(
        "c1",
        a1.clone(),
        vec![
            PeerEndpoint {
                id: "c2".into(),
                addr: a2.clone(),
            },
            PeerEndpoint {
                id: "c3".into(),
                addr: a3.clone(),
            },
        ],
        true,
        HaPromotionPolicy::FollowerOnly,
        l1,
    )?;
    let c2 = start(
        "c2",
        a2.clone(),
        vec![
            PeerEndpoint {
                id: "c1".into(),
                addr: a1.clone(),
            },
            PeerEndpoint {
                id: "c3".into(),
                addr: a3.clone(),
            },
        ],
        false,
        HaPromotionPolicy::Manual,
        l2,
    )?;
    let c3 = start(
        "c3",
        a3,
        vec![
            PeerEndpoint {
                id: "c1".into(),
                addr: a1,
            },
            PeerEndpoint {
                id: "c2".into(),
                addr: a2,
            },
        ],
        false,
        HaPromotionPolicy::FollowerOnly,
        l3,
    )?;
    Ok((c1, c2, c3))
}
