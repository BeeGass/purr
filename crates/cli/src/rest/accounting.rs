//! Read-only accounting records from a single controller snapshot. The controller
//! resolves the login and its rights, even when the web server is on another host.

mod limits;
mod shares;
pub(super) use shares::shares;
#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, BTreeSet};

use purr_core::acct::op::{Entity, Filter, ListOp, Op, Settings};
use purr_core::acct::{Admin, Assoc, Outcome, PreemptMode, Preempted, QosFlags, Shares};
use purr_core::msg::{ErrorCode, Reply, Request};
use purr_core::view::accounting::AccountsView;
use purr_core::view::{Answer, ClusterView, Query};
use purr_net::json::Value;

use super::reply::{Failure, during};
use super::route::Call;
use super::values::{self, Number};
use crate::ctl::CtlError;
use crate::json::Json;
use crate::{sacctmgr, text};

pub(super) const ACCOUNT: &[&str] = &[
    "name",
    "account",
    "description",
    "organization",
    "with_assocs",
    "with_coords",
    "WithAssociations",
    "WithCoordinators",
];
pub(super) const ASSOC: &[&str] = &[
    "account",
    "cluster",
    "user",
    "partition",
    "id",
    "qos",
    "default_qos",
    "parent_account",
];
pub(super) const QOS: &[&str] = &["name", "id", "description", "preempt_mode"];
pub(super) const CLUSTER: &[&str] = &["name", "cluster", "with_assocs", "WithAssociations"];
pub(super) const USER: &[&str] = &[
    "name",
    "user",
    "default_account",
    "admin_level",
    "with_assocs",
    "WithAssociations",
    "with_coords",
    "WithCoordinators",
];
pub(super) const TRES: &[&str] = &["name", "type", "id"];
pub(super) const SHARES: &[&str] = &["accounts", "users"];
pub(super) const WCKEY: &[&str] = &["name", "user", "cluster", "id"];

fn view(
    call: &mut Call,
    source: &'static str,
    keys: &[&str],
) -> Result<Box<AccountsView>, Failure> {
    let request = call.way.ctl().and_then(|ctl| ctl.ask(Query::Accounts));
    let Answer::Accounts(view) = request.map_err(during(source))? else {
        return Err(Failure::lost(&CtlError::Unexpected, source));
    };
    call.cluster.clone_from(&view.cluster);
    for (name, value) in &call.params {
        if !keys.contains(&name.as_str()) {
            return Err(Failure::bad(format!("unknown accounting filter {name}")));
        }
        if value
            .split(',')
            .any(|v| v.trim().is_empty() || name == "id" && v.trim().parse::<u32>().is_err())
        {
            return Err(Failure::bad(format!("invalid value for {name}")));
        }
    }
    Ok(view)
}

fn matches(call: &Call, key: &str, value: &str) -> bool {
    call.param(key).is_none_or(|list| {
        list.split(',')
            .any(|item| value.eq_ignore_ascii_case(item.trim()))
    })
}

fn named(call: &Call, name: &str) -> bool {
    call.args
        .first()
        .is_none_or(|arg| name.eq_ignore_ascii_case(arg))
}

fn flag(call: &Call, key: &str, alias: &str) -> Result<bool, Failure> {
    match call
        .param(key)
        .or_else(|| call.param(alias))
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        None | Some("false" | "0" | "no") => Ok(false),
        Some("true" | "1" | "yes") => Ok(true),
        _ => Err(Failure::bad(format!("{key} must be a boolean"))),
    }
}

/// The same response for a hidden record and one that does not exist.
fn missing(source: &str) -> Failure {
    Failure::new(404, "Not Found", "No matching accounting record", source)
}

struct Access<'a> {
    view: &'a AccountsView,
    member: BTreeSet<&'a str>,
    coordinator: BTreeSet<&'a str>,
    managed_users: BTreeSet<&'a str>,
    qos: BTreeSet<&'a str>,
}

impl<'a> Access<'a> {
    fn new(view: &'a AccountsView) -> Self {
        let db = &view.accounts;
        let mut member = BTreeSet::new();
        let mut coordinator = BTreeSet::new();
        let mut managed_users = BTreeSet::new();
        let mut qos = BTreeSet::new();
        if let Some(user) = view.reader.as_deref().filter(|_| !view.operator) {
            if view.may_coordinate {
                coordinator.extend(db.coordinated(user));
            }
            for (id, assoc) in db.assocs() {
                if assoc.user.as_deref() == Some(user) {
                    member.insert(assoc.account.as_str());
                } else if coordinator.contains(assoc.account.as_str()) {
                    if let Some(member_user) = assoc.user.as_deref() {
                        managed_users.insert(member_user);
                    }
                } else {
                    continue;
                }
                qos.extend(db.allowed_qos(id));
                qos.extend(db.default_qos(id));
            }
        }
        Self {
            view,
            member,
            coordinator,
            managed_users,
            qos,
        }
    }

    fn manages(&self, name: &str) -> bool {
        self.view.operator || self.coordinator.contains(name)
    }

    fn account(&self, name: &str) -> bool {
        self.manages(name) || self.member.contains(name)
    }

    fn user(&self, name: &str) -> bool {
        self.view.operator
            || self.view.reader.as_deref() == Some(name)
            || self.managed_users.contains(name)
    }

    fn default_account<'b>(&self, name: &str, default: Option<&'b str>) -> &'b str {
        let allowed = self.view.operator
            || self.view.reader.as_deref() == Some(name)
            || default.is_some_and(|account| self.manages(account));
        if allowed {
            default.unwrap_or_default()
        } else {
            ""
        }
    }

    fn assoc(&self, assoc: &Assoc) -> bool {
        self.manages(&assoc.account)
            || match assoc.user.as_deref() {
                Some(user) => self.view.reader.as_deref() == Some(user),
                None => self.member.contains(assoc.account.as_str()),
            }
    }

    fn qos(&self, name: &str) -> bool {
        self.view.operator || self.qos.contains(name)
    }
}

#[must_use]
const fn admin_level(admin: Admin) -> &'static str {
    match admin {
        Admin::None => "None",
        Admin::Operator => "Operator",
        Admin::Administrator => "Administrator",
    }
}

fn identity(j: &mut Json, view: &AccountsView, id: u32, assoc: &Assoc) {
    j.raw("id", id);
    j.str("cluster", &view.cluster);
    j.str("account", &assoc.account);
    j.str("user", assoc.user.as_deref().unwrap_or_default());
    j.str("partition", assoc.partition.as_deref().unwrap_or_default());
}

fn write_accounts(
    j: &mut Json,
    view: &AccountsView,
    access: &Access<'_>,
    call: &Call,
    assocs: bool,
    coords: bool,
) -> bool {
    let mut by_name: BTreeMap<&str, Vec<(u32, &Assoc)>> = BTreeMap::new();
    if assocs {
        for (id, a) in view.accounts.assocs().filter(|(_, a)| access.assoc(a)) {
            by_name.entry(&a.account).or_default().push((id, a));
        }
    }
    let mut found = false;
    j.arr("accounts", |j| {
        for (name, account) in view.accounts.accounts() {
            if !access.account(name)
                || !named(call, name)
                || !matches(call, "name", name)
                || !matches(call, "account", name)
                || !matches(call, "description", &account.description)
                || !matches(call, "organization", &account.organization)
            {
                continue;
            }
            found = true;
            j.obj("", |j| {
                j.str("name", name);
                j.str("description", &account.description);
                j.str("organization", &account.organization);
                j.strs(
                    "flags",
                    account.users_are_coords.then_some("UsersAreCoords"),
                );
                if coords && access.manages(name) {
                    j.arr("coordinators", |j| {
                        for user in &account.coordinators {
                            j.obj("", |j| {
                                j.str("name", user);
                                j.raw("direct", true);
                            });
                        }
                    });
                }
                if assocs {
                    j.arr("associations", |j| {
                        for &(id, a) in by_name.get(name).into_iter().flatten() {
                            j.obj("", |j| identity(j, view, id, a));
                        }
                    });
                }
            });
        }
    });
    found
}

pub(super) fn accounts(call: &mut Call, j: &mut Json) -> Result<(), Failure> {
    const SOURCE: &str = "slurmdb_accounts_get";
    let view = view(call, SOURCE, ACCOUNT)?;
    let access = Access::new(&view);
    let assocs = flag(call, "with_assocs", "WithAssociations")?;
    let coords = flag(call, "with_coords", "WithCoordinators")?;
    let found = write_accounts(j, &view, &access, call, assocs, coords);
    if !call.args.is_empty() && !found {
        return Err(missing(SOURCE));
    }
    Ok(())
}

pub(super) fn association(call: &mut Call, j: &mut Json) -> Result<(), Failure> {
    selected(call, j, true)
}

pub(super) fn associations(call: &mut Call, j: &mut Json) -> Result<(), Failure> {
    selected(call, j, false)
}

fn write_associations(
    j: &mut Json,
    view: &AccountsView,
    access: &Access<'_>,
    call: &Call,
    one: bool,
) -> usize {
    let db = &view.accounts;
    let mut found = 0;
    j.arr("associations", |j| {
        for (id, assoc) in db.assocs().filter(|(_, a)| access.assoc(a)) {
            let parent = db.assoc(assoc.parent).filter(|a| access.assoc(a));
            let parent = parent.map_or("", |p| p.account.as_str());
            let user = assoc.user.as_deref().unwrap_or_default();
            let default = db
                .default_qos(id)
                .filter(|q| access.qos(q))
                .unwrap_or_default();
            if !matches(call, "id", &id.to_string())
                || !matches(call, "cluster", &view.cluster)
                || !matches(call, "account", &assoc.account)
                || !matches(call, "user", user)
                || !matches(
                    call,
                    "partition",
                    assoc.partition.as_deref().unwrap_or_default(),
                )
                || !matches(call, "parent_account", parent)
                || !matches(call, "default_qos", default)
            {
                continue;
            }
            let allowed = db.allowed_qos(id);
            let visible = || allowed.iter().copied().filter(|q| access.qos(q));
            if call.param("qos").is_some() && !visible().any(|name| matches(call, "qos", name)) {
                continue;
            }
            found += 1;
            if one && found > 1 {
                break;
            }
            j.obj("", |j| {
                identity(j, view, id, assoc);
                j.str("parent_account", parent);
                j.strs("qos", visible());
                j.obj("default", |j| j.str("qos", default));
                let account = db.user(user).and_then(|u| u.default_account.as_deref());
                j.raw("is_default", account == Some(&assoc.account));
                j.num("priority", db.priority(id));
                j.obj("shares_raw", |j| {
                    let parent = assoc.shares == Shares::Parent;
                    let count = match assoc.shares {
                        Shares::Count(n) => n,
                        Shares::Parent => 0,
                    };
                    j.raw("parent", parent);
                    j.raw("set", true);
                    j.raw("infinite", false);
                    j.raw("number", count);
                });
                limits::association(j, view, &db.inherited(id));
            });
        }
    });
    found
}

fn selected(call: &mut Call, j: &mut Json, one: bool) -> Result<(), Failure> {
    const SOURCE: &str = "slurmdb_associations_get";
    let view = view(call, SOURCE, ASSOC)?;
    let access = Access::new(&view);
    let found = write_associations(j, &view, &access, call, one);
    match (one, found) {
        (true, 0) => Err(missing(SOURCE)),
        (true, 2..) => Err(Failure::bad("more than one association matches")),
        _ => Ok(()),
    }
}

fn write_qos(j: &mut Json, view: &AccountsView, access: &Access<'_>, call: &Call) -> bool {
    let mut found = false;
    j.arr("qos", |j| {
        for (id, q) in view.accounts.all_qos() {
            if !access.qos(&q.name)
                || !named(call, &q.name)
                || !matches(call, "name", &q.name)
                || !matches(call, "id", &id.to_string())
                || !matches(call, "description", &q.description)
            {
                continue;
            }
            let mode = sacctmgr::preempt_mode(q.preempt_mode);
            if !mode.split(',').any(|v| matches(call, "preempt_mode", v)) {
                continue;
            }
            found = true;
            j.obj("", |j| {
                j.str("name", &q.name);
                j.raw("id", id);
                j.str("description", &q.description);
                j.num("priority", Some(q.priority));
                let flags = QosFlags::NAMED
                    .iter()
                    .filter_map(|(flag, name)| q.flags.has(*flag).then_some(*name));
                j.strs("flags", flags);
                limits::qos(j, view, q);
                j.obj("preempt", |j| {
                    j.strs("mode", mode.split(',').map(str::to_ascii_uppercase));
                    j.strs("list", q.preempt.iter().filter(|name| access.qos(name)));
                    j.num("exempt_time", q.preempt_exempt_secs);
                });
            });
        }
    });
    found
}

pub(super) fn qos(call: &mut Call, j: &mut Json) -> Result<(), Failure> {
    const SOURCE: &str = "slurmdb_qos_get";
    let view = view(call, SOURCE, QOS)?;
    let access = Access::new(&view);
    let found = write_qos(j, &view, &access, call);
    if !call.args.is_empty() && !found {
        return Err(missing(SOURCE));
    }
    Ok(())
}

fn write_tres(j: &mut Json, view: &AccountsView, call: &Call) {
    j.arr("tres", |j| {
        for (i, resource) in view.tres.iter().enumerate() {
            let (kind, name) = resource.split_once('/').unwrap_or((resource, ""));
            let id = sacctmgr::tres_id(resource, i);
            if matches(call, "id", &id.to_string())
                && matches(call, "type", kind)
                && matches(call, "name", name)
            {
                j.obj("", |j| {
                    j.raw("id", id);
                    j.str("type", kind);
                    j.str("name", name);
                });
            }
        }
    });
}

pub(super) fn resources(call: &mut Call, j: &mut Json) -> Result<(), Failure> {
    let view = view(call, "slurmdb_tres_get", TRES)?;
    write_tres(j, &view, call);
    Ok(())
}

fn write_clusters(
    j: &mut Json,
    view: &AccountsView,
    access: &Access<'_>,
    cluster: &ClusterView,
    assocs: bool,
) {
    let node_names: Vec<String> = cluster
        .nodes
        .iter()
        .map(|n| n.config.name.clone())
        .collect();
    let cpus: u64 = cluster
        .nodes
        .iter()
        .map(|n| u64::from(n.config.cpus()))
        .sum();
    let mem: u64 = cluster.nodes.iter().map(|n| n.config.mem_mb).sum();
    let nodes = u64::try_from(cluster.nodes.len()).unwrap_or(u64::MAX);
    j.arr("clusters", |j| {
        j.obj("", |j| {
            j.str("name", &view.cluster);
            j.str("nodes", &text::node_list(&node_names));
            j.raw("node_count", nodes);
            j.obj("controller", |j| {
                j.str("host", "");
                j.raw("port", 0);
            });
            j.raw("rpc_version", 0);
            j.obj("tres", |j| {
                j.arr("list", |j| {
                    for (kind, count) in [
                        ("cpu", cpus),
                        ("mem", mem),
                        ("node", nodes),
                        ("billing", cpus),
                    ] {
                        j.obj("", |j| {
                            if let Some(i) = view.tres.iter().position(|t| t == kind) {
                                j.raw("id", sacctmgr::tres_id(kind, i));
                            }
                            j.str("type", kind);
                            j.str("name", "");
                            j.raw("count", count);
                        });
                    }
                });
            });
            if assocs {
                j.arr("associations", |j| {
                    for (id, a) in view.accounts.assocs().filter(|(_, a)| access.assoc(a)) {
                        j.obj("", |j| identity(j, view, id, a));
                    }
                });
            }
        });
    });
}

pub(super) fn clusters(call: &mut Call, j: &mut Json) -> Result<(), Failure> {
    const SOURCE: &str = "slurmdb_clusters_get";
    let view = view(call, SOURCE, CLUSTER)?;
    let access = Access::new(&view);
    let assocs = flag(call, "with_assocs", "WithAssociations")?;
    let matched = named(call, &view.cluster)
        && matches(call, "name", &view.cluster)
        && matches(call, "cluster", &view.cluster);
    if !matched {
        j.arr("clusters", |_| {});
        if !call.args.is_empty() {
            return Err(missing(SOURCE));
        }
        return Ok(());
    }
    let cluster = call
        .way
        .ctl()
        .and_then(crate::ctl::Controller::cluster)
        .map_err(during(SOURCE))?;
    write_clusters(j, &view, &access, &cluster, assocs);
    Ok(())
}

fn write_users(
    j: &mut Json,
    view: &AccountsView,
    access: &Access<'_>,
    call: &Call,
    assocs: bool,
    coords: bool,
) -> bool {
    let mut by_user: BTreeMap<&str, Vec<(u32, &Assoc)>> = BTreeMap::new();
    if assocs {
        for (id, a) in view.accounts.assocs().filter(|(_, a)| access.assoc(a)) {
            if let Some(user) = a.user.as_deref() {
                by_user.entry(user).or_default().push((id, a));
            }
        }
    }
    let mut found = false;
    j.arr("users", |j| {
        for (name, user) in view.accounts.users() {
            let default = access.default_account(name, user.default_account.as_deref());
            let level = admin_level(user.admin);
            if !access.user(name)
                || !named(call, name)
                || !matches(call, "name", name)
                || !matches(call, "user", name)
                || !matches(call, "default_account", default)
                || !matches(call, "admin_level", level)
            {
                continue;
            }
            found = true;
            j.obj("", |j| {
                j.str("name", name);
                j.strs("administrator_level", [level]);
                j.obj("default", |j| j.str("account", default));
                if coords {
                    let managed = view.accounts.coordinated(name).into_iter().filter(|acct| {
                        access.manages(acct) || view.reader.as_deref() == Some(name)
                    });
                    j.arr("coordinators", |j| {
                        for acct in managed {
                            j.obj("", |j| {
                                j.str("name", acct);
                                j.raw("direct", true);
                            });
                        }
                    });
                }
                if assocs {
                    j.arr("associations", |j| {
                        for &(id, a) in by_user.get(name).into_iter().flatten() {
                            j.obj("", |j| identity(j, view, id, a));
                        }
                    });
                }
            });
        }
    });
    found
}

pub(super) fn users(call: &mut Call, j: &mut Json) -> Result<(), Failure> {
    const SOURCE: &str = "slurmdb_users_get";
    let view = view(call, SOURCE, USER)?;
    let access = Access::new(&view);
    let assocs = flag(call, "with_assocs", "WithAssociations")?;
    let coords = flag(call, "with_coords", "WithCoordinators")?;
    let found = write_users(j, &view, &access, call, assocs, coords);
    if !call.args.is_empty() && !found {
        return Err(missing(SOURCE));
    }
    Ok(())
}

pub(super) fn config(call: &mut Call, j: &mut Json) -> Result<(), Failure> {
    const SOURCE: &str = "slurmdb_config_get";
    let view = view(call, SOURCE, &[])?;
    let access = Access::new(&view);
    let cluster = call
        .way
        .ctl()
        .and_then(crate::ctl::Controller::cluster)
        .map_err(during(SOURCE))?;
    write_clusters(j, &view, &access, &cluster, false);
    write_tres(j, &view, call);
    write_accounts(j, &view, &access, call, false, false);
    write_users(j, &view, &access, call, false, false);
    write_qos(j, &view, &access, call);
    write_associations(j, &view, &access, call, false);
    Ok(())
}

/// Verify the caller has cluster operator/administrator rights before mutating accounting state.
fn require_operator(call: &mut Call, source: &'static str) -> Result<Box<AccountsView>, Failure> {
    let request = call.way.ctl().and_then(|ctl| ctl.ask(Query::Accounts));
    let Answer::Accounts(view) = request.map_err(during(source))? else {
        return Err(Failure::lost(&CtlError::Unexpected, source));
    };
    call.cluster.clone_from(&view.cluster);
    if !view.operator {
        return Err(Failure::new(
            403,
            ErrorCode::AccessDenied.text(),
            "Your user doesn't have privilege to perform this action",
            source,
        ));
    }
    Ok(view)
}

fn commit_account_op(call: &mut Call, op: Op, source: &'static str) -> Result<Outcome, Failure> {
    let req = Request::Account {
        op: Box::new(op),
        commit: true,
    };
    match call
        .way
        .ctl()
        .and_then(|ctl| ctl.request(req))
        .map_err(during(source))?
    {
        Reply::Accounted(Ok(outcome)) => Ok(outcome),
        Reply::Accounted(Err(why)) => Err(Failure::new(
            400,
            ErrorCode::AccountingPolicy.text(),
            why,
            source,
        )),
        Reply::Refused(why) => Err(Failure::refused(&why, source)),
        Reply::Submitted { .. }
        | Reply::Estimate { .. }
        | Reply::Reserved(_)
        | Reply::Failed(_)
        | Reply::Event(_)
        | Reply::Undone { .. }
        | Reply::Service(_)
        | Reply::Sweep(_)
        | Reply::Dispatch(_)
        | Reply::Federation(_)
        | Reply::Artifact(_, _)
        | Reply::TriggerSet(_) => Err(Failure::lost(&CtlError::Unexpected, source)),
    }
}

fn reject_wildcards(name: &str, field: &str) -> Result<(), Failure> {
    if name.contains(['*', '?', '[', ']']) {
        return Err(Failure::bad(format!(
            "{field} must be literal without wildcards"
        )));
    }
    Ok(())
}

fn normalized_name(raw: &str, field: &str) -> Result<String, Failure> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(Failure::bad(format!("{field} must not be empty")));
    }
    reject_wildcards(trimmed, field)?;
    Ok(trimmed.to_ascii_lowercase())
}

fn body_items(
    members: &[(String, Value)],
    array_key: &str,
    required_single_key: &str,
) -> Result<Vec<Vec<(String, Value)>>, Failure> {
    if let Some((_, val)) = members.iter().find(|(k, _)| k == array_key) {
        let Some(items) = val.as_array() else {
            return Err(Failure::bad(format!("{array_key} must be an array")));
        };
        if items.is_empty() {
            return Err(Failure::bad(format!("{array_key} must not be empty")));
        }
        let mut out = Vec::with_capacity(items.len());
        for item in items {
            let Some(obj) = item.as_object() else {
                return Err(Failure::bad(format!(
                    "each entry in {array_key} must be an object"
                )));
            };
            out.push(values::once(obj.to_vec()));
        }
        return Ok(out);
    }
    if members.iter().any(|(k, _)| k == required_single_key) {
        return Ok(vec![members.to_vec()]);
    }
    Err(Failure::bad(format!(
        "request body must contain '{array_key}' array or '{required_single_key}'"
    )))
}

fn member_str<'a>(members: &'a [(String, Value)], key: &str) -> Result<Option<&'a str>, Failure> {
    match members.iter().find(|(k, _)| k == key) {
        Some((_, val)) => values::text(val, key),
        None => Ok(None),
    }
}

fn parse_admin_level(value: &Value) -> Result<Option<Admin>, Failure> {
    let list = values::list(value, "administrator_level")?;
    let Some(first) = list.first() else {
        return Ok(None);
    };
    match first.trim().to_ascii_lowercase().as_str() {
        "none" => Ok(Some(Admin::None)),
        "operator" => Ok(Some(Admin::Operator)),
        "administrator" | "admin" => Ok(Some(Admin::Administrator)),
        other => Err(Failure::bad(format!(
            "unknown administrator_level '{other}'"
        ))),
    }
}

fn parse_qos_flag_bits(value: &Value) -> Result<u32, Failure> {
    let mut mask = 0_u32;
    for raw in values::list(value, "flags")? {
        let canon = raw.replace('_', "");
        let found = QosFlags::NAMED
            .iter()
            .find(|(_, label)| label.eq_ignore_ascii_case(&canon));
        let Some((flag, _)) = found else {
            return Err(Failure::bad(format!("unknown QOS flag '{raw}'")));
        };
        mask |= flag.0;
    }
    Ok(mask)
}

fn parse_preempt_mode(value: &Value) -> Result<PreemptMode, Failure> {
    let mut mode = PreemptMode::default();
    for raw in values::list(value, "preempt.mode")? {
        for token in raw.split(',') {
            match token.trim().to_ascii_lowercase().as_str() {
                "" | "cluster" | "off" => mode.action = Preempted::Cluster,
                "cancel" => mode.action = Preempted::Cancel,
                "requeue" => mode.action = Preempted::Requeue,
                "suspend" => mode.action = Preempted::Suspend,
                "gang" => mode.gang = true,
                "within" => mode.within = true,
                other => return Err(Failure::bad(format!("unknown preempt mode '{other}'"))),
            }
        }
    }
    Ok(mode)
}

fn parse_assoc_settings(
    members: &[(String, Value)],
    settings: &mut Settings,
) -> Result<(), Failure> {
    for (key, value) in members {
        match key.as_str() {
            "parent_account" | "parent" => {
                if let Some(parent) = values::text(value, key)? {
                    settings.parent = Some(normalized_name(parent, key)?);
                }
            }
            "shares_raw" | "shares" | "fairshare" => match values::number(value, key)? {
                Number::Unset => {}
                Number::Infinite => {
                    return Err(Failure::bad(format!("{key} must be finite")));
                }
                Number::Is(n) if n >= 0 => {
                    let count =
                        u32::try_from(n).map_err(|_| Failure::bad(format!("{key} exceeds u32")))?;
                    settings.shares = Some(Some(Shares::Count(count)));
                }
                Number::Is(_) => {
                    return Err(Failure::bad(format!("{key} must be non-negative")));
                }
            },
            "priority" => match values::number(value, key)? {
                Number::Unset => {}
                Number::Infinite => return Err(Failure::bad("priority must be finite")),
                Number::Is(n) if n >= 0 => {
                    let prio =
                        u32::try_from(n).map_err(|_| Failure::bad("priority exceeds u32"))?;
                    settings.priority = Some(Some(prio));
                }
                Number::Is(_) => return Err(Failure::bad("priority must be non-negative")),
            },
            "qos" => {
                let mut names = Vec::new();
                for q in values::list(value, key)? {
                    names.push(normalized_name(q, "qos")?);
                }
                if !names.is_empty() {
                    settings.qos.push((ListOp::Set, names));
                }
            }
            "default_qos" => {
                if let Some(q) = values::text(value, key)? {
                    settings.default_qos = Some(Some(normalized_name(q, key)?));
                }
            }
            "default" => {
                if let Some(obj) = value.as_object()
                    && let Some(q) = member_str(obj, "qos")?
                {
                    settings.default_qos = Some(Some(normalized_name(q, "default.qos")?));
                }
            }
            _ => {}
        }
    }
    Ok(())
}

/// `POST /slurmdb/v0.0.{40..46}/accounts`
pub(super) fn add_accounts(call: &mut Call, _j: &mut Json) -> Result<(), Failure> {
    const SOURCE: &str = "slurmdb_accounts_add";
    let view = require_operator(call, SOURCE)?;
    let root = call.object()?;
    let items = body_items(&root, "accounts", "name")?;

    for item in items {
        let raw_name = member_str(&item, "name")?
            .ok_or_else(|| Failure::bad("account entry missing 'name'"))?;
        let name = normalized_name(raw_name, "name")?;
        let mut settings = Settings::default();
        if let Some(desc) = member_str(&item, "description")? {
            settings.description = Some(desc.to_owned());
        }
        if let Some(org) = member_str(&item, "organization")? {
            settings.organization = Some(org.to_owned());
        }
        if let Some((_, flags_val)) = item.iter().find(|(k, _)| k == "flags") {
            let mut users_are_coords = false;
            for raw in values::list(flags_val, "flags")? {
                if raw.replace('_', "").eq_ignore_ascii_case("UsersAreCoords") {
                    users_are_coords = true;
                } else {
                    return Err(Failure::bad(format!("unknown account flag '{raw}'")));
                }
            }
            settings.users_are_coords = Some(users_are_coords);
        }
        parse_assoc_settings(&item, &mut settings)?;

        let exists = view.accounts.account_assoc(&name).is_some();
        let op = if exists {
            Op::Modify {
                entity: Entity::Account,
                filter: Filter {
                    names: vec![name],
                    ..Filter::default()
                },
                settings: Box::new(settings),
            }
        } else {
            Op::AddAccounts {
                names: vec![name],
                settings,
            }
        };
        let outcome = commit_account_op(call, op, SOURCE)?;
        for note in outcome.notes {
            call.warn(note, SOURCE);
        }
    }
    Ok(())
}

/// `DELETE /slurmdb/v0.0.{40..46}/account/{account_name}`
pub(super) fn delete_account(call: &mut Call, _j: &mut Json) -> Result<(), Failure> {
    const SOURCE: &str = "slurmdb_accounts_remove";
    let _view = require_operator(call, SOURCE)?;
    let raw = call.args.first().map_or("", String::as_str);
    let name = normalized_name(raw, "account_name")?;
    let outcome = commit_account_op(
        call,
        Op::Remove {
            entity: Entity::Account,
            filter: Filter {
                names: vec![name],
                ..Filter::default()
            },
        },
        SOURCE,
    )?;
    if outcome.is_empty() {
        return Err(missing(SOURCE));
    }
    Ok(())
}

/// `POST /slurmdb/v0.0.{40..46}/users`
pub(super) fn add_users(call: &mut Call, _j: &mut Json) -> Result<(), Failure> {
    const SOURCE: &str = "slurmdb_users_add";
    let _view = require_operator(call, SOURCE)?;
    let root = call.object()?;
    let items = body_items(&root, "users", "name")?;

    for item in items {
        let raw_name =
            member_str(&item, "name")?.ok_or_else(|| Failure::bad("user entry missing 'name'"))?;
        let name = normalized_name(raw_name, "name")?;
        let mut settings = Settings::default();
        let mut accounts = Vec::new();
        let mut partitions = Vec::new();

        for (key, value) in &item {
            match key.as_str() {
                "default_account" => {
                    if let Some(acct) = values::text(value, key)? {
                        settings.default_account = Some(normalized_name(acct, key)?);
                    }
                }
                "default" => {
                    if let Some(obj) = value.as_object()
                        && let Some(acct) = member_str(obj, "account")?
                    {
                        settings.default_account = Some(normalized_name(acct, "default.account")?);
                    }
                }
                "account" | "accounts" => {
                    for acct in values::list(value, key)? {
                        accounts.push(normalized_name(acct, key)?);
                    }
                }
                "partition" | "partitions" => {
                    for part in values::list(value, key)? {
                        partitions.push(normalized_name(part, key)?);
                    }
                }
                "administrator_level" | "admin_level" => {
                    settings.admin = parse_admin_level(value)?;
                }
                "associations" => {
                    let Some(arr) = value.as_array() else {
                        return Err(Failure::bad("associations must be an array"));
                    };
                    for entry in arr {
                        let Some(obj) = entry.as_object() else {
                            return Err(Failure::bad("each association must be an object"));
                        };
                        if let Some(acct) = member_str(obj, "account")? {
                            accounts.push(normalized_name(acct, "associations.account")?);
                        }
                        if let Some(part) = member_str(obj, "partition")? {
                            partitions.push(normalized_name(part, "associations.partition")?);
                        }
                        parse_assoc_settings(obj, &mut settings)?;
                    }
                }
                _ => {}
            }
        }
        parse_assoc_settings(&item, &mut settings)?;
        if accounts.is_empty()
            && let Some(default_acct) = &settings.default_account
        {
            accounts.push(default_acct.clone());
        }

        let outcome = commit_account_op(
            call,
            Op::AddUsers {
                names: vec![name],
                accounts,
                partitions,
                settings,
            },
            SOURCE,
        )?;
        if outcome.is_empty() && outcome.notes.iter().any(|n| n.starts_with("No account")) {
            return Err(Failure::new(
                400,
                ErrorCode::InvalidAccount.text(),
                outcome.notes.join("; "),
                SOURCE,
            ));
        }
        for note in outcome.notes {
            call.warn(note, SOURCE);
        }
    }
    Ok(())
}

/// `DELETE /slurmdb/v0.0.{40..46}/user/{user_name}`
pub(super) fn delete_user(call: &mut Call, _j: &mut Json) -> Result<(), Failure> {
    const SOURCE: &str = "slurmdb_users_remove";
    let _view = require_operator(call, SOURCE)?;
    let raw = call.args.first().map_or("", String::as_str);
    let name = normalized_name(raw, "user_name")?;
    let outcome = commit_account_op(
        call,
        Op::Remove {
            entity: Entity::User,
            filter: Filter {
                names: vec![name],
                ..Filter::default()
            },
        },
        SOURCE,
    )?;
    if outcome.is_empty() {
        return Err(missing(SOURCE));
    }
    Ok(())
}

/// `POST /slurmdb/v0.0.{40..46}/associations`
pub(super) fn add_associations(call: &mut Call, _j: &mut Json) -> Result<(), Failure> {
    const SOURCE: &str = "slurmdb_associations_set";
    let view = require_operator(call, SOURCE)?;
    let root = call.object()?;
    let items = body_items(&root, "associations", "account")?;

    for item in items {
        let raw_account = member_str(&item, "account")?
            .ok_or_else(|| Failure::bad("association entry missing 'account'"))?;
        let account = normalized_name(raw_account, "account")?;
        let user = member_str(&item, "user")?
            .map(|u| normalized_name(u, "user"))
            .transpose()?;
        let partition = member_str(&item, "partition")?
            .map(|p| normalized_name(p, "partition"))
            .transpose()?;
        let mut settings = Settings::default();
        parse_assoc_settings(&item, &mut settings)?;

        let op = if let Some(user_name) = user {
            let exists = view
                .accounts
                .find(&account, &user_name, partition.as_deref().unwrap_or(""))
                .is_some();
            let partitions = partition.into_iter().collect::<Vec<_>>();
            if exists {
                Op::Modify {
                    entity: Entity::User,
                    filter: Filter {
                        names: vec![user_name],
                        accounts: vec![account],
                        partitions,
                        ..Filter::default()
                    },
                    settings: Box::new(settings),
                }
            } else {
                Op::AddUsers {
                    names: vec![user_name],
                    accounts: vec![account],
                    partitions,
                    settings,
                }
            }
        } else if view.accounts.account_assoc(&account).is_some() {
            Op::Modify {
                entity: Entity::Account,
                filter: Filter {
                    names: vec![account],
                    ..Filter::default()
                },
                settings: Box::new(settings),
            }
        } else {
            Op::AddAccounts {
                names: vec![account],
                settings,
            }
        };
        let outcome = commit_account_op(call, op, SOURCE)?;
        for note in outcome.notes {
            call.warn(note, SOURCE);
        }
    }
    Ok(())
}

/// `DELETE /slurmdb/v0.0.{40..46}/associations` and `/association`
pub(super) fn delete_associations(call: &mut Call, _j: &mut Json) -> Result<(), Failure> {
    const SOURCE: &str = "slurmdb_associations_remove";
    let view = require_operator(call, SOURCE)?;

    let (account, user, partition, cluster) = if !call.params.is_empty() {
        for (k, _) in &call.params {
            if !ASSOC.contains(&k.as_str()) {
                return Err(Failure::bad(format!("unknown accounting filter {k}")));
            }
        }
        (
            call.param("account")
                .map(|v| normalized_name(v, "account"))
                .transpose()?,
            call.param("user")
                .map(|v| normalized_name(v, "user"))
                .transpose()?,
            call.param("partition")
                .map(|v| normalized_name(v, "partition"))
                .transpose()?,
            call.param("cluster").map(str::to_owned),
        )
    } else if !call.body.is_empty() {
        let root = call.object()?;
        let items = body_items(&root, "associations", "account")?;
        if items.len() != 1 {
            return Err(Failure::bad(
                "DELETE association expects a single association target",
            ));
        }
        let item = &items[0];
        (
            member_str(item, "account")?
                .map(|v| normalized_name(v, "account"))
                .transpose()?,
            member_str(item, "user")?
                .map(|v| normalized_name(v, "user"))
                .transpose()?,
            member_str(item, "partition")?
                .map(|v| normalized_name(v, "partition"))
                .transpose()?,
            member_str(item, "cluster")?.map(str::to_owned),
        )
    } else {
        return Err(Failure::bad("association delete requires account or user"));
    };

    if let Some(target_cluster) = cluster
        && !target_cluster.eq_ignore_ascii_case(&view.cluster)
    {
        return Err(Failure::bad(format!(
            "unknown cluster '{target_cluster}' (this cluster is '{}')",
            view.cluster
        )));
    }

    let op = if let Some(user_name) = user {
        Op::Remove {
            entity: Entity::User,
            filter: Filter {
                names: vec![user_name],
                accounts: account.into_iter().collect(),
                partitions: partition.into_iter().collect(),
                ..Filter::default()
            },
        }
    } else if let Some(account_name) = account {
        Op::Remove {
            entity: Entity::Account,
            filter: Filter {
                names: vec![account_name],
                ..Filter::default()
            },
        }
    } else {
        return Err(Failure::bad("association delete requires account or user"));
    };

    let outcome = commit_account_op(call, op, SOURCE)?;
    if outcome.is_empty() {
        return Err(missing(SOURCE));
    }
    Ok(())
}

/// `POST /slurmdb/v0.0.{40..46}/qos`
pub(super) fn add_qos(call: &mut Call, _j: &mut Json) -> Result<(), Failure> {
    const SOURCE: &str = "slurmdb_qos_add";
    let view = require_operator(call, SOURCE)?;
    let root = call.object()?;
    let items = body_items(&root, "qos", "name")?;

    for item in items {
        let raw_name =
            member_str(&item, "name")?.ok_or_else(|| Failure::bad("qos entry missing 'name'"))?;
        let name = normalized_name(raw_name, "name")?;
        let mut settings = Settings::default();
        for (key, value) in &item {
            match key.as_str() {
                "description" => {
                    if let Some(desc) = values::text(value, key)? {
                        settings.description = Some(desc.to_owned());
                    }
                }
                "priority" => match values::number(value, key)? {
                    Number::Unset => {}
                    Number::Infinite => return Err(Failure::bad("priority must be finite")),
                    Number::Is(n) if n >= 0 => {
                        let prio =
                            u32::try_from(n).map_err(|_| Failure::bad("priority exceeds u32"))?;
                        settings.priority = Some(Some(prio));
                    }
                    Number::Is(_) => return Err(Failure::bad("priority must be non-negative")),
                },
                "flags" => {
                    let bits = parse_qos_flag_bits(value)?;
                    settings.flags.push((ListOp::Set, bits));
                }
                "preempt_mode" => {
                    settings.preempt_mode = Some(Some(parse_preempt_mode(value)?));
                }
                "preempt" => {
                    if let Some(obj) = value.as_object() {
                        if let Some((_, mode_val)) = obj.iter().find(|(k, _)| k == "mode") {
                            settings.preempt_mode = Some(Some(parse_preempt_mode(mode_val)?));
                        }
                        if let Some((_, list_val)) = obj.iter().find(|(k, _)| k == "list") {
                            let mut names = Vec::new();
                            for q in values::list(list_val, "preempt.list")? {
                                names.push(normalized_name(q, "preempt.list")?);
                            }
                            if !names.is_empty() {
                                settings.preempt.push((ListOp::Set, names));
                            }
                        }
                        if let Some((_, exempt_val)) = obj.iter().find(|(k, _)| k == "exempt_time")
                        {
                            match values::number(exempt_val, "preempt.exempt_time")? {
                                Number::Unset => {}
                                Number::Infinite => {
                                    return Err(Failure::bad("preempt.exempt_time must be finite"));
                                }
                                Number::Is(n) if n >= 0 => {
                                    let secs = u32::try_from(n).map_err(|_| {
                                        Failure::bad("preempt.exempt_time exceeds u32")
                                    })?;
                                    settings.preempt_exempt_secs = Some(Some(secs));
                                }
                                Number::Is(_) => {
                                    return Err(Failure::bad(
                                        "preempt.exempt_time must be non-negative",
                                    ));
                                }
                            }
                        }
                    }
                }
                _ => {}
            }
        }

        let op = if view.accounts.qos_id(&name).is_some() {
            Op::Modify {
                entity: Entity::Qos,
                filter: Filter {
                    names: vec![name],
                    ..Filter::default()
                },
                settings: Box::new(settings),
            }
        } else {
            Op::AddQos {
                names: vec![name],
                settings,
            }
        };
        let outcome = commit_account_op(call, op, SOURCE)?;
        for note in outcome.notes {
            call.warn(note, SOURCE);
        }
    }
    Ok(())
}

/// `DELETE /slurmdb/v0.0.{40..46}/qos/{qos}`
pub(super) fn delete_qos(call: &mut Call, _j: &mut Json) -> Result<(), Failure> {
    const SOURCE: &str = "slurmdb_qos_remove";
    let _view = require_operator(call, SOURCE)?;
    let raw = call.args.first().map_or("", String::as_str);
    let name = normalized_name(raw, "qos")?;
    let outcome = commit_account_op(
        call,
        Op::Remove {
            entity: Entity::Qos,
            filter: Filter {
                names: vec![name],
                ..Filter::default()
            },
        },
        SOURCE,
    )?;
    if outcome.is_empty() {
        return Err(missing(SOURCE));
    }
    Ok(())
}

/// `GET /slurmdb/v0.0.{40..46}/wckeys`
pub(super) fn wckeys(call: &mut Call, j: &mut Json) -> Result<(), Failure> {
    let _view = view(call, "slurmdb_wckeys_get", WCKEY)?;
    j.arr("wckeys", |_| {});
    Ok(())
}

/// `POST /slurmdb/v0.0.{40..46}/wckeys`
pub(super) fn post_wckeys(call: &mut Call, _j: &mut Json) -> Result<(), Failure> {
    const SOURCE: &str = "slurmdb_wckeys_add";
    let _view = require_operator(call, SOURCE)?;
    Err(Failure::new(
        501,
        "Not Implemented",
        "purr keeps no wckeys",
        SOURCE,
    ))
}

/// `DELETE /slurmdb/v0.0.{40..46}/wckeys`
pub(super) fn delete_wckeys(call: &mut Call, _j: &mut Json) -> Result<(), Failure> {
    const SOURCE: &str = "slurmdb_wckeys_remove";
    let _view = require_operator(call, SOURCE)?;
    Err(Failure::new(
        501,
        "Not Implemented",
        "purr keeps no wckeys",
        SOURCE,
    ))
}

#[cfg(test)]
mod access_tests {
    use purr_core::acct::{Account, Accounts, Change, User};

    use super::*;

    fn fixture() -> AccountsView {
        let mut db = Accounts::default();
        let mut lab = Account::default();
        lab.coordinators.insert("coord".into());
        assert!(db.apply(&Change::PutAccount("lab".into(), lab)).is_ok());
        assert!(
            db.apply(&Change::PutAccount("other".into(), Account::default()))
                .is_ok()
        );
        for (name, default_account) in [
            ("alice", Some("other")),
            ("bob", Some("lab")),
            ("carol", Some("other")),
            ("coord", Some("lab")),
        ] {
            assert!(
                db.apply(&Change::PutUser(
                    name.into(),
                    User {
                        default_account: default_account.map(str::to_owned),
                        admin: Admin::None,
                    },
                ))
                .is_ok()
            );
        }
        for (id, account, parent, user) in [
            (3, "lab", 1, None),
            (4, "other", 1, None),
            (5, "lab", 3, Some("alice")),
            (6, "lab", 3, Some("bob")),
            (7, "other", 4, Some("carol")),
            (8, "lab", 3, Some("coord")),
        ] {
            let assoc = Assoc {
                account: account.into(),
                parent,
                user: user.map(str::to_owned),
                ..Assoc::default()
            };
            assert!(db.apply(&Change::PutAssoc(id, assoc)).is_ok());
        }
        AccountsView {
            reader: Some("alice".into()),
            accounts: db.into(),
            may_coordinate: true,
            ..AccountsView::default()
        }
    }

    #[test]
    fn user_visibility_follows_self_coordinator_and_operator_roles() {
        let mut view = fixture();
        let member = Access::new(&view);
        assert!(member.user("alice"));
        assert!(!member.user("bob"));
        assert!(!member.user("carol"));
        assert_eq!(member.default_account("alice", Some("other")), "other");

        view.reader = Some("coord".into());
        let coord = Access::new(&view);
        assert!(coord.user("coord") && coord.user("alice") && coord.user("bob"));
        assert!(!coord.user("carol"));
        assert_eq!(coord.default_account("bob", Some("lab")), "lab");
        assert_eq!(coord.default_account("alice", Some("other")), "");

        view.may_coordinate = false;
        let unconfined_off = Access::new(&view);
        assert!(unconfined_off.user("coord"));
        assert!(!unconfined_off.user("alice"));

        view.operator = true;
        let operator = Access::new(&view);
        assert!(operator.user("carol"));
        assert_eq!(operator.default_account("alice", Some("other")), "other");
        assert_eq!(admin_level(Admin::None), "None");
        assert_eq!(admin_level(Admin::Operator), "Operator");
        assert_eq!(admin_level(Admin::Administrator), "Administrator");
    }
}
