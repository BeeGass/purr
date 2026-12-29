//! `add`, `modify` and `delete`: what they ask for, what they report, and the question
//! before they are done.

use std::fmt::Write;

use purr_core::acct::op::{Entity, Filter, Op, Settings};
use purr_core::acct::{Line, Outcome, Shares};

use super::words::{Item, Key, Subject, key, names, setting};
use super::{Session, Verb};
use crate::limits;

/// The accounts, users and partitions that an `add` names besides its settings.
#[derive(Debug, Default)]
struct Added {
    names: Vec<String>,
    accounts: Vec<String>,
    partitions: Vec<String>,
    settings: Settings,
    clusters: Vec<String>,
}

/// Reads the words of `add`.
fn added(subject: Subject, items: &[Item]) -> Result<Added, String> {
    let mut out = Added::default();
    for item in items {
        if item.key.is_empty() {
            out.names.extend(names(&item.value));
            continue;
        }
        match key(&item.key)? {
            Key::Names => out.names.extend(names(&item.value)),
            Key::Clusters => out.clusters.extend(names(&item.value)),
            Key::Accounts if subject == Subject::Account => out.names.extend(names(&item.value)),
            Key::Accounts => out.accounts.extend(names(&item.value)),
            Key::Users if subject == Subject::User || subject == Subject::Coordinator => {
                out.names.extend(names(&item.value));
            }
            Key::Partitions => {
                let each = item.value.split(',').filter(|p| !p.is_empty());
                out.partitions.extend(each.map(str::to_owned));
            }
            Key::Users
            | Key::Parent
            | Key::Organization
            | Key::Description
            | Key::DefaultAccount
            | Key::DefaultQos
            | Key::AdminLevel
            | Key::NewName
            | Key::Flags
            | Key::Shares
            | Key::Priority
            | Key::Qos
            | Key::UsageFactor
            | Key::UsageThreshold
            | Key::LimitFactor
            | Key::GraceTime
            | Key::Preempt
            | Key::PreemptMode
            | Key::PreemptExemptTime
            | Key::RawUsage
            | Key::Count(_)
            | Key::Tres(_)
            | Key::One(..)
            | Key::Server
            | Key::ServerType
            | Key::ResourceCount
            | Key::Allowed
            | Key::Type
            | Key::Format => setting(&mut out.settings, &item.key, item)?,
        }
    }
    Ok(out)
}

/// What `where` and `set` say: the conditions and the changes.
fn modification(subject: Subject, items: &[Item]) -> Result<(Filter, Settings), String> {
    let mut filter = Filter::default();
    let mut settings = Settings::default();
    for item in items {
        if item.set {
            if item.key.is_empty() {
                return Err(format!("Unknown option: {}", item.value));
            }
            setting(&mut settings, &item.key, item)?;
            continue;
        }
        if item.key.is_empty() {
            filter.names.extend(names(&item.value));
            continue;
        }
        if condition(subject, &mut filter, item).is_err() {
            return Err(format!(
                "Unknown option: {}={}\n Use keyword 'where' to modify condition",
                item.key, item.value
            ));
        }
    }
    Ok((filter, settings))
}

/// Takes one condition of `where`.
pub(super) fn condition(subject: Subject, filter: &mut Filter, item: &Item) -> Result<(), String> {
    let given = || names(&item.value);
    match key(&item.key)? {
        Key::Names => filter.names.extend(given()),
        Key::Accounts if subject == Subject::Account => filter.names.extend(given()),
        Key::Accounts => filter.accounts.extend(given()),
        Key::Users if subject == Subject::User => filter.names.extend(given()),
        Key::Users => filter.users.extend(given()),
        Key::Clusters if subject == Subject::Cluster => filter.names.extend(given()),
        Key::Clusters => filter.clusters.extend(given()),
        Key::Partitions => {
            let each = item.value.split(',');
            filter.partitions.extend(each.map(str::to_owned));
        }
        Key::Parent => filter.parents.extend(given()),
        Key::Organization => filter.organizations.extend(given()),
        Key::Description => filter.descriptions.push(item.value.to_ascii_lowercase()),
        Key::DefaultAccount => filter.default_accounts.extend(given()),
        Key::AdminLevel => {
            let mut settings = Settings::default();
            setting(&mut settings, "adminlevel", item)?;
            filter.admin = settings.admin;
        }
        Key::Qos if subject == Subject::Qos => filter.names.extend(given()),
        Key::Server if subject == Subject::Resource => filter.servers.extend(given()),
        Key::ServerType if subject == Subject::Resource => filter.server_types.extend(given()),
        Key::Type if subject == Subject::Resource => {
            let mut settings = Settings::default();
            setting(&mut settings, "type", item)?;
            filter.resource_type = settings.resource_type;
        }
        Key::Qos
        | Key::DefaultQos
        | Key::NewName
        | Key::Flags
        | Key::Shares
        | Key::Priority
        | Key::UsageFactor
        | Key::UsageThreshold
        | Key::LimitFactor
        | Key::GraceTime
        | Key::Preempt
        | Key::PreemptMode
        | Key::PreemptExemptTime
        | Key::RawUsage
        | Key::Count(_)
        | Key::Tres(_)
        | Key::One(..)
        | Key::Server
        | Key::ServerType
        | Key::ResourceCount
        | Key::Allowed
        | Key::Type
        | Key::Format => return Err(format!("Unknown condition: {}={}", item.key, item.value)),
    }
    Ok(())
}

fn entity(subject: Subject) -> Option<Entity> {
    Some(match subject {
        Subject::Account => Entity::Account,
        Subject::User => Entity::User,
        Subject::Qos => Entity::Qos,
        Subject::Cluster => Entity::Cluster,
        Subject::Coordinator => Entity::Coordinator,
        Subject::Resource => Entity::Resource,
        Subject::Association | Subject::Problem | Subject::Tres | Subject::Other(_) => return None,
    })
}

/// Returns the single cluster name explicitly requested by `add resource ... cluster=NAME`.
pub(super) fn add_resource_cluster(verb: Verb, subject: Subject, items: &[Item]) -> Option<String> {
    if verb != Verb::Add || subject != Subject::Resource {
        return None;
    }
    added(subject, items)
        .ok()
        .filter(|add| add.clusters.len() == 1)
        .and_then(|add| add.clusters.into_iter().next())
}

/// What a command asks for.
pub(super) fn operation(verb: Verb, subject: Subject, items: &[Item]) -> Result<Op, String> {
    let unsupported = || "That cannot be added, changed or deleted".to_owned();
    if matches!(verb, Verb::Modify | Verb::Delete)
        && items.iter().any(|item| {
            (verb == Verb::Delete || !item.set) && item.value.contains(['*', '?', '[', ']'])
        })
    {
        return Err("accounting changes require literal conditions".into());
    }
    Ok(match verb {
        Verb::Add => {
            let add = added(subject, items)?;
            let Added {
                names,
                accounts,
                partitions,
                settings,
                clusters,
            } = add;
            match subject {
                Subject::Account => Op::AddAccounts { names, settings },
                Subject::User => Op::AddUsers {
                    names,
                    accounts,
                    partitions,
                    settings,
                },
                Subject::Qos => Op::AddQos { names, settings },
                Subject::Cluster => {
                    let name = names.into_iter().chain(clusters).next();
                    Op::AddCluster(name.ok_or("Need name of cluster to add.")?)
                }
                Subject::Coordinator => Op::AddCoordinators {
                    accounts,
                    users: names,
                },
                Subject::Resource => {
                    if clusters.len() > 1 {
                        return Err("purr keeps the resources of its own cluster only".to_owned());
                    }
                    Op::AddResources { names, settings }
                }
                Subject::Association | Subject::Problem | Subject::Tres | Subject::Other(_) => {
                    return Err(unsupported());
                }
            }
        }
        Verb::Modify => {
            let (filter, settings) = modification(subject, items)?;
            Op::Modify {
                entity: entity(subject).ok_or_else(unsupported)?,
                filter,
                settings: Box::new(settings),
            }
        }
        Verb::Delete => {
            let mut filter = Filter::default();
            for item in items {
                if item.key.is_empty() {
                    filter.names.extend(names(&item.value));
                } else {
                    condition(subject, &mut filter, item)?;
                }
            }
            Op::Remove {
                entity: entity(subject).ok_or_else(unsupported)?,
                filter,
            }
        }
        _ => return Err(unsupported()),
    })
}

/// The lines of associations, as `add` and `modify` write them.
fn associations(out: &mut String, cluster: &str, lines: &[Line]) {
    for line in lines {
        let _ = write!(out, "  C = {cluster:<10} A = {:<20}", line.account);
        if !line.user.is_empty() {
            let _ = write!(out, " U = {:<9}", line.user);
            if !line.partition.is_empty() {
                let _ = write!(out, " P = {}", line.partition);
            }
        } else if !line.parent.is_empty() {
            let _ = write!(out, " of {}", line.parent);
        }
        out.push('\n');
    }
}

fn section(out: &mut String, heading: &str, names: &[String]) {
    if !names.is_empty() {
        out.push_str(heading);
        out.push('\n');
        for name in names {
            let _ = writeln!(out, "  {name}");
        }
    }
}

/// The settings of an association that `add` writes back.
fn association_settings(s: &Settings) -> Vec<(&'static str, String)> {
    use purr_core::acct::{Amount, Count};
    let mut out = Vec::new();
    if let Some(shares) = s.shares.flatten() {
        let shares = match shares {
            Shares::Parent => "parent".to_owned(),
            Shares::Count(n) => n.to_string(),
        };
        out.push(("Fairshare", shares));
    }
    let amount = |kind: Amount| {
        let chosen = s.tres.iter().filter(|t| t.0 == kind);
        let map: purr_core::acct::Tres = chosen.filter_map(|t| Some((t.1.clone(), t.3?))).collect();
        (!map.is_empty()).then(|| limits::tres(&map))
    };
    let count = |kind: Count| s.counts.iter().rev().find(|c| c.0 == kind)?.1;
    let mut push = |name, value: Option<String>| {
        if let Some(value) = value {
            out.push((name, value));
        }
    };
    let number = |kind| count(kind).map(|n| n.to_string());
    push("GrpJobs", number(Count::GrpJobs));
    push("GrpJobsAccrue", number(Count::GrpJobsAccrue));
    push("GrpSubmitJobs", number(Count::GrpSubmit));
    push("GrpTRES", amount(Amount::GrpTres));
    push("GrpTRESMins", amount(Amount::GrpTresMins));
    push("GrpTRESRunMins", amount(Amount::GrpTresRunMins));
    push("GrpWall", count(Count::GrpWall).map(limits::wall));
    push("MaxJobs", number(Count::MaxJobs));
    push("MaxJobsAccrue", number(Count::MaxJobsAccrue));
    push("MaxSubmitJobs", number(Count::MaxSubmit));
    push("MaxTRES", amount(Amount::MaxTresPj));
    push("MaxTRESPerNode", amount(Amount::MaxTresPn));
    push("MaxTRESMins", amount(Amount::MaxTresMinsPj));
    push("MaxWall", count(Count::MaxWall).map(limits::wall));
    push("Priority", s.priority.flatten().map(|p| p.to_string()));
    let list = |listed: &[(purr_core::acct::op::ListOp, Vec<String>)]| {
        let all: Vec<&str> = listed
            .iter()
            .flat_map(|(_, l)| l)
            .map(String::as_str)
            .collect();
        (!all.is_empty()).then(|| all.join(","))
    };
    push("QOS", list(&s.qos));
    push("DefQOS", s.default_qos.clone().flatten());
    push("Parent", s.parent.clone());
    out
}

/// The settings of a QOS that `add` writes back, padded as Slurm pads them.
fn qos_settings(out: &mut String, s: &Settings, names: &[String]) {
    use purr_core::acct::{Amount, Count, QosFlags};
    let description = s.description.clone().or_else(|| names.last().cloned());
    let _ = writeln!(
        out,
        "  Description    = {}",
        description.unwrap_or_default()
    );
    let mut line = |name: &str, value: Option<String>| {
        if let Some(value) = value {
            let _ = writeln!(out, "  {name:<24} = {value}");
        }
    };
    let flags = s.flags.iter().fold(0, |mask, (_, bits)| mask | bits);
    let flags: Vec<&str> = (QosFlags::NAMED.iter())
        .filter(|(f, _)| flags & f.0 != 0)
        .map(|(_, n)| *n)
        .collect();
    line("Flags", (!flags.is_empty()).then(|| flags.join(",")));
    line("GraceTime", s.grace_secs.flatten().map(|g| g.to_string()));
    let count = |kind: Count| s.counts.iter().rev().find(|c| c.0 == kind)?.1;
    let number = |kind| count(kind).map(|n| n.to_string());
    let amount = |kind: Amount| {
        let chosen = s.tres.iter().filter(|t| t.0 == kind);
        let map: purr_core::acct::Tres = chosen.filter_map(|t| Some((t.1.clone(), t.3?))).collect();
        (!map.is_empty()).then(|| limits::tres(&map))
    };
    line("GrpJobs", number(Count::GrpJobs));
    line("GrpSubmitJobs", number(Count::GrpSubmit));
    line("GrpTRES", amount(Amount::GrpTres));
    line("GrpTRESMins", amount(Amount::GrpTresMins));
    line("GrpTRESRunMins", amount(Amount::GrpTresRunMins));
    line("GrpWall", count(Count::GrpWall).map(limits::wall));
    line("MaxJobsPerAccount", number(Count::MaxJobsPa));
    line("MaxJobsPerUser", number(Count::MaxJobsPu));
    line("MaxSubmitJobsPerAccount", number(Count::MaxSubmitPa));
    line("MaxSubmitJobsPerUser", number(Count::MaxSubmitPu));
    line("MaxTRESPerJob", amount(Amount::MaxTresPj));
    line("MaxTRESPerNode", amount(Amount::MaxTresPn));
    line("MaxTRESPerAccount", amount(Amount::MaxTresPa));
    line("MaxTRESPerUser", amount(Amount::MaxTresPu));
    line("MaxTRESMinsPerJob", amount(Amount::MaxTresMinsPj));
    line("MinTRESPerJob", amount(Amount::MinTresPj));
    line("MaxWall", count(Count::MaxWall).map(limits::wall));
    let preempt: Vec<&str> = s
        .preempt
        .iter()
        .flat_map(|(_, l)| l)
        .map(String::as_str)
        .collect();
    line("Preempt", (!preempt.is_empty()).then(|| preempt.join(",")));
    let mode = s
        .preempt_mode
        .flatten()
        .map(|m| crate::sacctmgr::preempt_mode(m).to_ascii_uppercase());
    line("PreemptMode", mode);
    let exempt = s.preempt_exempt_secs.flatten();
    line(
        "PreemptExemptTime",
        exempt.map(|secs| limits::wall(u64::from(secs) / 60)),
    );
    line("Priority", s.priority.flatten().map(|p| p.to_string()));
    let factor = |f: Option<Option<u64>>| f.flatten().map(|f| limits::decimal(f, 4));
    line("UsageFactor", factor(s.usage_factor));
    line("UsageThreshold", factor(s.usage_threshold));
    line("LimitFactor", factor(s.limit_factor));
}

/// What `add` did, as it writes it.
fn added_report(cluster: &str, op: &Op, outcome: &Outcome) -> String {
    let mut out = String::new();
    match op {
        Op::AddAccounts { settings, .. } => {
            section(&mut out, " Adding Account(s)", &outcome.names);
            if !outcome.names.is_empty() {
                out.push_str(" Settings\n");
                let described = settings.description.clone();
                let described = described.unwrap_or_else(|| "Account Name".to_owned());
                let organization = settings.organization.clone();
                let organization = organization.unwrap_or_else(|| "Parent/Account Name".to_owned());
                let _ = writeln!(out, "  Description     = {described}");
                let _ = writeln!(out, "  Organization    = {organization}");
            }
            if !outcome.assocs.is_empty() {
                out.push_str(" Associations =\n");
                associations(&mut out, cluster, &outcome.assocs);
                let given = association_settings(settings);
                if !given.is_empty() {
                    out.push_str(" Settings\n");
                    for (name, value) in given {
                        let _ = writeln!(out, "  {name:<13} = {value}");
                    }
                }
            }
        }
        Op::AddUsers { settings, .. } => {
            section(&mut out, " Adding User(s)", &outcome.names);
            if !outcome.names.is_empty() {
                out.push_str(" Settings\n");
                if let Some(account) = &settings.default_account {
                    let _ = writeln!(out, "  Default Account = {account}");
                }
                if let Some(admin) = settings.admin {
                    let _ = writeln!(out, "  Admin Level     = {admin:?}");
                }
            }
            if !outcome.assocs.is_empty() {
                out.push_str(" Associations =\n");
                associations(&mut out, cluster, &outcome.assocs);
                let given = association_settings(settings);
                let given: Vec<_> = given.iter().filter(|(n, _)| *n != "Parent").collect();
                if !given.is_empty() {
                    out.push_str(" Non Default Settings\n");
                    for (name, value) in given {
                        let _ = writeln!(out, "  {name:<13} = {value}");
                    }
                }
            }
        }
        Op::AddQos { names, settings } => {
            section(&mut out, " Adding QOS(s)", &outcome.names);
            if !outcome.names.is_empty() {
                out.push_str(" Settings\n");
                qos_settings(&mut out, settings, names);
            }
        }
        Op::AddCluster(name) => {
            let _ = writeln!(out, " Adding Cluster(s)\n  Name           = {name}");
        }
        Op::AddCoordinators { accounts, users } if !outcome.names.is_empty() => {
            section(&mut out, " Adding Coordinator User(s)", users);
            section(&mut out, " To Account(s) and all sub-accounts", accounts);
        }
        Op::AddResources { settings, .. } => {
            section(&mut out, " Adding Resource(s)", &outcome.names);
            if !outcome.names.is_empty() {
                out.push_str(" Settings\n");
                if let Some(server) = &settings.server {
                    let _ = writeln!(out, "  Server          = {server}");
                }
                if let Some(server_type) = &settings.server_type {
                    let _ = writeln!(out, "  ServerType      = {server_type}");
                }
                if let Some(description) = &settings.description {
                    let _ = writeln!(out, "  Description     = {description}");
                }
                let count = settings.count.flatten().unwrap_or(0);
                let allowed = settings.allowed.flatten().unwrap_or(100);
                let _ = writeln!(out, "  Count           = {count}");
                let _ = writeln!(out, "  PercentAllowed  = {allowed}");
            }
        }
        _ => {}
    }
    out
}

/// What `modify` did.
fn modified_report(cluster: &str, op: &Op, outcome: &Outcome) -> String {
    let Op::Modify {
        entity, settings, ..
    } = op
    else {
        return String::new();
    };
    let mut out = String::new();
    let about_record = match entity {
        Entity::Account => {
            settings.description.is_some()
                || settings.organization.is_some()
                || settings.users_are_coords.is_some()
        }
        Entity::User => {
            settings.default_account.is_some()
                || settings.admin.is_some()
                || settings.new_name.is_some()
        }
        Entity::Qos | Entity::Cluster | Entity::Coordinator | Entity::Resource => false,
    };
    match entity {
        Entity::Qos => {
            out.push_str(" Modified qos...\n");
            for name in &outcome.names {
                let _ = writeln!(out, "  {name}");
            }
        }
        Entity::Resource => {
            out.push_str(" Modified resources...\n");
            for name in &outcome.names {
                let _ = writeln!(out, "  {name}");
            }
        }
        Entity::Cluster => {
            out.push_str(" Setting\n  Default Limits:\n");
            for (name, value) in association_settings(settings) {
                let _ = writeln!(out, "  {name:<13} = {value}");
            }
            out.push_str(" Modified cluster defaults for associations...\n");
            associations(&mut out, cluster, &outcome.assocs);
        }
        Entity::Account | Entity::User | Entity::Coordinator => {
            let (records, lines) = match entity {
                Entity::Account => (" Modified accounts...", " Modified account associations..."),
                Entity::User
                | Entity::Qos
                | Entity::Cluster
                | Entity::Coordinator
                | Entity::Resource => (" Modified users...", " Modified user associations..."),
            };
            if about_record {
                section(&mut out, records, &outcome.names);
            }
            if !outcome.assocs.is_empty() || !about_record {
                out.push_str(lines);
                out.push('\n');
                associations(&mut out, cluster, &outcome.assocs);
            }
        }
    }
    if outcome.names.is_empty() && outcome.assocs.is_empty() {
        out.push_str("  Nothing modified\n");
    }
    out
}

/// What `delete` did.
fn removed_report(cluster: &str, op: &Op, outcome: &Outcome) -> String {
    let Op::Remove { entity, filter } = op else {
        return String::new();
    };
    let mut out = String::new();
    match entity {
        Entity::Account => section(&mut out, " Deleting accounts...", &outcome.names),
        Entity::Qos => section(&mut out, " Deleting QOS(s)...", &outcome.names),
        Entity::Cluster => section(&mut out, " Deleting clusters...", &outcome.names),
        Entity::User if filter.accounts.is_empty() && filter.partitions.is_empty() => {
            section(&mut out, " Deleting users...", &outcome.names);
        }
        Entity::User => {
            if !outcome.assocs.is_empty() {
                out.push_str(" Deleting user associations...\n");
                for line in &outcome.assocs {
                    let _ = write!(
                        out,
                        "  C = {cluster:<10} A = {:<10} U = {:<9}",
                        line.account, line.user
                    );
                    if !line.partition.is_empty() {
                        let _ = write!(out, " P = {}", line.partition);
                    }
                    out.push('\n');
                }
                section(
                    &mut out,
                    " Deleting users (No Associations)...",
                    &outcome.orphans,
                );
            }
        }
        Entity::Coordinator => {
            let users: Vec<String> = filter.names.iter().chain(&filter.users).cloned().collect();
            let accounts: Vec<String> = filter.accounts.clone();
            if users.is_empty() {
                section(&mut out, " Removing all users from Accounts", &accounts);
            } else {
                section(&mut out, " Removing Coordinators with user name", &users);
                section(&mut out, " From Account(s)", &accounts);
            }
            if outcome.assocs.is_empty() {
                out.push_str(" Nothing removed\n");
            } else {
                out.push_str(" Removed Coordinators (sub accounts not listed)...\n");
                for line in &outcome.assocs {
                    let _ = writeln!(out, "  U = {:<9} A = {:<10}", line.user, line.account);
                }
            }
        }
        Entity::Resource => section(&mut out, " Deleting resource(s)...", &outcome.names),
    }
    let nothing = outcome.names.is_empty() && outcome.assocs.is_empty();
    if nothing && *entity != Entity::Coordinator {
        let gap = if *entity == Entity::Qos { "  " } else { " " };
        let _ = writeln!(out, "{gap}Nothing deleted");
    }
    out
}

/// What Slurm puts in front of a refusal.
pub(super) fn refused(why: &str) -> String {
    let starts = |s: &str| why.starts_with(s);
    if starts("You can not remove the default account") || starts("Job(s) active") {
        format!(" Error with request: {why}\n Changes Discarded\n")
    } else if starts("QOS Preemption") {
        format!(" Error with request: {why}\n")
    } else if starts("Associations listed below") {
        format!(" {why}\n Changes Discarded\n There was a problem with your 'where' options.\n")
    } else if starts("You gave a bad qos") {
        format!("sacctmgr: error: {why}\n")
    } else if starts("no TRES known") {
        format!("sacctmgr: error: slurmdb_format_tres_str: {why}\n")
    } else if starts("No parent account") {
        format!(" error: {why}\n")
    } else {
        format!(" {why}\n")
    }
}

/// Does what `add`, `modify` or `delete` asked for, after a question unless `-i` was given.
/// Returns the exit status.
pub(super) fn run(session: &mut Session, op: &Op, expected_cluster: Option<&str>) -> i32 {
    if session.readonly {
        eprintln!("sacctmgr: error: Can't change anything with --readonly");
        return 1;
    }
    if let Some(target) = expected_cluster {
        let cluster = match Session::config() {
            Ok(cfg) => cfg.name,
            Err(status) => return status,
        };
        if target != cluster {
            eprintln!(" purr keeps the resources of its own cluster only, and this is {cluster}");
            return 1;
        }
    }
    if let Op::Modify { filter, .. } = op
        && filter.is_empty()
        && !session.immediate
        && !session.confirmed_without_where()
    {
        crate::emit(" Changes Discarded\n");
        return 0;
    }
    let (cluster, outcome) = match Session::account(op, session.immediate) {
        Ok(Ok(done)) => done,
        Ok(Err(why)) => {
            eprint!("{}", refused(&why));
            return 1;
        }
        Err(status) => return status,
    };
    for note in &outcome.notes {
        crate::emit(&format!(" {note}\n"));
    }
    let nothing = outcome.is_empty();
    let report = match op {
        Op::Modify { .. } => modified_report(&cluster, op, &outcome),
        Op::Remove { .. } => removed_report(&cluster, op, &outcome),
        Op::AddCluster(_) if !outcome.notes.is_empty() => String::new(),
        _ if nothing => {
            if outcome.notes.is_empty() {
                " Nothing new added.\n".to_owned()
            } else if outcome.notes.iter().any(|n| n.starts_with("No account")) {
                "Nothing added.\nMake sure the accounts requested here have been added to the \
                 system/cluster. (sacctmgr add account...)\n"
                    .to_owned()
            } else {
                String::new()
            }
        }
        Op::AddAccounts { .. }
        | Op::AddUsers { .. }
        | Op::AddQos { .. }
        | Op::AddCluster(_)
        | Op::AddCoordinators { .. }
        | Op::Load { .. }
        | Op::AddResources { .. } => added_report(&cluster, op, &outcome),
    };
    crate::emit(&report);
    if nothing {
        return 1;
    }
    if session.immediate {
        return 0;
    }
    if !session.confirmed() {
        crate::emit(" Changes Discarded\n");
        return 0;
    }
    match Session::account(op, true) {
        Ok(Ok(_)) => 0,
        Ok(Err(why)) => {
            eprint!("{}", refused(&why));
            1
        }
        Err(status) => status,
    }
}

/// What `load` did: what was added or changed.
fn loaded_report(cluster: &str, outcome: &Outcome) -> String {
    let mut out = String::new();
    section(&mut out, " Added or changed", &outcome.names);
    if !outcome.assocs.is_empty() {
        out.push_str(" Associations =\n");
        associations(&mut out, cluster, &outcome.assocs);
    }
    out
}

/// `load`, after the file has been read. Returns the exit status.
pub(super) fn run_load(session: &mut Session, op: &Op) -> i32 {
    if session.readonly {
        eprintln!("sacctmgr: error: Can't change anything with --readonly");
        return 1;
    }
    let (cluster, outcome) = match Session::account(op, session.immediate) {
        Ok(Ok(done)) => done,
        Ok(Err(why)) => {
            eprint!("{}", refused(&why));
            return 1;
        }
        Err(status) => return status,
    };
    for note in &outcome.notes {
        crate::emit(&format!(" {note}\n"));
    }
    if outcome.is_empty() {
        crate::emit(" Nothing new added.\n");
        return 0;
    }
    crate::emit(&loaded_report(&cluster, &outcome));
    if session.immediate {
        return 0;
    }
    if !session.confirmed() {
        crate::emit(" Changes Discarded\n");
        return 0;
    }
    match Session::account(op, true) {
        Ok(Ok(_)) => 0,
        Ok(Err(why)) => {
            eprint!("{}", refused(&why));
            1
        }
        Err(status) => status,
    }
}
