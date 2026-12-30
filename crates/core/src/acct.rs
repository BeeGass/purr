//! Accounts: the tree of associations, QOS, their limits and what they have used. See
//! `docs/design/accounts.md`.
//!
//! An association is an account, or a user of an account, optionally for one partition only.
//! Association 1 is the root account. What a change does is decided here and recorded as a
//! [`Change`], which [`Accounts::apply`] carries out again at recovery.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

mod access;
mod caps;
mod change;
mod db;
mod limits;
pub mod op;
mod ops;
mod policy;
mod qos;
mod reason;
mod shares;
mod tres;
mod usage;
pub mod wckey;

pub use access::{Asked, Grant, Refusal};
pub use caps::{Cap, Overrides, Profile, Subject, Whose};
pub use change::{Change, Charge};
pub use db::Accounts;
pub use limits::{Amount, Count, Limits, Tres, tres_order};
pub(crate) use ops::{Context, Role};
pub use ops::{Line, Outcome};
pub use policy::{Enforce, Policy, PriorityFlags, ResetPeriod};
pub use qos::{PreemptMode, Preempted, Qos, QosFlags};
pub use reason::{Bound, Exceeded, TresClass};
pub use shares::{FairShare, Share, classic_factor};
pub use tres::{on_node, tres_of};
pub use usage::{Books, PER_MINUTE, PER_SECOND, Usage, decayed, gathered};

#[cfg(test)]
mod tests;

/// The account that everything hangs below, its user and association.
pub const ROOT: &str = "root";
/// The association of the root account.
pub const ROOT_ASSOC: u32 = 1;
/// The quality of service that every cluster has.
pub const NORMAL: &str = "normal";
/// Its id.
pub const NORMAL_QOS: u32 = 1;

/// Millionths, the unit of the factors of a QOS.
pub const ONE: u64 = 1_000_000;

/// The shares of an association in fair share.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Shares {
    /// So many.
    Count(u32),
    /// `Fairshare=parent`: it counts as part of its parent.
    Parent,
}

impl Default for Shares {
    fn default() -> Self {
        Self::Count(1)
    }
}

/// What a user may do with the accounts.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Admin {
    /// Nothing beyond their own.
    #[default]
    None,
    /// Everything to do with accounts and other people's jobs.
    Operator,
    /// The same, and everything an operator of the cluster may.
    Administrator,
}

/// An account.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Account {
    /// `Description`.
    pub description: String,
    /// `Organization`.
    pub organization: String,
    /// The flag `UsersAreCoords`.
    pub users_are_coords: bool,
    /// Users who coordinate it and all below it.
    pub coordinators: BTreeSet<String>,
}

/// A user.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct User {
    /// The account of jobs that name none.
    pub default_account: Option<String>,
    /// `AdminLevel`.
    pub admin: Admin,
}

/// A node of the tree: an account, or a user of one.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Assoc {
    /// The account.
    pub account: String,
    /// The user; none for the account itself.
    pub user: Option<String>,
    /// The only partition it is for, if any.
    pub partition: Option<String>,
    /// The association above it; zero for the root.
    pub parent: u32,
    /// Fair share.
    pub shares: Shares,
    /// Its limits.
    pub limits: Limits,
    /// `Priority`, for the association factor.
    pub priority: Option<u32>,
    /// `DefaultQOS`.
    pub default_qos: Option<String>,
    /// The QOS that may be used, as written: names to have, or `+name` and `-name` to add to
    /// and take from those of the parent. Empty takes over those of the parent.
    pub qos: Vec<String>,
}

/// Kind of tracked cluster resource in accounting.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
pub enum ResourceType {
    /// Floating or pooled license seats.
    #[default]
    License,
}

impl ResourceType {
    /// Canonical lowercase name used by `sacctmgr`.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::License => "license",
        }
    }
}

/// A cluster resource managed in accounting (for example, a license pool).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Resource {
    /// Resource kind.
    pub kind: ResourceType,
    /// Resource name.
    pub name: String,
    /// Optional server name (for `name@server` keys).
    pub server: Option<String>,
    /// Optional server type (for example, `flexlm`).
    pub server_type: Option<String>,
    /// Human-readable description.
    pub description: String,
    /// Total configured seat/unit count.
    pub count: u32,
    /// Percentage (`0..=100`) of `count` allowed on this cluster.
    pub allowed: u8,
}

/// Canonical lookup key for a license resource (`name` or `name@server`).
#[must_use]
pub fn license_key(name: &str, server: Option<&str>) -> String {
    match server.filter(|s| !s.is_empty()) {
        Some(server) => format!("{name}@{server}"),
        None => name.to_owned(),
    }
}
