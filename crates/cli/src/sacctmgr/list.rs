//! `show` and `list`: tables of what the accounts hold.

use std::fmt::Write;

use purr_core::acct::op::Filter;
use purr_core::acct::{Accounts, Amount, Count, Limits, ROOT, ROOT_ASSOC, Shares, Tres};
use purr_core::cluster::ClusterConfig;
use purr_core::reserve::Reservation;
use purr_core::time::Time;
use purr_core::view::ClusterView;
use purr_core::view::accounting::AccountsView;

use super::change::condition;
use super::fields::{Column, columns};
use super::words::{Item, Subject};
use super::{Session, preempt_mode};
use crate::json::{Json, Num};
use crate::{limits, text};

const ASSOC: &str = "cluster,account,user,partition,share,priority,grpjobs,grptres,grpsubmit,\
    grpwall,grptresmins,maxjobs,maxtres,maxtrespernode,maxsubmit,maxwall,maxtresmins,qos,\
    defaultqos,grptresrunmins";
const ACCOUNT: &str = "account,description,organization";
const ACCOUNT_ASSOC: &str = "cluster,parentname,user,share,priority,grpjobs,grpnodes,grpcpus,\
    grpmem,grpsubmit,grpwall,grpcpumins,maxjobs,maxnodes,maxcpus,maxsubmit,maxwall,maxcpumins,\
    qos,defaultqos";
const USER: &str = "user,defaultaccount,adminlevel";
const USER_ASSOC: &str = "cluster,account,partition,share,priority,maxjobs,maxnodes,maxcpus,\
    maxsubmit,maxwall,maxcpumins,qos,defaultqos";
const QOS: &str = "name,priority,gracetime,preempt,preemptexempttime,preemptmode,flags%40,\
    usagethreshold,usagefactor,grptres,grptresmins,grptresrunmins,grpjobs,grpsubmit,grpwall,\
    maxtres,maxtrespernode,maxtresmins,maxwall,maxtrespu,maxjobspu,maxsubmitpu,maxtrespa,\
    maxtresrunminspa%22,maxtresrunminspu%22,maxjobspa,maxsubmitpa,mintres";
const CLUSTER: &str = "cluster,controlhost,controlport,rpc,share,grpjobs,grptres,grpsubmit,\
    maxjobs,maxtres,maxsubmit,maxwall,qos,defaultqos";
const TRES: &str = "type,name%15,id";
const RESOURCE: &str = "name,server,servertype,count,percentallowed,type,description";
const PROBLEM: &str = "cluster,account,user,problem";
const RESERVATION_DEFAULT: &str = "cluster,name,tres,nodenames,timestart,timeend,flags";
const RESERVATION_FIELDS: &[(&str, &str, i32)] = &[
    ("cluster", "Cluster", 10),
    ("name", "Name", 15),
    ("tres", "TRES", 15),
    ("nodenames", "NodeNames", -15),
    ("nodecount", "NodeCount", 9),
    ("timestart", "TimeStart", 19),
    ("timeend", "TimeEnd", 19),
    ("flags", "Flags", 15),
    ("users", "Users", -12),
    ("groups", "Groups", -12),
    ("licenses", "Licenses", -12),
    ("state", "State", 8),
];

fn matches_glob(wanted: &[String], value: &str) -> bool {
    wanted.is_empty()
        || wanted
            .iter()
            .any(|pattern| crate::glob::matches(pattern, value, true))
}

pub(super) fn check_cluster_filter(
    filter: &Filter,
    allow_users: bool,
    subject: &str,
) -> Result<(), String> {
    let disallowed = !filter.accounts.is_empty()
        || !filter.partitions.is_empty()
        || !filter.parents.is_empty()
        || !filter.organizations.is_empty()
        || !filter.descriptions.is_empty()
        || !filter.default_accounts.is_empty()
        || filter.admin.is_some()
        || (!allow_users && !filter.users.is_empty());
    if disallowed {
        return Err(format!("Unsupported condition for {subject}"));
    }
    Ok(())
}

/// Active configuration settings as `(key, value)` pairs, matching `scontrol show config`.
#[must_use]
pub(super) fn configuration_entries(config: &ClusterConfig) -> Vec<(String, String)> {
    purr_conf::describe(config, None)
        .into_iter()
        .map(|(key, value)| {
            let value = if key == "AccountingStorageType" {
                "accounting_storage/purr".to_owned()
            } else {
                value
            };
            (key, value)
        })
        .collect()
}

/// Filters configuration settings by optional cluster and setting-name patterns.
#[must_use]
pub(super) fn filter_configuration(
    entries: Vec<(String, String)>,
    filter: &Filter,
    cluster_name: &str,
) -> Vec<(String, String)> {
    if !matches_glob(&filter.clusters, cluster_name) {
        return Vec::new();
    }
    entries
        .into_iter()
        .filter(|(key, _)| matches_glob(&filter.names, key))
        .collect()
}

/// Renders `sacctmgr show configuration` as aligned text or parsable rows.
#[must_use]
pub(super) fn format_configuration(
    entries: &[(String, String)],
    now: Time,
    header: bool,
    parsable: Option<bool>,
) -> String {
    if let Some(trailing) = parsable {
        let rows: Vec<Vec<String>> = entries
            .iter()
            .map(|(key, value)| vec![text::safe(key).into_owned(), text::safe(value).into_owned()])
            .collect();
        return table(
            &[("Setting", -23), ("Value", -20)],
            &rows,
            header,
            Some(trailing),
        );
    }
    let mut out = String::new();
    if header {
        let _ = writeln!(out, "Configuration data as of {}", text::timestamp(now));
    }
    for (key, value) in entries {
        let _ = writeln!(out, "{:<23} = {}", text::safe(key), text::safe(value));
    }
    out
}

/// Renders `sacctmgr --json show configuration` as a lossless array of key/value pairs.
#[must_use]
pub(super) fn format_configuration_json(
    entries: &[(String, String)],
    now: Time,
    cluster_name: &str,
    command: &[&str],
) -> String {
    Json::document(|j| {
        j.arr("configuration", |j| {
            for (key, value) in entries {
                j.obj("", |j| {
                    j.str("name", key);
                    j.str("value", value);
                });
            }
        });
        j.num("last_update", Num::from(Some(now.secs())));
        j.trailer(command, cluster_name);
    })
}

/// Reads reservation `format=name,name%width,...` columns.
///
/// # Errors
/// Returns an error if a column name is unknown, ambiguous, or has an invalid width.
pub(super) fn reservation_columns(
    format: Option<&str>,
) -> Result<Vec<(&'static str, &'static str, i32)>, String> {
    let spec = format.unwrap_or(RESERVATION_DEFAULT);
    spec.split(',')
        .filter(|part| !part.is_empty())
        .map(|part| {
            let (name, width) = match part.split_once('%') {
                Some((name, raw)) => {
                    let parsed = raw
                        .parse::<i32>()
                        .map_err(|_| format!("Invalid width '{raw}' for field '{name}'"))?;
                    (name, Some(parsed))
                }
                None => (part, None),
            };
            let needle = name.to_ascii_lowercase();
            let exact = RESERVATION_FIELDS.iter().find(|f| f.0 == needle);
            let found = if let Some(field) = exact {
                *field
            } else {
                let mut found = RESERVATION_FIELDS
                    .iter()
                    .filter(|f| f.0.starts_with(&needle));
                let first = found
                    .next()
                    .filter(|_| !needle.is_empty())
                    .ok_or_else(|| format!("Unknown field '{name}'"))?;
                if found.next().is_some() {
                    return Err(format!("Ambiguous field '{name}'"));
                }
                *first
            };
            Ok((found.0, found.1, width.unwrap_or(found.2)))
        })
        .collect()
}

/// Filters reservations by optional cluster, name, and user conditions.
#[must_use]
pub(super) fn filter_reservations<'a>(
    cluster: &'a ClusterView,
    filter: &Filter,
) -> Vec<&'a Reservation> {
    if !matches_glob(&filter.clusters, &cluster.name) {
        return Vec::new();
    }
    cluster
        .reservations
        .iter()
        .filter(|reservation| {
            if !matches_glob(&filter.names, &reservation.name) {
                return false;
            }
            if filter.users.is_empty() {
                return true;
            }
            reservation.uids.iter().any(|uid| {
                let decimal = uid.to_string();
                let resolved = purr_sys::user::by_uid(*uid).map(|u| u.name);
                matches_glob(&filter.users, resolved.as_deref().unwrap_or(&decimal))
                    || matches_glob(&filter.users, &decimal)
            })
        })
        .collect()
}

fn reservation_flags(reservation: &Reservation) -> Vec<&'static str> {
    let repeat = reservation.period.every.and_then(|every| match every.0 {
        3_600_000 => Some("HOURLY"),
        86_400_000 => Some("DAILY"),
        604_800_000 => Some("WEEKLY"),
        _ => None, // exhaustive-ok: matching i64 repeat period in milliseconds; custom periods omit named flag
    });
    reservation
        .maintenance
        .then_some("MAINT")
        .into_iter()
        .chain(repeat)
        .chain(reservation.nodes.is_empty().then_some("ANY_NODES"))
        .collect()
}

fn reservation_cpus(cluster: &ClusterView, reservation: &Reservation) -> u32 {
    cluster
        .nodes
        .iter()
        .filter(|n| reservation.nodes.contains(&n.config.name))
        .map(|n| n.config.cpus())
        .fold(0_u32, u32::saturating_add)
}

fn reservation_ids(ids: &[u32], lookup: impl Fn(u32) -> Option<String>) -> String {
    ids.iter()
        .map(|id| lookup(*id).unwrap_or_else(|| id.to_string()))
        .collect::<Vec<_>>()
        .join(",")
}

fn reservation_licenses(reservation: &Reservation) -> String {
    reservation
        .licenses
        .iter()
        .map(|(name, count)| format!("{name}:{count}"))
        .collect::<Vec<_>>()
        .join(",")
}

/// Renders one column of a reservation row.
#[must_use]
pub(super) fn reservation_value(
    cluster: &ClusterView,
    reservation: &Reservation,
    field: &str,
) -> String {
    let next = reservation.period.next(cluster.now);
    match field {
        "cluster" => cluster.name.clone(),
        "name" => reservation.name.clone(),
        "tres" if reservation.nodes.is_empty() => String::new(),
        "tres" => format!("cpu={}", reservation_cpus(cluster, reservation)),
        "nodenames" => text::node_list(&reservation.nodes),
        "nodecount" => reservation.nodes.len().to_string(),
        "timestart" => next.map_or_else(String::new, |(from, _)| text::timestamp(from)),
        "timeend" => next.map_or_else(String::new, |(_, until)| text::timestamp(until)),
        "flags" => reservation_flags(reservation).join(","),
        "users" => reservation_ids(&reservation.uids, |uid| {
            purr_sys::user::by_uid(uid).map(|u| u.name)
        }),
        "groups" => reservation_ids(&reservation.gids, purr_sys::user::group_name),
        "licenses" => reservation_licenses(reservation),
        "state" => match next {
            Some((from, _)) if from <= cluster.now => "ACTIVE".to_owned(),
            Some(_) => "INACTIVE".to_owned(),
            None => "EXPIRED".to_owned(),
        },
        _ => String::new(), // exhaustive-ok: matching &str column name; unknown fields render empty
    }
}

/// Renders `sacctmgr --json show reservations`, reusing `scontrol`'s reservation JSON schema.
#[must_use]
pub(super) fn format_reservations_json(
    cluster: &ClusterView,
    selected: &[&Reservation],
    command: &[&str],
) -> String {
    Json::document(|j| {
        j.arr("reservations", |j| {
            for reservation in selected {
                j.obj("", |j| {
                    crate::scontrol::reservations::json(j, reservation, cluster);
                });
            }
        });
        j.num("last_update", Num::from(Some(cluster.now.secs())));
        j.trailer(command, &cluster.name);
    })
}

fn json_entity(subject: Subject) -> Option<&'static str> {
    match subject {
        Subject::Association => Some("associations"),
        Subject::Account => Some("accounts"),
        Subject::User => Some("users"),
        Subject::Qos => Some("qos"),
        Subject::Cluster => Some("clusters"),
        Subject::Resource => Some("resources"),
        Subject::Tres => Some("tres"),
        Subject::Problem => Some("problems"),
        Subject::Other("configuration") => Some("configuration"),
        Subject::Other("reservation") => Some("reservations"),
        Subject::Coordinator | Subject::Other(_) => None,
    }
}

fn show_name(subject: Subject) -> &'static str {
    match subject {
        Subject::Association => "association",
        Subject::Account => "account",
        Subject::User => "user",
        Subject::Qos => "qos",
        Subject::Cluster => "cluster",
        Subject::Resource => "resource",
        Subject::Tres => "tres",
        Subject::Problem => "problem",
        Subject::Other("configuration") => "configuration",
        Subject::Other("reservation") => "reservations",
        Subject::Coordinator | Subject::Other(_) => "",
    }
}

/// Renders a table-backed `sacctmgr --json show` document.
#[must_use]
pub(super) fn format_json_rows(
    entity: &str,
    fields: &[&str],
    lines: &[Vec<String>],
    command: &[&str],
    cluster: &str,
) -> String {
    Json::document(|j| {
        j.arr(entity, |j| {
            for line in lines {
                j.obj("", |j| {
                    for (name, cell) in fields.iter().copied().zip(line) {
                        if matches!(
                            name,
                            "id" | "parentid"
                                | "controlport"
                                | "rpc"
                                | "nodecount"
                                | "count"
                                | "percentallowed"
                        ) && let Ok(number) = cell.parse::<u64>()
                        {
                            j.raw(name, number);
                        } else {
                            j.str(name, cell);
                        }
                    }
                });
            }
        });
        j.trailer(command, cluster);
    })
}

fn run_configuration(session: &Session, items: &[Item]) -> i32 {
    let shown = match read(Subject::Other("configuration"), items, false) {
        Ok(shown) => shown,
        Err(why) => {
            eprintln!(" {why}");
            return 1;
        }
    };
    if shown.format.is_some() {
        eprintln!(" format= is not supported for configuration");
        return 1;
    }
    if let Err(why) = check_cluster_filter(&shown.filter, false, "configuration") {
        eprintln!(" {why}");
        return 1;
    }
    let Ok(config) = Session::config() else {
        return 1;
    };
    let cluster_name = config.name.clone();
    let entries =
        filter_configuration(configuration_entries(&config), &shown.filter, &cluster_name);
    let now = text::now();
    let out = if session.json {
        format_configuration_json(
            &entries,
            now,
            &cluster_name,
            &["sacctmgr", "show", "configuration"],
        )
    } else {
        format_configuration(&entries, now, session.header, session.parsable)
    };
    crate::emit(&out);
    0
}

fn run_reservations(session: &Session, items: &[Item]) -> i32 {
    let shown = match read(Subject::Other("reservation"), items, false) {
        Ok(shown) => shown,
        Err(why) => {
            eprintln!(" {why}");
            return 1;
        }
    };
    if let Err(why) = check_cluster_filter(&shown.filter, true, "reservations") {
        eprintln!(" {why}");
        return 1;
    }
    let columns = if session.json {
        if shown.format.is_some() {
            eprintln!(" format= is not supported with --json for reservations");
            return 1;
        }
        Vec::new()
    } else {
        match reservation_columns(shown.format.as_deref()) {
            Ok(columns) => columns,
            Err(why) => {
                eprintln!("{why}");
                return 1;
            }
        }
    };
    let Ok(cluster) = Session::cluster() else {
        return 1;
    };
    let selected = filter_reservations(&cluster, &shown.filter);
    if session.json {
        let out =
            format_reservations_json(&cluster, &selected, &["sacctmgr", "show", "reservations"]);
        crate::emit(&out);
        return 0;
    }
    let rows: Vec<Vec<String>> = selected
        .iter()
        .map(|reservation| {
            columns
                .iter()
                .map(|(name, _, _)| {
                    let raw = reservation_value(&cluster, reservation, name);
                    if session.parsable.is_some() {
                        text::safe(&raw).into_owned()
                    } else {
                        raw
                    }
                })
                .collect()
        })
        .collect();
    let headers: Vec<(&str, i32)> = columns.iter().map(|(_, h, w)| (*h, *w)).collect();
    crate::emit(&table(&headers, &rows, session.header, session.parsable));
    0
}

/// What `show` was asked for besides conditions.
// GUARDRAIL-ALLOW(DESIGN-BOOL-STATE-MATRIX): owner=API-DESIGN reason=orthogonal display flags (with_assoc, with_coord, tree, raw_qos)
#[derive(Debug, Default)]
struct Shown {
    filter: Filter,
    format: Option<String>,
    with_assoc: bool,
    with_coord: bool,
    tree: bool,
    raw_qos: bool,
}

fn read(subject: Subject, items: &[Item], with_assoc: bool) -> Result<Shown, String> {
    let mut shown = Shown {
        with_assoc,
        ..Shown::default()
    };
    for item in items {
        if item.key == "format" {
            shown.format = Some(item.value.clone());
            continue;
        }
        if !item.key.is_empty() {
            // Expand names only for the read-only command. The same
            // condition decoder is shared with delete and modify.
            if item.value.contains('[')
                && !matches!(item.key.as_str(), "description" | "organization")
            {
                let mut expanded = item.clone();
                expanded.value = crate::glob::list(Some(&item.value))?.join(",");
                condition(subject, &mut shown.filter, &expanded)?;
            } else {
                condition(subject, &mut shown.filter, item)?;
            }
            continue;
        }
        let word = item.value.to_ascii_lowercase();
        match word.as_str() {
            w if "withassoc".starts_with(w) && w.len() >= 5 => shown.with_assoc = true,
            w if "withcoordinators".starts_with(w) && w.len() >= 5 => shown.with_coord = true,
            "tree" => shown.tree = true,
            "withrawqoslevel" => shown.raw_qos = true,
            "wopinfo"
            | "wopl"
            | "withoutparentinfo"
            | "withoutparentlimits"
            | "withoutparentid"
            | "onlydefaults"
            | "withdeleted"
            | "and" => {}
            _ => shown.filter.names.extend(crate::glob::list(Some(&word))?),
        }
    }
    Ok(shown)
}

/// One line of a listing.
#[derive(Debug)]
enum Row<'a> {
    /// An association, with how deep it is in the tree.
    Assoc {
        id: u32,
        depth: usize,
    },
    Account {
        name: &'a str,
        assoc: Option<u32>,
    },
    User {
        name: &'a str,
        assoc: Option<u32>,
    },
    Qos(u32),
    Cluster,
    Resource(&'a purr_core::acct::Resource),
    Tres(&'a str, usize),
    Problem {
        account: &'a str,
        user: &'a str,
        problem: &'static str,
    },
}

/// The associations in the order of the tree: each account, its users, then its accounts.
pub(crate) fn tree(db: &Accounts) -> Vec<(u32, usize)> {
    let mut out = Vec::new();
    let mut stack = vec![(ROOT_ASSOC, 0)];
    while let Some((id, depth)) = stack.pop() {
        out.push((id, depth));
        let mut users = Vec::new();
        let mut accounts = Vec::new();
        for child in db.below(id) {
            let Some(assoc) = db.assoc(child) else {
                continue;
            };
            match &assoc.user {
                Some(user) => users.push((user, &assoc.partition, child)),
                None => accounts.push((&assoc.account, child)),
            }
        }
        users.sort();
        accounts.sort();
        out.extend(users.into_iter().map(|(_, _, child)| (child, depth + 1)));
        stack.extend(accounts.into_iter().rev().map(|(_, c)| (c, depth + 1)));
    }
    out
}

/// True if the conditions leave an association in.
fn meets(view: &AccountsView, filter: &Filter, id: u32) -> bool {
    let db = &view.accounts;
    let Some(a) = db.assoc(id) else {
        return false;
    };
    let among = |wanted: &[String], value: &str| {
        wanted.is_empty() || wanted.iter().any(|w| crate::glob::matches(w, value, true))
    };
    let parent = db.assoc(a.parent).map_or("", |p| p.account.as_str());
    among(&filter.accounts, &a.account)
        && among(&filter.users, a.user.as_deref().unwrap_or_default())
        && among(
            &filter.partitions,
            a.partition.as_deref().unwrap_or_default(),
        )
        && among(&filter.clusters, &view.cluster)
        && among(&filter.parents, parent)
}

fn rows<'a>(view: &'a AccountsView, subject: Subject, shown: &Shown) -> Vec<Row<'a>> {
    let db = &*view.accounts;
    let filter = &shown.filter;
    let among =
        |wanted: &[String], value: &str| wanted.is_empty() || crate::glob::any(wanted, value);
    match subject {
        Subject::Association => {
            let mut filter = filter.clone();
            filter.accounts.append(&mut filter.names);
            tree(db)
                .into_iter()
                .filter(|(id, _)| meets(view, &filter, *id))
                .map(|(id, depth)| Row::Assoc { id, depth })
                .collect()
        }
        Subject::Account => {
            let chosen = db.accounts().filter(|(name, account)| {
                among(&filter.names, name)
                    && among(&filter.organizations, &account.organization)
                    && among(&filter.descriptions, &account.description)
                    && among(&filter.clusters, &view.cluster)
            });
            chosen
                .flat_map(|(name, _)| {
                    if !shown.with_assoc {
                        return vec![Row::Account { name, assoc: None }];
                    }
                    let own = db.account_assoc(name);
                    let users = own.into_iter().flat_map(|id| {
                        let mut users: Vec<_> = db
                            .below(id)
                            .filter_map(|c| Some((db.assoc(c)?.user.clone()?, c)))
                            .filter(|(u, _)| among(&filter.users, u))
                            .collect();
                        users.sort();
                        users.into_iter().map(|(_, c)| c)
                    });
                    let account = own.filter(|_| filter.users.is_empty());
                    let each = account.into_iter().chain(users);
                    each.map(|id| Row::Account {
                        name,
                        assoc: Some(id),
                    })
                    .collect()
                })
                .collect()
        }
        Subject::User => {
            let chosen = db.users().filter(|(name, user)| {
                let default = user.default_account.as_deref().unwrap_or_default();
                among(&filter.names, name)
                    && among(&filter.default_accounts, default)
                    && filter.admin.is_none_or(|a| a == user.admin)
                    && (filter.accounts.is_empty() && filter.partitions.is_empty()
                        || db.assocs_of(name).any(|(id, _)| meets(view, filter, id)))
            });
            chosen
                .flat_map(|(name, _)| {
                    if !shown.with_assoc {
                        return vec![Row::User { name, assoc: None }];
                    }
                    let mut own: Vec<_> = db
                        .assocs_of(name)
                        .filter(|(id, _)| meets(view, filter, *id))
                        .map(|(id, a)| (&a.account, &a.partition, id))
                        .collect();
                    own.sort();
                    own.into_iter()
                        .map(|(_, _, id)| Row::User {
                            name,
                            assoc: Some(id),
                        })
                        .collect()
                })
                .collect()
        }
        Subject::Qos => db
            .all_qos()
            .filter(|(_, q)| among(&filter.names, &q.name))
            .map(|(id, _)| Row::Qos(id))
            .collect(),
        Subject::Cluster => {
            let here = among(&filter.names, &view.cluster);
            here.then_some(Row::Cluster).into_iter().collect()
        }
        Subject::Resource => db
            .resources()
            .iter()
            .filter(|(key, r)| {
                (filter.names.is_empty()
                    || crate::glob::any(&filter.names, key)
                    || crate::glob::any(&filter.names, &r.name))
                    && among(&filter.servers, r.server.as_deref().unwrap_or_default())
                    && among(
                        &filter.server_types,
                        r.server_type.as_deref().unwrap_or_default(),
                    )
                    && among(&filter.descriptions, &r.description)
                    && among(&filter.clusters, &view.cluster)
                    && filter.resource_type.is_none_or(|t| t == r.kind)
            })
            .map(|(_, r)| Row::Resource(r))
            .collect(),
        Subject::Tres => (view.tres.iter().enumerate())
            .filter(|(_, name)| among(&filter.names, name))
            .map(|(i, name)| Row::Tres(name, i))
            .collect(),
        Subject::Problem => problems(view),
        Subject::Coordinator | Subject::Other(_) => Vec::new(),
    }
}

/// What `sacctmgr show problem` reports.
fn problems(view: &AccountsView) -> Vec<Row<'_>> {
    let db = &view.accounts;
    let empty = db.accounts().filter(|(name, _)| {
        let below = db
            .account_assoc(name)
            .into_iter()
            .flat_map(|id| db.below(id));
        *name != ROOT && !below.filter_map(|c| db.assoc(c)).any(|a| a.user.is_some())
    });
    let empty = empty.map(|(account, _)| Row::Problem {
        account,
        user: "",
        problem: "Account has no users",
    });
    let users = db.users().filter_map(|(user, record)| {
        let problem = if purr_sys::user::by_name(user).is_none() {
            "User does not have a uid"
        } else if record.default_account.is_none() {
            "User does not have Default Account"
        } else {
            return None;
        };
        Some(Row::Problem {
            account: "",
            user,
            problem,
        })
    });
    empty.chain(users).collect()
}

/// A limit on resources as a column shows it.
fn amounts(limits_of: &Limits, kind: Amount) -> String {
    limits_of
        .tres
        .get(&kind)
        .map_or_else(String::new, limits::tres)
}

/// The limit on one resource, as the old columns such as `GrpCPUs` show it.
fn one(limits_of: &Limits, kind: Amount, name: &str) -> String {
    let amount = limits_of.amount(kind, name);
    let shown = |a| {
        if name == "mem" {
            text::mem(a)
        } else {
            a.to_string()
        }
    };
    amount.map_or_else(String::new, shown)
}

fn count(limits_of: &Limits, kind: Count) -> String {
    limits_of
        .count(kind)
        .map_or_else(String::new, |n| n.to_string())
}

fn wall(limits_of: &Limits, kind: Count) -> String {
    limits_of.count(kind).map_or_else(String::new, limits::wall)
}

/// What an association shows in a column.
fn association(view: &AccountsView, id: u32, field: &str, raw_qos: bool) -> String {
    let db = &view.accounts;
    let Some(a) = db.assoc(id) else {
        return String::new();
    };
    // Limits on each job or user come from above where an association has none.
    let near = db.inherited(id);
    let own = &a.limits;
    match field {
        "account" => a.account.clone(),
        "cluster" => view.cluster.clone(),
        "user" => a.user.clone().unwrap_or_default(),
        "partition" => a.partition.clone().unwrap_or_default(),
        "share" => match a.shares {
            Shares::Parent => "parent".to_owned(),
            Shares::Count(n) => n.to_string(),
        },
        "priority" => db.priority(id).map_or_else(String::new, |p| p.to_string()),
        "id" => id.to_string(),
        "parentid" if a.parent != 0 => a.parent.to_string(),
        "parentname" => {
            let above = db.assoc(a.parent).filter(|_| a.user.is_none());
            above.map_or_else(String::new, |p| p.account.clone())
        }
        "qos" if raw_qos => a.qos.join(","),
        "qos" => db.allowed_qos(id).into_iter().collect::<Vec<_>>().join(","),
        "qosraw" => a.qos.join(","),
        "defaultqos" => db.default_qos(id).unwrap_or_default().to_owned(),
        "grpjobs" => count(own, Count::GrpJobs),
        "grpjobsaccrue" => count(own, Count::GrpJobsAccrue),
        "grpsubmit" => count(own, Count::GrpSubmit),
        "grpwall" => wall(own, Count::GrpWall),
        "grptres" => amounts(own, Amount::GrpTres),
        "grptresmins" => amounts(own, Amount::GrpTresMins),
        "grptresrunmins" => amounts(own, Amount::GrpTresRunMins),
        "grpcpus" => one(own, Amount::GrpTres, "cpu"),
        "grpmem" => one(own, Amount::GrpTres, "mem"),
        "grpnodes" => one(own, Amount::GrpTres, "node"),
        "grpcpumins" => one(own, Amount::GrpTresMins, "cpu"),
        "grpcpurunmins" => one(own, Amount::GrpTresRunMins, "cpu"),
        "maxjobs" => count(&near, Count::MaxJobs),
        "maxjobsaccrue" => count(&near, Count::MaxJobsAccrue),
        "maxsubmit" => count(&near, Count::MaxSubmit),
        "maxwall" => wall(&near, Count::MaxWall),
        "maxtres" => amounts(&near, Amount::MaxTresPj),
        "maxtrespernode" => amounts(&near, Amount::MaxTresPn),
        "maxtresmins" => amounts(&near, Amount::MaxTresMinsPj),
        "maxcpus" => one(&near, Amount::MaxTresPj, "cpu"),
        "maxnodes" => one(&near, Amount::MaxTresPj, "node"),
        "maxcpumins" => one(&near, Amount::MaxTresMinsPj, "cpu"),
        _ => String::new(),
    }
}

/// What a QOS shows in a column.
fn quality(view: &AccountsView, id: u32, field: &str) -> String {
    let db = &view.accounts;
    let Some(q) = db.qos(id) else {
        return String::new();
    };
    let l = &q.limits;
    let factor = |f: Option<u64>| f.map_or_else(String::new, |f| limits::decimal(f, 6));
    match field {
        "name" => q.name.clone(),
        "description" => q.description.clone(),
        "id" => id.to_string(),
        "priority" => q.priority.to_string(),
        "gracetime" => text::long_duration(q.grace_secs.into()),
        "preempt" => q.preempt.iter().cloned().collect::<Vec<_>>().join(","),
        "preemptexempttime" => q
            .preempt_exempt_secs
            .map_or_else(String::new, |s| text::long_duration(s.into())),
        "preemptmode" => preempt_mode(q.preempt_mode),
        "flags" => {
            let named = purr_core::acct::QosFlags::NAMED.iter();
            let set = named.filter(|(f, _)| q.flags.has(*f)).map(|(_, n)| *n);
            set.collect::<Vec<_>>().join(",")
        }
        "usagethreshold" => factor(q.usage_threshold),
        "usagefactor" => factor(Some(q.usage_factor)),
        "limitfactor" => factor(q.limit_factor),
        "grpjobs" => count(l, Count::GrpJobs),
        "grpjobsaccrue" => count(l, Count::GrpJobsAccrue),
        "grpsubmit" => count(l, Count::GrpSubmit),
        "grpwall" => wall(l, Count::GrpWall),
        "grptres" => amounts(l, Amount::GrpTres),
        "grptresmins" => amounts(l, Amount::GrpTresMins),
        "grptresrunmins" => amounts(l, Amount::GrpTresRunMins),
        "maxwall" => wall(l, Count::MaxWall),
        "maxtres" => amounts(l, Amount::MaxTresPj),
        "maxtrespernode" => amounts(l, Amount::MaxTresPn),
        "maxtresmins" => amounts(l, Amount::MaxTresMinsPj),
        "maxtrespu" => amounts(l, Amount::MaxTresPu),
        "maxtrespa" => amounts(l, Amount::MaxTresPa),
        "maxtresrunminspu" => amounts(l, Amount::MaxTresRunMinsPu),
        "maxtresrunminspa" => amounts(l, Amount::MaxTresRunMinsPa),
        "mintres" => amounts(l, Amount::MinTresPj),
        "maxjobs" | "maxjobspu" => count(l, Count::MaxJobsPu),
        "maxjobspa" => count(l, Count::MaxJobsPa),
        "maxsubmit" | "maxsubmitpu" => count(l, Count::MaxSubmitPu),
        "maxsubmitpa" => count(l, Count::MaxSubmitPa),
        "maxjobsaccruepu" => count(l, Count::MaxJobsAccruePu),
        "maxjobsaccruepa" => count(l, Count::MaxJobsAccruePa),
        "minpriothreshold" => count(l, Count::MinPrioThreshold),
        _ => String::new(),
    }
}

/// The number `sacctmgr` gives a resource.
pub(crate) fn tres_id(name: &str, position: usize) -> usize {
    const KNOWN: [&str; 8] = [
        "cpu", "mem", "energy", "node", "billing", "fs/disk", "vmem", "pages",
    ];
    let own = KNOWN.iter().position(|k| *k == name);
    own.map_or_else(|| 1001 + position.saturating_sub(KNOWN.len()), |i| i + 1)
}

/// What a row shows in a column.
fn value(session: &Session, view: &AccountsView, row: &Row<'_>, field: &str, raw: bool) -> String {
    let db = &view.accounts;
    match row {
        Row::Assoc { id, depth } => {
            let shown = association(view, *id, field, raw);
            let indented = field == "account" && *depth > 0;
            if indented && session.tree {
                format!("{:depth$}{shown}", "")
            } else {
                shown
            }
        }
        Row::Account { name, assoc } => {
            let account = db.account(name);
            match field {
                "account" => (*name).to_owned(),
                "description" => account.map_or_else(String::new, |a| a.description.clone()),
                "organization" => account.map_or_else(String::new, |a| a.organization.clone()),
                "coordinators" => account.map_or_else(String::new, |a| {
                    a.coordinators.iter().cloned().collect::<Vec<_>>().join(",")
                }),
                "flags" => account
                    .filter(|a| a.users_are_coords)
                    .map_or_else(String::new, |_| "UsersAreCoords".to_owned()),
                _ => assoc.map_or_else(String::new, |id| association(view, id, field, raw)), // exhaustive-ok: matching &str column name; remaining fields delegate to association()
            }
        }
        Row::User { name, assoc } => {
            let user = db.user(name);
            match field {
                "user" => (*name).to_owned(),
                "defaultaccount" => user
                    .and_then(|u| u.default_account.clone())
                    .unwrap_or_default(),
                "adminlevel" => user.map_or_else(String::new, |u| format!("{:?}", u.admin)),
                "coordinators" => db.coordinated(name).join(","),
                _ => assoc.map_or_else(String::new, |id| association(view, id, field, raw)), // exhaustive-ok: matching &str column name; remaining fields delegate to association()
            }
        }
        Row::Qos(id) => quality(view, *id, field),
        Row::Cluster => match field {
            "cluster" => view.cluster.clone(),
            "controlport" | "rpc" => "0".to_owned(),
            "nodecount" => session.nodes.len().to_string(),
            "nodenames" => text::node_list(&session.nodes),
            "tres" => {
                let mut tres = Tres::new();
                tres.extend(session.cluster_tres.clone());
                limits::tres(&tres)
            }
            _ => association(view, ROOT_ASSOC, field, raw), // exhaustive-ok: matching &str column name; remaining fields delegate to association()
        },
        Row::Resource(r) => match field {
            "cluster" => view.cluster.clone(),
            "name" => r.name.clone(),
            "server" => r.server.clone().unwrap_or_default(),
            "servertype" => r.server_type.clone().unwrap_or_default(),
            "count" => r.count.to_string(),
            "percentallowed" => r.allowed.to_string(),
            "type" => r.kind.name().to_owned(),
            "description" => r.description.clone(),
            _ => String::new(), // exhaustive-ok: matching &str column name; unknown fields render empty
        },
        Row::Tres(name, position) => {
            let (kind, own) = name.split_once('/').unwrap_or((name, ""));
            match field {
                "type" => kind.to_owned(),
                "name" => own.to_owned(),
                "id" => tres_id(name, *position).to_string(),
                _ => String::new(), // exhaustive-ok: matching &str column name; unknown fields render empty
            }
        }
        Row::Problem {
            account,
            user,
            problem,
        } => match field {
            "cluster" if user.is_empty() => view.cluster.clone(),
            "account" => (*account).to_owned(),
            "user" => (*user).to_owned(),
            "problem" => (*problem).to_owned(),
            _ => String::new(), // exhaustive-ok: matching &str column name; unknown fields render empty
        },
    }
}

/// Writes a table as `sacctmgr`, `sreport` and `sshare` do.
pub(crate) fn table(
    headers: &[(&str, i32)],
    rows: &[Vec<String>],
    header: bool,
    parsable: Option<bool>,
) -> String {
    let mut out = String::new();
    let line = |out: &mut String, cells: &mut dyn Iterator<Item = (&str, i32)>| {
        if let Some(trailing) = parsable {
            let cells: Vec<&str> = cells.map(|(c, _)| c).collect();
            out.push_str(&cells.join("|"));
            if trailing {
                out.push('|');
            }
        } else {
            for (cell, width) in cells {
                let size = width.unsigned_abs() as usize;
                let shown = text::safe(cell);
                let count = shown.chars().count();
                if count > size && size > 0 {
                    out.extend(shown.chars().take(size - 1));
                    out.push('+');
                } else if width < 0 {
                    let _ = write!(out, "{shown:<size$}");
                } else {
                    let _ = write!(out, "{shown:>size$}");
                }
                out.push(' ');
            }
        }
        out.push('\n');
    };
    if header {
        line(&mut out, &mut headers.iter().copied());
        if parsable.is_none() {
            let dashes: Vec<String> = (headers.iter())
                .map(|(_, w)| "-".repeat(w.unsigned_abs() as usize))
                .collect();
            let widths = headers.iter().map(|(_, w)| *w);
            line(&mut out, &mut dashes.iter().map(String::as_str).zip(widths));
        }
    }
    for row in rows {
        let widths = headers.iter().map(|(_, w)| *w);
        line(&mut out, &mut row.iter().map(String::as_str).zip(widths));
    }
    out
}

/// `show` and `list`. Returns the exit status.
pub(super) fn run(session: &mut Session, subject: Subject, items: &[Item]) -> i32 {
    match subject {
        Subject::Other("configuration") => return run_configuration(session, items),
        Subject::Other("reservation") => return run_reservations(session, items),
        Subject::Account
        | Subject::Association
        | Subject::Cluster
        | Subject::Coordinator
        | Subject::Problem
        | Subject::Qos
        | Subject::Resource
        | Subject::Tres
        | Subject::User
        | Subject::Other(_) => {}
    }
    let with_assoc = session.associations && matches!(subject, Subject::Account | Subject::User);
    let shown = match read(subject, items, with_assoc) {
        Ok(shown) => shown,
        Err(why) => {
            eprintln!(" {why}");
            return 1;
        }
    };
    let coordinators = if shown.with_coord {
        ",coordinators"
    } else {
        ""
    };
    let default = match subject {
        Subject::Association => ASSOC.to_owned(),
        Subject::Account if shown.with_assoc => {
            format!("{ACCOUNT}{coordinators},{ACCOUNT_ASSOC}")
        }
        Subject::Account => format!("{ACCOUNT}{coordinators}"),
        Subject::User if shown.with_assoc => format!("{USER}{coordinators},{USER_ASSOC}"),
        Subject::User => format!("{USER}{coordinators}"),
        Subject::Qos => QOS.to_owned(),
        Subject::Cluster => CLUSTER.to_owned(),
        Subject::Resource => RESOURCE.to_owned(),
        Subject::Tres => TRES.to_owned(),
        Subject::Problem => PROBLEM.to_owned(),
        Subject::Coordinator => {
            eprintln!(
                "No valid entity in list command\nInput line must include \"Account\", \
                 \"Association\", \"Cluster\", \"Configuration\", \"Problem\", \"QOS\", \
                 \"Reservations\", \"Resource\", \"TRES\" or \"User\""
            );
            return 1;
        }
        Subject::Other(what) => {
            eprintln!("sacctmgr: error: purr keeps no {what}s");
            return 1;
        }
    };
    let listed: Result<Vec<Column>, String> = columns(shown.format.as_deref().unwrap_or(&default));
    let mut listed = match listed {
        Ok(listed) => listed,
        Err(why) => {
            eprintln!("{why}");
            return 1;
        }
    };
    // In a tree the account column is wide and left justified.
    if shown.tree {
        let sized = shown.format.as_deref().is_some_and(|f| f.contains('%'));
        for column in &mut listed {
            if column.field.name == "account" && !sized {
                column.width = -20;
            }
        }
    }
    let view = match Session::view() {
        Ok(view) => view,
        Err(status) => return status,
    };
    if subject == Subject::Cluster && !session.load_cluster() {
        return 1;
    }
    session.tree = shown.tree && !session.json;
    let lines: Vec<Vec<String>> = rows(&view, subject, &shown)
        .iter()
        .map(|row| {
            let each = listed.iter();
            each.map(|c| value(session, &view, row, c.field.name, shown.raw_qos))
                .collect()
        })
        .collect();
    if session.json {
        let Some(entity) = json_entity(subject) else {
            eprintln!("sacctmgr: error: --json is not supported for this entity");
            return 1;
        };
        let fields: Vec<&str> = listed.iter().map(|c| c.field.name).collect();
        let command = ["sacctmgr", "show", show_name(subject)];
        crate::emit(&format_json_rows(
            entity,
            &fields,
            &lines,
            &command,
            &view.cluster,
        ));
        return 0;
    }
    let headers: Vec<(&str, i32)> = listed.iter().map(|c| (c.field.header, c.width)).collect();
    crate::emit(&table(&headers, &lines, session.header, session.parsable));
    0
}

#[cfg(test)]
pub(super) fn render_for_test(
    session: &Session,
    view: &AccountsView,
    subject: Subject,
    items: &[Item],
    listed: &[Column],
) -> Result<Vec<Vec<String>>, String> {
    let shown = read(subject, items, false)?;
    Ok(rows(view, subject, &shown)
        .iter()
        .map(|row| {
            listed
                .iter()
                .map(|c| value(session, view, row, c.field.name, shown.raw_qos))
                .collect()
        })
        .collect())
}
