//! A small intersection of the local client protocols. A connection keeps
//! its original version. Do not generalize this to peers, tokens or node
//! operations. Unsupported variants fail before they reach the controller.

use purr_core::cluster::NodeAdmin;
use purr_core::job::{EndCause, Hold, Job, Reason};
use purr_core::msg::{ApiError, ErrorCode, PROTOCOL, Reply, Request};
use purr_core::spec::{DepTerm, JobKind, JobSpec};
use purr_core::view::{Answer, Query};
use purr_net::{ClientMsg, ServerMsg};

pub(crate) const fn supported(protocol: u32) -> bool {
    matches!(protocol, 1..=5)
}

fn spec_fits(version: u32, spec: &JobSpec) -> bool {
    version >= 3
        || (spec
            .res
            .constraint
            .as_ref()
            .is_none_or(purr_core::spec::Constraint::known_to_first_client)
            && !spec
                .dependency
                .as_ref()
                .is_some_and(|d| d.terms.iter().any(|c| matches!(c, DepTerm::AfterIf(..)))))
}

pub(crate) fn allowed(version: u32, message: &ClientMsg) -> bool {
    if version == PROTOCOL {
        return true;
    }
    supported(version)
        && match message {
            ClientMsg::Submit { spec, .. } => {
                spec.kind == JobKind::Batch && !spec.tied && spec_fits(version, spec)
            }
            ClientMsg::Query(
                Query::Jobs(_)
                | Query::History(_)
                | Query::Ping
                | Query::Script(_)
                | Query::Config
                | Query::Cluster,
            )
            | ClientMsg::Request(
                Request::Cancel { .. } | Request::Hold { .. } | Request::Release(_),
            ) => true,
            ClientMsg::Query(Query::Accounting) => version >= 2,
            ClientMsg::Query(
                Query::Stats
                | Query::Queue(_)
                | Query::Explain(_)
                | Query::News(_)
                | Query::Scopes(_)
                | Query::Accounts
                | Query::Priorities
                | Query::Report(_)
                | Query::Bundle(_)
                | Query::ExportConfig
                | Query::Crontab(_)
                | Query::Triggers(_)
                | Query::Ecosystem,
            )
            | ClientMsg::Request(
                Request::Submit(_)
                | Request::TestSubmit(_)
                | Request::Requeue { .. }
                | Request::Suspend { .. }
                | Request::Update { .. }
                | Request::UpdateNode { .. }
                | Request::UpdatePartition { .. }
                | Request::UpdatePartitionConfig { .. }
                | Request::Watch(_)
                | Request::Reattach(_)
                | Request::Relinquish { .. }
                | Request::OpenScope { .. }
                | Request::EndScope(_)
                | Request::ResumeScope(_)
                | Request::Reserve(_)
                | Request::Unreserve(_)
                | Request::Account { .. }
                | Request::Undo(_)
                | Request::Work { .. }
                | Request::Group(_)
                | Request::Service(..)
                | Request::Sweep { .. }
                | Request::Federation(_)
                | Request::Top(_)
                | Request::Reboot(..)
                | Request::SetCrontab(_)
                | Request::RemoveCrontab(_)
                | Request::SetTrigger(_)
                | Request::ClearTrigger(_),
            )
            | ClientMsg::Reconfigure
            | ClientMsg::Shutdown
            | ClientMsg::Enter { .. }
            | ClientMsg::ResetStats
            | ClientMsg::Token { .. }
            | ClientMsg::MintToken { .. }
            | ClientMsg::Group(_)
            | ClientMsg::DetailedSubmit { .. }
            | ClientMsg::Publish(..)
            | ClientMsg::Fetch(..)
            | ClientMsg::DetailedControl(_)
            | ClientMsg::SiteDirectory { .. } => false,
        }
}

fn reason_fits(version: u32, reason: Reason) -> bool {
    match reason {
        Reason::Licenses | Reason::Deadline => version >= 3,
        Reason::Limit(_)
        | Reason::AccountNotAllowed
        | Reason::QosNotAllowed
        | Reason::QosUsageThreshold
        | Reason::InvalidAccount
        | Reason::InvalidQos => version >= 2,
        Reason::None
        | Reason::Priority
        | Reason::Resources
        | Reason::Dependency
        | Reason::DependencyNeverSatisfied
        | Reason::BeginTime
        | Reason::JobHeldUser
        | Reason::JobHeldAdmin
        | Reason::PartitionDown
        | Reason::PartitionInactive
        | Reason::PartitionTimeLimit
        | Reason::PartitionNodeLimit
        | Reason::ReqNodeNotAvail
        | Reason::JobArrayTaskLimit
        | Reason::JobLaunchFailure
        | Reason::JobRequeuedHeld
        | Reason::NonZeroExitCode
        | Reason::RaisedSignal
        | Reason::TimeLimit
        | Reason::OutOfMemory
        | Reason::NodeDown
        | Reason::ClientGone
        | Reason::MaxMemPerLimit
        | Reason::InactiveLimit
        | Reason::ScopeStopped
        | Reason::ScopeEnded
        | Reason::Reservation
        | Reason::ReservationDeleted
        | Reason::NodesReserved => true,
    }
}

fn job_fits(version: u32, job: &Job) -> bool {
    spec_fits(version, &job.spec)
        && (version >= 5 || job.node_end != purr_core::job::NodeEnd::CleanupFailed)
        && reason_fits(version, job.reason)
        && (version >= 3 || job.hold != Some(Hold::SpecialExit))
        && (version >= 2
            || !job
                .ending
                .as_ref()
                .is_some_and(|e| e.cause == EndCause::UsageLimit))
}

fn error_fits(version: u32, error: &ApiError) -> bool {
    let last = match version {
        1 => ErrorCode::ReservationBusy,
        2 => ErrorCode::AccountingPolicy,
        3 => ErrorCode::InvalidDeadline,
        // Versions 4 and 5 (and any unexpected value below PROTOCOL) cap at Credits.
        _ => ErrorCode::Credits, // exhaustive-ok: primitive u32 protocol version match (guarded to < PROTOCOL)
    };
    // ErrorCode is an append-only enum of unit variants.
    (error.code as usize) <= last as usize
        && (version < 2 || error.limit.is_none_or(|r| reason_fits(version, r)))
}

fn representable(version: u32, msg: &ServerMsg) -> bool {
    let known =
        |state| version >= 4 || matches!(state, NodeAdmin::Up | NodeAdmin::Down | NodeAdmin::Drain);
    let known_disposition = |d| version >= 6 || d != purr_core::cluster::Disposition::Suspend;
    match msg {
        ServerMsg::Answer(Answer::Config(config)) => {
            let older = |hook: &purr_core::plugin::Hook| {
                !matches!(
                    hook,
                    purr_core::plugin::Hook::Filter | purr_core::plugin::Hook::Account
                )
            };
            config.nodes.iter().all(|n| known(n.initial))
                && known_disposition(config.params.preempt_mode)
                && config
                    .partitions
                    .iter()
                    .all(|p| known_disposition(p.preempt))
                && (version != 3
                    || config
                        .params
                        .plugins
                        .iter()
                        .chain(&config.params.node.plugins)
                        .all(|p| p.hooks.iter().all(older)))
        }
        ServerMsg::Answer(Answer::Cluster(view)) => {
            view.nodes
                .iter()
                .all(|n| known(n.config.initial) && known(n.status.admin))
                && view.partitions.iter().all(|p| known_disposition(p.preempt))
        }
        ServerMsg::Answer(Answer::Accounting(_)) => version >= 2,
        ServerMsg::Answer(Answer::Jobs(view) | Answer::History(view)) => {
            view.jobs.iter().all(|j| job_fits(version, j))
        }
        ServerMsg::Reply(Reply::Refused(e)) => error_fits(version, e),
        ServerMsg::Reply(Reply::Failed(errors)) => {
            errors.iter().all(|(_, e)| error_fits(version, e))
        }
        ServerMsg::Answer(Answer::Pong { .. } | Answer::Script(_))
        | ServerMsg::Reply(Reply::Submitted { .. } | Reply::Estimate { .. }) => true,
        _ => false,
    }
}

pub(crate) fn encode(version: u32, msg: &ServerMsg, dst: &mut Vec<u8>) -> bool {
    if version == PROTOCOL {
        return purr_net::encode_within(msg, dst, purr_net::MAX_FRAME);
    }
    if !supported(version) || !representable(version, msg) {
        let wrong = ServerMsg::WrongVersion {
            protocol: PROTOCOL,
            version: env!("CARGO_PKG_VERSION").into(),
        };
        return purr_net::encode_within(&wrong, dst, purr_net::MAX_FRAME);
    }
    purr_core::format::reply_as(version, || {
        purr_net::encode_within(msg, dst, purr_net::MAX_FRAME)
    })
}
