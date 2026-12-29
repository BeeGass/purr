//! Read-only accounting records from a single controller snapshot. The controller
//! resolves the login and its rights, even when the web server is on another host.

mod limits;
mod shares;
pub(super) use shares::shares;
#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, BTreeSet};

use purr_core::acct::{Admin, Assoc, QosFlags, Shares};
use purr_core::view::accounting::AccountsView;
use purr_core::view::{Answer, ClusterView, Query};

use super::reply::{Failure, during};
use super::route::Call;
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
