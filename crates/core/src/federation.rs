//! A federation assigns each logical job to a single site. A lost reply
//! never authorizes a second choice. The home and the selected site keep
//! independent records even after the ordinary job has been purged.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::ids::JobId;
use crate::job::JobState;
use crate::state::Inconsistent;
use crate::time::Time;

/// The public part of a site's opt-in configuration.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Policy {
    /// Stable name of this federation.
    pub name: String,
    /// Controller that chooses and remembers one destination.
    pub home: String,
    /// All participants, in canonical order.
    pub sites: Vec<String>,
}

/// Names that can also be used as features or client identifiers.
#[must_use]
pub fn valid(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

/// The same binding travels to every site. It contains no key material.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Route {
    /// Federation name.
    pub federation: String,
    /// Controller that recorded the choice.
    pub home: String,
    /// Login name. Each controller also checks its mapping to a local UID.
    pub owner: String,
    /// The caller's permanent identifier.
    pub key: String,
    /// The only cluster allowed to run this work.
    pub site: String,
    /// Immutable resource, script and environment identity.
    pub digest: [u8; 32],
    /// Requested dataset tag.
    pub dataset: Option<String>,
    /// Required fabric tag.
    pub fabric: Option<String>,
    /// The payload includes an input for a site without the dataset.
    pub staged: bool,
}

impl Route {
    /// Validated independently at both ends of a dispatch.
    #[must_use]
    pub fn allowed(&self, policy: &Policy) -> bool {
        self.federation == policy.name
            && self.home == policy.home
            && policy.sites.contains(&self.site)
            && valid(&self.key)
            && self.dataset.as_deref().is_none_or(valid)
            && self.fabric.as_deref().is_none_or(valid)
            && (!self.staged || self.dataset.is_some())
    }
}

/// A short-lived grant. The receiver clears the authenticator before
/// handing the job to plugins, queue state, history or observers.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Dispatch {
    /// Immutable binding.
    pub route: Route,
    /// Only this operation is authorized.
    pub cancel: bool,
    /// Exclusive expiry.
    pub until: Time,
    /// Authenticator, only present on the private control channel.
    pub seal: [u8; 32],
}

impl std::fmt::Debug for Dispatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Dispatch")
            .field("route", &self.route)
            .field("cancel", &self.cancel)
            .finish_non_exhaustive()
    }
}

/// Requests from a federation client, authenticated separately by each site.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Action {
    /// Commit the first binding at home or return the existing one.
    Pin(Route),
    /// Look up one of my keys at a site.
    Show(String),
    /// My latest state for each key at the home site.
    Queue,
    /// Obtain a fresh dispatch or record a cancellation at home.
    Permit {
        /// Identifier in the caller's namespace.
        key: String,
        /// Revoke future dispatches for this binding.
        cancel: bool,
    },
    /// Install a cancellation fence on the selected site.
    Fence(Dispatch),
}

/// Durable, local observation of a logical job.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Record {
    /// The original selection.
    pub route: Route,
    /// The local identity at first use.
    pub uid: u32,
    /// The local job ID, only at the execution site.
    pub job: Option<JobId>,
    /// No later dispatch may be accepted.
    pub cancelled: bool,
    /// Final state, or a snapshot of the live state in a query.
    pub state: Option<JobState>,
}

/// Built from the event journal. There is deliberately no automatic key eviction.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Book(BTreeMap<String, BTreeMap<String, Record>>);

/// How an authenticated dispatch relates to the site's local receipt.
#[derive(Debug, PartialEq, Eq)]
pub enum Admission {
    /// Wrong destination, deadline passed or a cancellation fence exists.
    Refuse,
    /// No receipt. Run normal local admission checks.
    Admit,
    /// A previous delivery already committed this job.
    Known(JobId),
}

/// Local decision after checking the request and the immutable route.
#[must_use]
pub fn delivery(
    target: &str,
    site: &str,
    now: Time,
    until: Time,
    cancelled: bool,
    receipt: Option<JobId>,
) -> Admission {
    if target != site || now >= until || cancelled {
        Admission::Refuse
    } else {
        receipt.map_or(Admission::Admit, Admission::Known)
    }
}

impl Book {
    /// A restart must preserve the roles of this log and its authority.
    #[must_use]
    pub fn compatible(&self, policy: Option<&Policy>, cluster: &str) -> bool {
        self.0.values().flat_map(BTreeMap::values).all(|row| {
            policy.is_some_and(|p| row.route.allowed(p) && p.sites.iter().any(|s| s == cluster))
                && (row.route.home == cluster && row.job.is_none()
                    || row.route.site == cluster && (row.job.is_some() || row.cancelled))
        })
    }

    /// Recheck an approval queued for journal acknowledgement. A later
    /// cancellation may already have made a pending approval obsolete.
    #[must_use]
    pub fn current(&self, grant: &Dispatch) -> bool {
        self.lookup(&grant.route.owner, &grant.route.key)
            .is_some_and(|r| r.route == grant.route && r.cancelled == grant.cancel)
    }

    pub(crate) fn lookup(&self, user: &str, key: &str) -> Option<&Record> {
        self.0.get(user)?.get(key)
    }

    pub(crate) fn user(&self, user: &str) -> impl Iterator<Item = &Record> {
        self.0.get(user).into_iter().flat_map(|rows| rows.values())
    }

    /// Never discard an earlier binding to admit a new one.
    pub(crate) fn room(&self, user: &str) -> bool {
        self.0.get(user).is_none_or(|u| u.len() < 4096)
            && self.0.values().map(BTreeMap::len).sum::<usize>() < 65_536
    }

    pub(crate) fn record(
        &mut self,
        uid: u32,
        route: &Route,
        cancel: bool,
        id: Option<JobId>,
    ) -> Result<(), Inconsistent> {
        let rows = self.0.entry(route.owner.clone()).or_default();
        let row = rows.entry(route.key.clone()).or_insert_with(|| Record {
            uid,
            route: route.clone(),
            job: None,
            cancelled: false,
            state: None,
        });
        if row.route != *route
            || row.uid != uid
            || id.is_some() && (row.cancelled || row.job.is_some())
        {
            return Err(Inconsistent("conflicting federation binding".into()));
        }
        row.cancelled |= cancel;
        row.job = row.job.or(id);
        Ok(())
    }

    pub(crate) fn finished(
        &mut self,
        route: &Route,
        id: JobId,
        state: JobState,
    ) -> Result<(), Inconsistent> {
        let row = self
            .0
            .get_mut(&route.owner)
            .and_then(|rows| rows.get_mut(&route.key))
            .filter(|r| r.job == Some(id) && r.route == *route)
            .ok_or_else(|| Inconsistent("missing federation receipt".into()))?;
        row.state = Some(state);
        Ok(())
    }
}
