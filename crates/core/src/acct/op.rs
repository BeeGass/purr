//! What `sacctmgr` asks for. Names are in lower case, as Slurm keeps them.

use serde::{Deserialize, Serialize};

use super::{Admin, Amount, Count, PreemptMode, ResourceType, Shares};

/// What an operation is about.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Entity {
    /// Accounts.
    Account,
    /// Users.
    User,
    /// QOS.
    Qos,
    /// The own cluster: its root association.
    Cluster,
    /// Coordinators.
    Coordinator,
    /// Cluster resources (such as licenses).
    Resource,
}

/// How a list is changed: `qos=a`, `qos+=a` or `qos-=a`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ListOp {
    /// Exactly these.
    Set,
    /// These as well.
    Add,
    /// Not these.
    Remove,
}

/// What `set` says, or what `add` gives a new record. What is absent is not changed. An inner
/// `None` puts a value back to its default, as `-1` does.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Settings {
    /// `Description`.
    pub description: Option<String>,
    /// `Organization`.
    pub organization: Option<String>,
    /// `Parent` of an account.
    pub parent: Option<String>,
    /// `DefaultAccount` of a user.
    pub default_account: Option<String>,
    /// `NewName`.
    pub new_name: Option<String>,
    /// `AdminLevel`.
    pub admin: Option<Admin>,
    /// `Flags=UsersAreCoords` or `NoUsersAreCoords`.
    pub users_are_coords: Option<bool>,
    /// `Fairshare`.
    pub shares: Option<Option<Shares>>,
    /// `Priority` of an association or a QOS.
    pub priority: Option<Option<u32>>,
    /// `DefaultQOS`.
    pub default_qos: Option<Option<String>>,
    /// `QOS`, `QOS+=` and `QOS-=`.
    pub qos: Vec<(ListOp, Vec<String>)>,
    /// Limits that are a number.
    pub counts: Vec<(Count, Option<u64>)>,
    /// Limits on a kind of resource: what, which resource, how, and how much.
    pub tres: Vec<(Amount, String, ListOp, Option<u64>)>,
    /// `Flags` of a QOS, by bit mask.
    pub flags: Vec<(ListOp, u32)>,
    /// `UsageFactor` in millionths.
    pub usage_factor: Option<Option<u64>>,
    /// `UsageThreshold` in millionths.
    pub usage_threshold: Option<Option<u64>>,
    /// `LimitFactor` in millionths.
    pub limit_factor: Option<Option<u64>>,
    /// `GraceTime` in seconds.
    pub grace_secs: Option<Option<u32>>,
    /// `Preempt`.
    pub preempt: Vec<(ListOp, Vec<String>)>,
    /// `PreemptMode`.
    pub preempt_mode: Option<Option<PreemptMode>>,
    /// `PreemptExemptTime` in seconds.
    pub preempt_exempt_secs: Option<Option<u32>>,
    /// `RawUsage=0`.
    pub reset_usage: bool,
    /// Resource type (for `resource`).
    pub resource_type: Option<ResourceType>,
    /// License server name.
    pub server: Option<String>,
    /// License server type.
    pub server_type: Option<String>,
    /// Total count of a resource.
    pub count: Option<Option<u32>>,
    /// Percentage of a resource allowed on this cluster.
    pub allowed: Option<Option<u8>>,
}

/// What `where` says. Empty lists do not restrict anything.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Filter {
    /// Names of the entity itself.
    pub names: Vec<String>,
    /// Accounts.
    pub accounts: Vec<String>,
    /// Users.
    pub users: Vec<String>,
    /// Partitions; the empty string stands for none.
    pub partitions: Vec<String>,
    /// Clusters.
    pub clusters: Vec<String>,
    /// Parent accounts.
    pub parents: Vec<String>,
    /// Organizations.
    pub organizations: Vec<String>,
    /// Descriptions.
    pub descriptions: Vec<String>,
    /// Default accounts of users.
    pub default_accounts: Vec<String>,
    /// Admin level of users.
    pub admin: Option<Admin>,
    /// Resource server names.
    pub servers: Vec<String>,
    /// Resource server types.
    pub server_types: Vec<String>,
    /// Resource type filter.
    pub resource_type: Option<ResourceType>,
}

impl Filter {
    /// True if there is no condition.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

/// Something to be done to the accounts.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Op {
    /// `add account`.
    AddAccounts {
        /// Their names.
        names: Vec<String>,
        /// What they are like.
        settings: Settings,
    },
    /// `add user`: associations of users with accounts.
    AddUsers {
        /// Their names.
        names: Vec<String>,
        /// The accounts; none to only change the users.
        accounts: Vec<String>,
        /// Partitions, one association for each; none for any partition.
        partitions: Vec<String>,
        /// What they are like.
        settings: Settings,
    },
    /// `add qos`.
    AddQos {
        /// Their names.
        names: Vec<String>,
        /// What they are like.
        settings: Settings,
    },
    /// `add cluster`, which can only be the own one.
    AddCluster(String),
    /// `add coordinator`.
    AddCoordinators {
        /// The accounts.
        accounts: Vec<String>,
        /// The users.
        users: Vec<String>,
    },
    /// `modify`.
    Modify {
        /// What.
        entity: Entity,
        /// Which of them.
        filter: Filter,
        /// How.
        settings: Box<Settings>,
    },
    /// `delete`.
    Remove {
        /// What.
        entity: Entity,
        /// Which of them.
        filter: Filter,
    },
    /// `load`: additions in order; what exists already is made like the file says. With
    /// `clean`, everything but the root account is removed first.
    Load {
        /// What the file says, in its order.
        ops: Vec<Op>,
        /// `load file=... clean`.
        clean: bool,
    },
    /// `add resource`.
    AddResources {
        /// Resource names.
        names: Vec<String>,
        /// Attributes to assign.
        settings: Settings,
    },
}
