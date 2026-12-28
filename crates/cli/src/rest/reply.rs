//! Why a request was not carried out, and with which status HTTP says so.

use purr_core::msg::{ApiError, ErrorCode};

use crate::ctl::{self, CtlError};
use crate::json::Remark;

/// A request that failed.
#[derive(Debug)]
pub(super) struct Failure {
    pub(super) status: u16,
    pub(super) errors: Vec<Remark>,
}

impl Failure {
    /// `error` is Slurm's short text, `source` what failed.
    pub(super) fn new(
        status: u16,
        error: &str,
        description: impl Into<String>,
        source: &str,
    ) -> Self {
        let error = Remark {
            description: description.into(),
            error: error.to_owned(),
            source: source.to_owned(),
        };
        Self {
            status,
            errors: vec![error],
        }
    }

    /// The request itself makes no sense.
    pub(super) fn bad(description: impl Into<String>) -> Self {
        let why = ErrorCode::Invalid.text();
        Self::new(400, why, description, "request")
    }

    /// What is asked for is not there.
    pub(super) fn missing(code: ErrorCode, description: impl Into<String>, source: &str) -> Self {
        Self::new(404, code.text(), description, source)
    }

    /// As the controller refused it.
    pub(super) fn refused(why: &ApiError, source: &str) -> Self {
        // Slurm gives whoever is not believed no hint; the logs of the controller say more.
        if why.code == ErrorCode::Authentication {
            let text = "Authentication failure";
            return Self::new(401, why.code.text(), text, source);
        }
        let text = why.reason();
        let description = match ctl::detail(why) {
            // A name alone says nothing without what is wrong with it.
            Some(name) if !name.contains(' ') => format!("{text}: {name}"),
            Some(detail) => detail.to_owned(),
            None => text.to_owned(),
        };
        Self::new(status(why.code), text, description, source)
    }

    /// As the way to the controller failed. `source` names what was tried, as Slurm names
    /// its calls.
    pub(super) fn lost(why: &CtlError, source: &str) -> Self {
        match why {
            CtlError::Refused(why) => Self::refused(why, source),
            why => Self::new(502, &why.to_string(), why.to_string(), source),
        }
    }
}

/// For `map_err`: [`Failure::lost`] under the name of the call.
pub(super) fn during(source: &'static str) -> impl Fn(CtlError) -> Failure {
    move |why| Failure::lost(&why, source)
}

/// The status of an error of the controller.
pub(super) const fn status(code: ErrorCode) -> u16 {
    use ErrorCode as E;
    match code {
        E::Authentication => 401,
        E::AccessDenied | E::PartitionAccess | E::ReservationAccess | E::WrongUser => 403,
        E::InvalidJobId => 404,
        E::AlreadyDone
        | E::Pending
        | E::NotRunning
        | E::NotRequeueable
        | E::JobState
        | E::NodeTransition
        | E::ReservationBusy
        | E::PartitionUnavailable
        | E::ScopeEnded
        | E::ScopeStopped
        | E::Budget
        | E::Credits => 409,
        E::TooManyJobs | E::Rate | E::ScopeJobs => 429,
        E::Internal => 500,
        E::InvalidPartition
        | E::NodeConfig
        | E::Memory
        | E::Gres
        | E::InvalidNodeName
        | E::TimeLimit
        | E::NodeCount
        | E::Dependency
        | E::Array
        | E::BatchOnly
        | E::NodeState
        | E::Unsupported
        | E::Invalid
        | E::Feature
        | E::ScopeUnknown
        | E::ScopeRequired
        | E::KeyReused
        | E::Reservation
        | E::InvalidAccount
        | E::InvalidQos
        | E::AccountingPolicy
        | E::License
        | E::PreferFeature
        | E::Topology
        | E::Rejected
        | E::InvalidDeadline => 400,
    }
}
