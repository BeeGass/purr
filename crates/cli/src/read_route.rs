//! Client-side read-replica routing and staleness metadata (`T5.3.2.2`).
//!
//! Opt-in routing for read-only CLI queries (`squeue`, `sinfo`, `scontrol show`).
//! Falls back cleanly to the Primary endpoint when no replicas are configured or
//! when a replica reports lag beyond `max_staleness_seq`.

pub mod ctl_failover;
pub mod socket_pool;
pub use ctl_failover::{
    CAUSAL_MIN_SEQ_VAR, CONTROLLER_ENDPOINTS_VAR, ControllerCandidate, FailoverPolicy,
    HA_RUN_DIRS_VAR, ordered_controller_endpoints,
};
pub use socket_pool::{
    EntryRecord, HaClientPool, PoolError, ReadEndpointRouter, ReadSnapshot, WriteReceipt,
};

/// Observed sequence status of one candidate replica endpoint.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReplicaStatus {
    /// Endpoint address (`host:port` or Unix socket path).
    pub endpoint: String,
    /// Last published sequence on this replica.
    pub seq: u64,
}

/// Selected query target and reported lag relative to `barrier_seq`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReadTarget {
    /// Chosen endpoint address.
    pub endpoint: String,
    /// True when routed to a read replica instead of Primary.
    pub is_replica: bool,
    /// Staleness behind `barrier_seq` (`0` for Primary or up-to-date replica).
    pub lag_seq: u64,
}

/// Select the freshest replica meeting `max_staleness_seq` relative to `barrier_seq`,
/// otherwise fall back to `primary`.
#[must_use]
pub fn select_read_target(
    primary: &str,
    replicas: &[ReplicaStatus],
    barrier_seq: u64,
    max_staleness_seq: u64,
) -> ReadTarget {
    let best = replicas
        .iter()
        .filter(|r| !r.endpoint.trim().is_empty())
        .filter(|r| barrier_seq.saturating_sub(r.seq) <= max_staleness_seq)
        .max_by_key(|r| r.seq);
    match best {
        Some(r) => ReadTarget {
            endpoint: r.endpoint.clone(),
            is_replica: true,
            lag_seq: barrier_seq.saturating_sub(r.seq),
        },
        None => ReadTarget {
            endpoint: primary.to_owned(),
            is_replica: false,
            lag_seq: 0,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_route_picks_freshest_within_bound_or_falls_back_to_primary() {
        let replicas = [
            ReplicaStatus {
                endpoint: "rep-a:6820".into(),
                seq: 90,
            },
            ReplicaStatus {
                endpoint: "rep-b:6820".into(),
                seq: 98,
            },
        ];
        assert_eq!(
            select_read_target("primary:6817", &replicas, 100, 5),
            ReadTarget {
                endpoint: "rep-b:6820".into(),
                is_replica: true,
                lag_seq: 2,
            }
        );
        // Tight barrier forces fallback to Primary.
        assert_eq!(
            select_read_target("primary:6817", &replicas, 100, 1),
            ReadTarget {
                endpoint: "primary:6817".into(),
                is_replica: false,
                lag_seq: 0,
            }
        );
        // No replicas configured uses Primary.
        assert_eq!(
            select_read_target("primary:6817", &[], 100, 10),
            ReadTarget {
                endpoint: "primary:6817".into(),
                is_replica: false,
                lag_seq: 0,
            }
        );
    }
}
