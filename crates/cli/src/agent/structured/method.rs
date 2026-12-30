//! Names come solely from the request discriminants. No arguments, secrets,
//! environment values or display text can enter the method field.
use purr_core::federation::Action;
use purr_core::msg::Request;
use purr_core::service::Command;
use purr_core::sweep::Operation;
use purr_core::view::Query;
use purr_core::work::Update;
use purr_net::{ClientMsg, ControlOperation};

pub(crate) fn method(msg: &ClientMsg) -> &'static str {
    match msg {
        ClientMsg::Submit { test, .. } | ClientMsg::DetailedSubmit { test, .. } => {
            if *test {
                "test_submit"
            } else {
                "submit"
            }
        }
        ClientMsg::Request(r) => request(r),
        ClientMsg::Query(q) => match q {
            Query::Jobs(_) => "jobs",
            Query::Queue(_) => "queue",
            Query::Cluster => "cluster",
            Query::Config => "config",
            Query::ExportConfig => "export_config",
            Query::Stats => "stats",
            Query::History(_) => "history",
            Query::Script(_) => "script",
            Query::Ping => "ping",
            Query::Explain(_) => "explain",
            Query::News(_) => "news",
            Query::Scopes(_) => "scopes",
            Query::Accounts => "accounts",
            Query::Priorities => "priorities",
            Query::Report(_) => "report",
            Query::Accounting => "accounting",
            Query::Bundle(_) => "bundle",
            Query::Crontab(_) => "crontab",
            Query::Triggers(_) => "triggers",
            Query::Ecosystem => "ecosystem",
        },
        ClientMsg::Reconfigure | ClientMsg::DetailedControl(ControlOperation::Reconfigure) => {
            "reconfigure"
        }
        ClientMsg::Shutdown | ClientMsg::DetailedControl(ControlOperation::Shutdown) => "shutdown",
        ClientMsg::ResetStats | ClientMsg::DetailedControl(ControlOperation::ResetStats) => {
            "reset_stats"
        }
        ClientMsg::Enter { .. } => "enter_scope",
        ClientMsg::Token { .. } => "authenticate",
        ClientMsg::MintToken { .. } => "mint_token",
        ClientMsg::Group(_) => "group",
        ClientMsg::Publish(..) => "publish",
        ClientMsg::Fetch(..) => "fetch",
        ClientMsg::SiteDirectory { .. } => "site_directory",
    }
}

fn request(request: &Request) -> &'static str {
    match request {
        Request::Submit(_) => "submit",
        Request::TestSubmit(_) => "test_submit",
        Request::Cancel { .. } => "cancel",
        Request::Hold { .. } => "hold",
        Request::Release(_) => "release",
        Request::Top(_) => "top",
        Request::Requeue { hold, .. } => {
            if *hold {
                "requeue_hold"
            } else {
                "requeue"
            }
        }
        Request::Suspend { on, .. } => {
            if *on {
                "suspend"
            } else {
                "resume"
            }
        }
        Request::Update { .. } => "update",
        Request::UpdateNode { .. } => "update_node",
        Request::Reboot(_, Some(_)) => "reboot",
        Request::Reboot(_, None) => "cancel_reboot",
        Request::UpdatePartition { .. } | Request::UpdatePartitionConfig { .. } => {
            "update_partition"
        }
        Request::Watch(_) => "watch",
        Request::Reattach(_) => "reattach",
        Request::Relinquish { .. } => "relinquish",
        Request::OpenScope { .. } => "open_scope",
        Request::EndScope(_) => "end_scope",
        Request::ResumeScope(_) => "resume_scope",
        Request::Reserve(_) => "reserve",
        Request::Unreserve(_) => "unreserve",
        Request::Account { commit, .. } => {
            if *commit {
                "account_commit"
            } else {
                "account_preview"
            }
        }
        Request::Undo(_) => "undo",
        Request::Work { update, .. } => match update {
            Update::Progress(_) => "progress",
            Update::Yield => "yield",
            Update::Checkpoint(_) => "checkpoint",
            Update::Interval(..) => "interval",
        },
        Request::Group(_) => "group",
        Request::Service(_, cmd) => match cmd {
            Command::Status => "service_status",
            Command::Ready(_) => "service_ready",
            Command::Join(..) => "service_join",
            Command::Check(..) => "service_check",
            Command::Save(..) => "service_save",
            Command::Scale(..) => "service_scale",
            Command::Stop => "service_stop",
            Command::Balance(..) => "service_balance",
        },
        Request::Sweep { op, .. } => match op {
            Operation::Open(_) => "sweep_open",
            Operation::Pull { .. } => "sweep_pull",
            Operation::Complete(..) => "sweep_complete",
            Operation::Status => "sweep_status",
        },
        Request::Federation(action) => match action.as_ref() {
            Action::Pin(_) => "federation_pin",
            Action::Show(_) => "federation_show",
            Action::Queue => "federation_queue",
            Action::Permit { .. } => "federation_permit",
            Action::Fence(_) => "federation_fence",
        },
        Request::SetCrontab(_) => "set_crontab",
        Request::RemoveCrontab(_) => "remove_crontab",
        Request::SetTrigger(_) => "set_trigger",
        Request::ClearTrigger(_) => "clear_trigger",
    }
}
