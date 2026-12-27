//! What the commands about accounts and priorities ask for.

use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::acct::{Accounts, Books, Policy, Tres, Whose};
use crate::cluster::PriorityWeights;
use crate::ids::JobId;
use crate::time::Time;

/// The accounts as they are, for `sacctmgr`, `sshare` and `scontrol show assoc_mgr`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct AccountsView {
    /// `ClusterName`.
    pub cluster: String,
    /// The database.
    pub accounts: Arc<Accounts>,
    /// What each association and QOS has used by `now`, what running jobs have gathered
    /// included.
    pub usage: Books,
    /// The fair-share factors in use for priorities.
    pub factors: Vec<(u32, f64)>,
    /// What running jobs hold of each group that has a limit, and how many they are.
    pub held: Vec<(Whose, u64, Tres)>,
    /// What running jobs are still to use of each association, in resource minutes.
    pub remaining: Vec<(u32, Tres)>,
    /// Jobs that are not over in each group that limits them.
    pub submitted: Vec<(Whose, u64)>,
    /// The names of all resources, in the order `sacctmgr show tres` numbers them.
    pub tres: Vec<String>,
    /// How usage decays and fair share is computed.
    pub policy: Policy,
    /// When this is true.
    pub now: Time,
}

/// The factors of the priority of one waiting job, as they add up.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Factors {
    /// Age.
    pub age: i64,
    /// Association.
    pub assoc: i64,
    /// Fair share.
    pub fair_share: i64,
    /// Job size.
    pub job_size: i64,
    /// Partition.
    pub partition: i64,
    /// QOS.
    pub qos: i64,
    /// Each resource of `PriorityWeightTRES`.
    pub tres: Vec<(String, i64)>,
    /// `Nice`, which is taken away.
    pub nice: i64,
    /// What the others are added to when no factor of accounting has a weight.
    pub base: i64,
}

impl Factors {
    /// What they come to: between one, since zero means held, and the largest.
    pub fn total(&self) -> u32 {
        let resources: i64 = self.tres.iter().map(|(_, v)| v).sum();
        let sum = self.base
            + self.age
            + self.assoc
            + self.fair_share
            + self.job_size
            + self.partition
            + self.qos
            + resources
            - self.nice;
        u32::try_from(sum.clamp(1, i64::from(u32::MAX) - 1)).unwrap_or(1)
    }
}

/// A waiting job as `sprio` shows it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PriorityRow {
    /// The job.
    pub job: JobId,
    /// Its partition.
    pub partition: String,
    /// Its user.
    pub uid: u32,
    /// Its account.
    pub account: Option<String>,
    /// Its QOS.
    pub qos: Option<String>,
    /// Its priority now.
    pub priority: u32,
    /// What it is made of.
    pub factors: Factors,
}

/// What `sprio` asks for.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct PrioritiesView {
    /// The waiting jobs.
    pub jobs: Vec<PriorityRow>,
    /// The weights in use.
    pub weights: PriorityWeights,
    /// `PriorityWeightTRES`.
    pub tres_weights: Vec<(String, u32)>,
}

/// What `sreport` asks for.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReportFilter {
    /// The beginning of the period.
    pub start: Time,
    /// Its end.
    pub end: Time,
    /// Job sizes: the fewest processors of each class but the smallest.
    pub sizes: Vec<u32>,
}

/// The resource seconds that the jobs of one account and user held in a period.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Held {
    /// The account; empty for jobs without one.
    pub account: String,
    /// The user.
    pub uid: u32,
    /// Seconds of each resource, in the order of [`ReportView::tres`].
    pub seconds: Vec<u64>,
}

/// The jobs of one account and size class that ran in a period.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Sizes {
    /// The account.
    pub account: String,
    /// Which class of [`ReportFilter::sizes`], counted from the smallest.
    pub class: u32,
    /// How many ran.
    pub jobs: u64,
    /// Their processor seconds within the period.
    pub cpu_seconds: u64,
}

/// One occurrence of a reservation within a period.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Reserved {
    /// Its name.
    pub name: String,
    /// When it began.
    pub from: Time,
    /// When it ends.
    pub until: Time,
    /// Resource seconds that were reserved.
    pub reserved: Vec<u64>,
    /// Resource seconds that its jobs held of those.
    pub used: Vec<u64>,
}

/// The answer to [`ReportFilter`], added up from the records of jobs.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ReportView {
    /// `ClusterName`.
    pub cluster: String,
    /// The beginning of the period.
    pub start: Time,
    /// Its end, at most now.
    pub end: Time,
    /// The names of the resources.
    pub tres: Vec<String>,
    /// The configured amount of each.
    pub configured: Vec<u64>,
    /// What accounts and users held.
    pub held: Vec<Held>,
    /// Jobs by account and size.
    pub sizes: Vec<Sizes>,
    /// Reservations, as far as they are still configured.
    pub reservations: Vec<Reserved>,
}
