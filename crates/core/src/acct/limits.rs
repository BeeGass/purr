//! The limits of associations and QOS: counts, and amounts of resources.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// Amounts of resources by their name: `cpu`, `mem` (in MB), `node`, `billing`, `gres/gpu`,
/// `gres/gpu:a100`.
pub type Tres = BTreeMap<String, u64>;

/// Where a kind of resource is listed: as `sacctmgr show tres` numbers them.
#[must_use]
pub fn tres_order(name: &str) -> (u8, &str) {
    let rank = match name {
        "cpu" => 1,
        "mem" => 2,
        "energy" => 3,
        "node" => 4,
        "billing" => 5,
        "fs/disk" => 6,
        "vmem" => 7,
        "pages" => 8,
        _ => 9,
    };
    (rank, name)
}

macro_rules! kinds {
    ($(#[$doc:meta])* $name:ident { $($(#[$inner:meta])* $variant:ident = $text:literal,)* }) => {
        $(#[$doc])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
        pub enum $name {
            $($(#[$inner])* $variant,)*
        }

        impl $name {
            /// Every one, in the order in which they are listed.
            pub const ALL: &'static [Self] = &[$(Self::$variant),*];

            /// How `sacctmgr` writes it.
            pub const fn name(self) -> &'static str {
                match self {
                    $(Self::$variant => $text,)*
                }
            }
        }
    };
}

kinds! {
    /// A limit that is one number. Those of walls are in minutes. New kinds are only added at
    /// the end.
    Count {
        /// Running jobs of the group.
        GrpJobs = "GrpJobs",
        /// Waiting jobs of the group that gain priority with age.
        GrpJobsAccrue = "GrpJobsAccrue",
        /// Jobs of the group that are not over.
        GrpSubmit = "GrpSubmitJobs",
        /// Wall minutes of the group's jobs together.
        GrpWall = "GrpWall",
        /// Running jobs of each user.
        MaxJobs = "MaxJobs",
        /// Waiting jobs of each user association that may gain age.
        MaxJobsAccrue = "MaxJobsAccrue",
        /// Jobs of each user that are not over.
        MaxSubmit = "MaxSubmitJobs",
        /// Wall minutes of one job.
        MaxWall = "MaxWallDurationPerJob",
        /// Running jobs of each user of a QOS.
        MaxJobsPu = "MaxJobsPU",
        /// Running jobs of each account of a QOS.
        MaxJobsPa = "MaxJobsPA",
        /// Jobs of each user of a QOS that are not over.
        MaxSubmitPu = "MaxSubmitJobsPU",
        /// Jobs of each account of a QOS that are not over.
        MaxSubmitPa = "MaxSubmitJobsPA",
        /// Waiting jobs of each user of this QOS that may gain age.
        MaxJobsAccruePu = "MaxJobsAccruePU",
        /// Waiting jobs of each account of this QOS that may gain age.
        MaxJobsAccruePa = "MaxJobsAccruePA",
        /// Jobs with less priority are not planned.
        MinPrioThreshold = "MinPrioThreshold",
    }
}

kinds! {
    /// A limit on amounts of resources. Those of minutes are in minutes. New kinds are only
    /// added at the end.
    Amount {
        /// Held by the running jobs of the group.
        GrpTres = "GrpTRES",
        /// Used by all jobs of the group, decayed.
        GrpTresMins = "GrpTRESMins",
        /// Still to be used by the running jobs of the group.
        GrpTresRunMins = "GrpTRESRunMins",
        /// Of one job.
        MaxTresPj = "MaxTRESPerJob",
        /// Of one job on one node.
        MaxTresPn = "MaxTRESPerNode",
        /// Of one job over its time limit.
        MaxTresMinsPj = "MaxTRESMinsPerJob",
        /// Held by the running jobs of each user of a QOS.
        MaxTresPu = "MaxTRESPerUser",
        /// Held by the running jobs of each account of a QOS.
        MaxTresPa = "MaxTRESPerAccount",
        /// Still to be used by the running jobs of each user of a QOS.
        MaxTresRunMinsPu = "MaxTRESRunMinsPerUser",
        /// The same for each account.
        MaxTresRunMinsPa = "MaxTRESRunMinsPerAccount",
        /// The least a job of a QOS may ask for.
        MinTresPj = "MinTRESPerJob",
    }
}

impl Count {
    /// True for a limit on each job or user, which an association takes over from the
    /// account above it. Limits on a whole group hold where they are written.
    #[must_use]
    pub const fn inherited(self) -> bool {
        !matches!(
            self,
            Self::GrpJobs | Self::GrpJobsAccrue | Self::GrpSubmit | Self::GrpWall
        )
    }
}

impl Amount {
    /// The same for a limit on resources.
    #[must_use]
    pub const fn inherited(self) -> bool {
        !matches!(
            self,
            Self::GrpTres | Self::GrpTresMins | Self::GrpTresRunMins
        )
    }
}

/// The limits of one association or QOS. What is absent is not limited.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Limits {
    /// Limits that are a number.
    pub counts: BTreeMap<Count, u64>,
    /// Limits on resources; a resource that is absent is not limited.
    pub tres: BTreeMap<Amount, Tres>,
}

impl Limits {
    /// A count, if limited.
    #[must_use]
    pub fn count(&self, kind: Count) -> Option<u64> {
        self.counts.get(&kind).copied()
    }

    /// The limit on a resource, if any.
    #[must_use]
    pub fn amount(&self, kind: Amount, tres: &str) -> Option<u64> {
        self.tres.get(&kind)?.get(tres).copied()
    }

    /// Sets or removes a count.
    pub fn set_count(&mut self, kind: Count, value: Option<u64>) {
        match value {
            Some(v) => self.counts.insert(kind, v),
            None => self.counts.remove(&kind),
        };
    }

    /// Sets or removes the limit on one resource.
    pub fn set_amount(&mut self, kind: Amount, tres: &str, value: Option<u64>) {
        match value {
            Some(v) => {
                self.tres
                    .entry(kind)
                    .or_default()
                    .insert(tres.to_owned(), v);
            }
            None => {
                if let Some(all) = self.tres.get_mut(&kind) {
                    all.remove(tres);
                    if all.is_empty() {
                        self.tres.remove(&kind);
                    }
                }
            }
        }
    }

    /// True if nothing is limited.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.counts.is_empty() && self.tres.is_empty()
    }
}

#[cfg(test)]
mod tests;
