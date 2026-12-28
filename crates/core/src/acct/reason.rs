//! Which limit holds a job, by the names Slurm gives its pending reasons.

use serde::{Deserialize, Serialize};

/// The kind of resource a limit is on, as far as a reason tells them apart.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum TresClass {
    /// `cpu`.
    Cpu,
    /// `mem`.
    Mem,
    /// `node`.
    Node,
    /// `billing`.
    Billing,
    /// `gres/...`.
    Gres,
    /// `license/...`.
    License,
    /// Anything else.
    Other,
}

impl TresClass {
    /// The kind of a resource by its name.
    #[must_use]
    pub fn of(name: &str) -> Self {
        match name {
            "cpu" => Self::Cpu,
            "mem" => Self::Mem,
            "node" => Self::Node,
            "billing" => Self::Billing,
            _ if name.starts_with("gres/") => Self::Gres,
            _ if name.starts_with("license/") => Self::License,
            _ => Self::Other,
        }
    }
}

/// What is limited. Those ending in `Pu` and `Pa` are per user and per account of a QOS. New
/// kinds are only added at the end.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[allow(missing_docs)]
pub enum Bound {
    GrpJobs,
    GrpSubmit,
    GrpWall,
    GrpTres,
    GrpTresMins,
    GrpTresRunMins,
    MaxJobs,
    MaxSubmit,
    MaxWall,
    MaxTresPj,
    MaxTresPn,
    MaxTresMinsPj,
    MaxJobsPu,
    MaxJobsPa,
    MaxSubmitPu,
    MaxSubmitPa,
    MaxTresPu,
    MaxTresPa,
    MaxTresRunMinsPu,
    MaxTresRunMinsPa,
    MinTresPj,
}

impl Bound {
    /// The name of the limit as `sacctmgr` sets it.
    #[must_use]
    pub const fn keyword(self) -> &'static str {
        match self {
            Self::GrpJobs => "GrpJobs",
            Self::GrpSubmit => "GrpSubmitJobs",
            Self::GrpWall => "GrpWall",
            Self::GrpTres => "GrpTRES",
            Self::GrpTresMins => "GrpTRESMins",
            Self::GrpTresRunMins => "GrpTRESRunMins",
            Self::MaxJobs => "MaxJobs",
            Self::MaxSubmit => "MaxSubmitJobs",
            Self::MaxWall => "MaxWall",
            Self::MaxTresPj => "MaxTRES",
            Self::MaxTresPn => "MaxTRESPerNode",
            Self::MaxTresMinsPj => "MaxTRESMins",
            Self::MaxJobsPu => "MaxJobsPerUser",
            Self::MaxJobsPa => "MaxJobsPerAccount",
            Self::MaxSubmitPu => "MaxSubmitJobsPerUser",
            Self::MaxSubmitPa => "MaxSubmitJobsPerAccount",
            Self::MaxTresPu => "MaxTRESPerUser",
            Self::MaxTresPa => "MaxTRESPerAccount",
            Self::MaxTresRunMinsPu => "MaxTRESRunMinsPerUser",
            Self::MaxTresRunMinsPa => "MaxTRESRunMinsPerAccount",
            Self::MinTresPj => "MinTRES",
        }
    }
}

/// A limit that a job would break.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Exceeded {
    /// What is limited.
    pub bound: Bound,
    /// On which resource; [`TresClass::Cpu`] where the bound is not about one.
    pub tres: TresClass,
    /// True if the limit is a QOS's.
    pub qos: bool,
}

/// One name for each [`TresClass`], in its order.
macro_rules! by_tres {
    ($($name:literal),*) => {
        [$($name),*]
    };
}

impl Exceeded {
    /// The name Slurm prints.
    #[must_use]
    #[rustfmt::skip]
    pub const fn name(self) -> &'static str {
        use Bound as B;
        let names: [&str; 7] = match (self.bound, self.qos) {
            (B::GrpJobs, false) => ["AssocGrpJobsLimit"; 7],
            (B::GrpJobs, true) => ["QOSGrpJobsLimit"; 7],
            (B::GrpSubmit, false) => ["AssocGrpSubmitJobsLimit"; 7],
            (B::GrpSubmit, true) => ["QOSGrpSubmitJobsLimit"; 7],
            (B::GrpWall, false) => ["AssocGrpWallLimit"; 7],
            (B::GrpWall, true) => ["QOSGrpWallLimit"; 7],
            (B::MaxJobs, _) => ["AssocMaxJobsLimit"; 7],
            (B::MaxSubmit, _) => ["AssocMaxSubmitJobLimit"; 7],
            (B::MaxWall, false) => ["AssocMaxWallDurationPerJobLimit"; 7],
            (B::MaxWall, true) => ["QOSMaxWallDurationPerJobLimit"; 7],
            (B::MaxJobsPu, _) => ["QOSMaxJobsPerUserLimit"; 7],
            (B::MaxJobsPa, _) => ["MaxJobsPerAccount"; 7],
            (B::MaxSubmitPu, _) => ["QOSMaxSubmitJobPerUserLimit"; 7],
            (B::MaxSubmitPa, _) => ["MaxSubmitJobsPerAccount"; 7],
            (B::GrpTres, false) => by_tres!("AssocGrpCpuLimit", "AssocGrpMemLimit",
                "AssocGrpNodeLimit", "AssocGrpBilling", "AssocGrpGRES", "AssocGrpLicense",
                "AssocGrpUnknown"),
            (B::GrpTres, true) => by_tres!("QOSGrpCpuLimit", "QOSGrpMemLimit",
                "QOSGrpNodeLimit", "QOSGrpBilling", "QOSGrpGRES", "QOSGrpLicense",
                "QOSGrpUnknown"),
            (B::GrpTresMins, false) => by_tres!("AssocGrpCPUMinutesLimit", "AssocGrpMemMinutes",
                "AssocGrpNodeMinutes", "AssocGrpBillingMinutes", "AssocGrpGRESMinutes",
                "AssocGrpLicenseMinutes", "AssocGrpUnknownMinutes"),
            (B::GrpTresMins, true) => by_tres!("QOSGrpCPUMinutesLimit", "QOSGrpMemoryMinutes",
                "QOSGrpNodeMinutes", "QOSGrpBillingMinutes", "QOSGrpGRESMinutes",
                "QOSGrpLicenseMinutes", "QOSGrpUnknownMinutes"),
            (B::GrpTresRunMins, false) => by_tres!("AssocGrpCPURunMinutesLimit",
                "AssocGrpMemRunMinutes", "AssocGrpNodeRunMinutes", "AssocGrpBillingRunMinutes",
                "AssocGrpGRESRunMinutes", "AssocGrpLicenseRunMinutes", "AssocGrpUnknownRunMinutes"),
            (B::GrpTresRunMins, true) => by_tres!("QOSGrpCPURunMinutesLimit",
                "QOSGrpMemoryRunMinutes", "QOSGrpNodeRunMinutes", "QOSGrpBillingRunMinutes",
                "QOSGrpGRESRunMinutes", "QOSGrpLicenseRunMinutes", "QOSGrpUnknownRunMinutes"),
            (B::MaxTresPj, false) => by_tres!("AssocMaxCpuPerJobLimit", "AssocMaxMemPerJob",
                "AssocMaxNodePerJobLimit", "AssocMaxBillingPerJob", "AssocMaxGRESPerJob",
                "AssocMaxLicensePerJob", "AssocMaxUnknownPerJob"),
            (B::MaxTresPj, true) => by_tres!("QOSMaxCpuPerJobLimit", "QOSMaxMemoryPerJob",
                "QOSMaxNodePerJobLimit", "QOSMaxBillingPerJob", "QOSMaxGRESPerJob",
                "QOSMaxLicensePerJob", "QOSMaxUnknownPerJob"),
            (B::MaxTresPn, false) => by_tres!("AssocMaxCpuPerNode", "AssocMaxMemPerNode",
                "AssocMaxNodePerJobLimit", "AssocMaxBillingPerNode", "AssocMaxGRESPerNode",
                "AssocMaxLicensePerJob", "AssocMaxUnknownPerNode"),
            (B::MaxTresPn, true) => by_tres!("QOSMaxCpuPerNode", "QOSMaxMemoryPerNode",
                "QOSMaxNodePerJobLimit", "QOSMaxBillingPerNode", "QOSMaxGRESPerNode",
                "QOSMaxLicensePerJob", "QOSMaxUnknownPerNode"),
            (B::MaxTresMinsPj, false) => by_tres!("AssocMaxCpuMinutesPerJobLimit",
                "AssocMaxMemMinutesPerJob", "AssocMaxNodeMinutesPerJob",
                "AssocMaxBillingMinutesPerJob", "AssocMaxGRESMinutesPerJob",
                "AssocMaxLicenseMinutesPerJob", "AssocMaxUnknownMinutesPerJob"),
            (B::MaxTresMinsPj, true) => by_tres!("QOSMaxCpuMinutesPerJobLimit",
                "QOSMaxMemoryMinutesPerJob", "QOSMaxNodeMinutesPerJob",
                "QOSMaxBillingMinutesPerJob", "QOSMaxGRESMinutesPerJob",
                "QOSMaxLicenseMinutesPerJob", "QOSMaxUnknownMinutesPerJob"),
            (B::MaxTresPu, _) => by_tres!("QOSMaxCpuPerUserLimit", "QOSMaxMemoryPerUser",
                "QOSMaxNodePerUserLimit", "QOSMaxBillingPerUser", "QOSMaxGRESPerUser",
                "QOSMaxLicensePerUser", "QOSMaxUnknownPerUser"),
            (B::MaxTresPa, _) => by_tres!("MaxCpuPerAccount", "MaxMemoryPerAccount",
                "MaxNodePerAccount", "MaxBillingPerAccount", "MaxGRESPerAccount",
                "MaxLicensePerAccount", "MaxUnknownPerAccount"),
            (B::MaxTresRunMinsPu, _) => by_tres!("MaxCpuRunMinsPerUser",
                "MaxMemoryRunMinsPerUser", "MaxNodeRunMinsPerUser", "MaxBillingRunMinsPerUser",
                "MaxGRESRunMinsPerUser", "MaxLicenseRunMinsPerUser", "MaxUnknownRunMinsPerUser"),
            (B::MaxTresRunMinsPa, _) => by_tres!("MaxCpuRunMinsPerAccount",
                "MaxMemoryRunMinsPerAccount", "MaxNodeRunMinsPerAccount",
                "MaxBillingRunMinsPerAccount", "MaxGRESRunMinsPerAccount",
                "MaxLicenseRunMinsPerAccount", "MaxUnknownRunMinsPerAccount"),
            (B::MinTresPj, _) => by_tres!("QOSMinCpuNotSatisfied", "QOSMinMemory", "QOSMinNode",
                "QOSMinBilling", "QOSMinGRES", "QOSMinLicense", "QOSMinUnknown"),
        };
        names[self.tres as usize]
    }
}

#[cfg(test)]
mod tests;
