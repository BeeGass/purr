//! Multi-cluster remote license lease and outage conservation model (`T6.2.4.1`).
//!
//! Ensures leased remote licenses never oversubscribe across disconnected clusters:
//! while the remote license server is unreachable, new remote grants fail closed
//! and existing leases remain counted until explicitly released or expired after
//! reconciliation.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::ids::JobId;
use crate::time::Time;

/// Status of one remote license pool as seen by this cluster.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemotePool {
    /// Server endpoint identifier.
    pub server: String,
    /// Total tokens granted to this cluster at last sync.
    pub quota: u32,
    /// Tokens currently leased to jobs on this cluster.
    pub leased: u32,
    /// Whether the remote server link is currently healthy.
    pub connected: bool,
    /// Timestamp of last successful sync.
    pub last_sync: Time,
}

/// Active remote license lease held by one job.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteLease {
    /// License pool name.
    pub name: String,
    /// Token count held.
    pub count: u32,
    /// Lease expiration deadline.
    pub expires_at: Time,
}

/// Zero-I/O tracker conserving remote licenses across outages and reconnects.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteLicenseBook {
    pools: BTreeMap<String, RemotePool>,
    leases: BTreeMap<(JobId, String), RemoteLease>,
}

impl RemoteLicenseBook {
    /// Register or refresh a remote pool quota after a successful sync.
    pub fn sync_pool(&mut self, name: &str, server: &str, quota: u32, now: Time) {
        let entry = self
            .pools
            .entry(name.to_owned())
            .or_insert_with(|| RemotePool {
                server: server.to_owned(),
                quota,
                leased: 0,
                connected: true,
                last_sync: now,
            });
        server.clone_into(&mut entry.server);
        entry.quota = quota;
        entry.connected = true;
        entry.last_sync = now;
    }

    /// Mark a remote pool disconnected (new grants fail closed; existing leases remain held).
    pub fn mark_disconnected(&mut self, name: &str) {
        if let Some(pool) = self.pools.get_mut(name) {
            pool.connected = false;
        }
    }

    /// Free tokens available for new grants (`0` while disconnected or over quota).
    #[must_use]
    pub fn available(&self, name: &str) -> u32 {
        let Some(pool) = self.pools.get(name) else {
            return 0;
        };
        if !pool.connected {
            return 0;
        }
        pool.quota.saturating_sub(pool.leased)
    }

    /// Reserve `count` remote tokens for `job` until `expires_at`.
    pub fn acquire(&mut self, job: JobId, name: &str, count: u32, expires_at: Time) -> bool {
        if count == 0 || self.available(name) < count {
            return false;
        }
        let key = (job, name.to_owned());
        if self.leases.contains_key(&key) {
            return false;
        }
        if let Some(pool) = self.pools.get_mut(name) {
            pool.leased = pool.leased.saturating_add(count);
        } else {
            return false;
        }
        self.leases.insert(
            key,
            RemoteLease {
                name: name.to_owned(),
                count,
                expires_at,
            },
        );
        true
    }

    /// Release tokens held by `job` for `name`.
    pub fn release(&mut self, job: JobId, name: &str) -> u32 {
        let Some(lease) = self.leases.remove(&(job, name.to_owned())) else {
            return 0;
        };
        if let Some(pool) = self.pools.get_mut(name) {
            pool.leased = pool.leased.saturating_sub(lease.count);
        }
        lease.count
    }

    /// Reconcile expired leases at `now` and return `(job, name, count)` freed.
    pub fn expire_at(&mut self, now: Time) -> Vec<(JobId, String, u32)> {
        let expired: Vec<(JobId, String)> = self
            .leases
            .iter()
            .filter(|(_, lease)| lease.expires_at <= now)
            .map(|(k, _)| k.clone())
            .collect();
        let mut out = Vec::with_capacity(expired.len());
        for (job, name) in expired {
            let count = self.release(job, &name);
            out.push((job, name, count));
        }
        out
    }

    /// Current leased count for `name` (even while disconnected).
    #[must_use]
    pub fn leased(&self, name: &str) -> u32 {
        self.pools.get(name).map_or(0, |p| p.leased)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_licenses_conserve_across_outage_and_reconnect() {
        let mut book = RemoteLicenseBook::default();
        book.sync_pool("matlab", "lic-srv:7000", 10, Time::from_secs(0));
        assert!(book.acquire(JobId(1), "matlab", 6, Time::from_secs(100)));
        assert_eq!(book.available("matlab"), 4);

        // Server outage: new acquisitions fail closed while existing lease stays conserved.
        book.mark_disconnected("matlab");
        assert_eq!(book.available("matlab"), 0);
        assert!(!book.acquire(JobId(2), "matlab", 1, Time::from_secs(100)));
        assert_eq!(book.leased("matlab"), 6);

        // Reconnect with reduced quota=5: available stays 0 until leases drain below 5.
        book.sync_pool("matlab", "lic-srv:7000", 5, Time::from_secs(50));
        assert_eq!(book.available("matlab"), 0);

        // Expiry frees JobId(1) cleanly.
        assert_eq!(
            book.expire_at(Time::from_secs(100)),
            vec![(JobId(1), "matlab".to_owned(), 6)]
        );
        assert_eq!(book.available("matlab"), 5);
    }
}
