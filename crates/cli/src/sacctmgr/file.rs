//! `dump` and `load`: the flat file of a cluster's accounts, in Slurm's format, so that the
//! accounts of a Slurm cluster can be carried over.

use std::collections::BTreeSet;
use std::fmt::Write;

use purr_core::acct::op::{Entity, Filter, ListOp, Op, Settings};
use purr_core::acct::{
    Accounts, Admin, Amount, Count, Limits, NORMAL, PreemptMode, Qos, QosFlags, ROOT, ROOT_ASSOC,
    Shares,
};
use purr_core::view::accounting::AccountsView;

use super::words::{Item, setting};
use super::{Session, preempt_mode};
use crate::limits;

/// The number that stands for `Fairshare=parent`.
const PARENT_SHARES: u32 = 2_147_483_647;

const HEADER: &str = "\
# The accounts of a cluster, as `sacctmgr load` reads them: QOS lines first, then
# `Cluster`, which sets the root account, then for each account a `Parent` line followed
# by the users and accounts below it. Every `:key=value` after the name is optional.
";

/// `:Key=value` for each limit, in the order a dump writes them.
fn limit_fields(out: &mut String, l: &Limits, qos: bool) {
    let mut amount = |name: &str, kind: Amount| {
        if let Some(map) = l.tres.get(&kind) {
            let _ = write!(out, ":{name}={}", limits::tres(map));
        }
    };
    amount("GrpTRESMins", Amount::GrpTresMins);
    amount("GrpTRESRunMins", Amount::GrpTresRunMins);
    amount("GrpTRES", Amount::GrpTres);
    amount("MaxTRESMinsPerJob", Amount::MaxTresMinsPj);
    amount("MaxTRESPerJob", Amount::MaxTresPj);
    amount("MaxTRESPerNode", Amount::MaxTresPn);
    if qos {
        amount("MaxTRESPerAccount", Amount::MaxTresPa);
        amount("MaxTRESPerUser", Amount::MaxTresPu);
        amount("MaxTRESRunMinsPerAccount", Amount::MaxTresRunMinsPa);
        amount("MaxTRESRunMinsPerUser", Amount::MaxTresRunMinsPu);
        amount("MinTRESPerJob", Amount::MinTresPj);
    }
    let mut count = |name: &str, kind: Count| {
        if let Some(n) = l.count(kind) {
            let _ = write!(out, ":{name}={n}");
        }
    };
    count("GrpJobs", Count::GrpJobs);
    count("GrpJobsAccrue", Count::GrpJobsAccrue);
    count("GrpSubmitJobs", Count::GrpSubmit);
    count("GrpWall", Count::GrpWall);
    count("MaxJobs", Count::MaxJobs);
    count("MaxJobsAccrue", Count::MaxJobsAccrue);
    count("MaxSubmitJobs", Count::MaxSubmit);
    if qos {
        count("MaxJobsPA", Count::MaxJobsPa);
        count("MaxJobsPU", Count::MaxJobsPu);
        count("MaxJobsAccruePA", Count::MaxJobsAccruePa);
        count("MaxJobsAccruePU", Count::MaxJobsAccruePu);
        count("MaxSubmitJobsPA", Count::MaxSubmitPa);
        count("MaxSubmitJobsPU", Count::MaxSubmitPu);
        count("MinPrioThreshold", Count::MinPrioThreshold);
    }
    count("MaxWallDurationPerJob", Count::MaxWall);
}

fn qos_line(out: &mut String, q: &Qos) {
    let _ = write!(out, "QOS - '{}':Description='{}'", q.name, q.description);
    let flags: Vec<&str> = (QosFlags::NAMED.iter())
        .filter(|(f, _)| q.flags.has(*f))
        .map(|(_, n)| *n)
        .collect();
    if !flags.is_empty() {
        let _ = write!(out, ":Flags='{}'", flags.join(","));
    }
    if q.grace_secs > 0 {
        let _ = write!(out, ":GraceTime={}", q.grace_secs);
    }
    limit_fields(out, &q.limits, true);
    if let Some(f) = q.limit_factor {
        let _ = write!(out, ":LimitFactor={}", limits::decimal(f, 6));
    }
    if !q.preempt.is_empty() {
        let all: Vec<&str> = q.preempt.iter().map(String::as_str).collect();
        let _ = write!(out, ":Preempt='{}'", all.join(","));
    }
    if q.preempt_mode != PreemptMode::default() {
        let _ = write!(out, ":PreemptMode='{}'", preempt_mode(q.preempt_mode));
    }
    if let Some(secs) = q.preempt_exempt_secs {
        // Written in minutes, as `sacctmgr` reads times.
        let _ = write!(out, ":PreemptExemptTime={}", secs / 60);
    }
    if q.priority > 0 {
        let _ = write!(out, ":Priority={}", q.priority);
    }
    if q.usage_factor != purr_core::acct::ONE {
        let _ = write!(out, ":UsageFactor={}", limits::decimal(q.usage_factor, 6));
    }
    if let Some(t) = q.usage_threshold {
        let _ = write!(out, ":UsageThreshold={}", limits::decimal(t, 6));
    }
    out.push('\n');
}

/// What an association line says after the name.
fn assoc_fields(out: &mut String, db: &Accounts, id: u32) {
    let Some(a) = db.assoc(id) else {
        return;
    };
    if let Some(default) = &a.default_qos {
        let _ = write!(out, ":DefaultQOS='{default}'");
    }
    let shares = match a.shares {
        Shares::Count(n) => n,
        Shares::Parent => PARENT_SHARES,
    };
    let _ = write!(out, ":Fairshare={shares}");
    limit_fields(out, &a.limits, false);
    if let Some(priority) = a.priority {
        let _ = write!(out, ":Priority={priority}");
    }
    let normal = id == ROOT_ASSOC && a.qos == [NORMAL];
    if !a.qos.is_empty() && !normal || id == ROOT_ASSOC && a.qos.is_empty() {
        let _ = write!(out, ":QOS='{}'", a.qos.join(","));
    }
}

/// The text of `sacctmgr dump`.
pub(super) fn dump(view: &AccountsView) -> String {
    let db = &view.accounts;
    let mut out = HEADER.to_owned();
    let mut fresh = Qos::new(NORMAL);
    "Normal QOS default".clone_into(&mut fresh.description);
    for (_, q) in db.all_qos() {
        if q.name != NORMAL || *q != fresh {
            qos_line(&mut out, q);
        }
    }
    let _ = write!(out, "Cluster - '{}'", view.cluster);
    assoc_fields(&mut out, db, ROOT_ASSOC);
    out.push('\n');
    // Each account that has something below it, the accounts above before their own.
    let mut parents = vec![ROOT_ASSOC];
    let mut done = BTreeSet::new();
    while let Some(parent) = parents.pop() {
        if !done.insert(parent) {
            continue;
        }
        let Some(account) = db.assoc(parent).map(|a| a.account.clone()) else {
            continue;
        };
        let mut users = Vec::new();
        let mut accounts = Vec::new();
        for child in db.below(parent) {
            match db.assoc(child) {
                Some(a) if a.user.is_some() => users.push((a.user.clone(), &a.partition, child)),
                Some(a) => accounts.push((a.account.clone(), child)),
                None => {}
            }
        }
        if users.is_empty() && accounts.is_empty() {
            continue;
        }
        users.sort();
        accounts.sort();
        let _ = writeln!(out, "Parent - '{account}'");
        for (user, partition, id) in users {
            let user = user.unwrap_or_default();
            let _ = write!(out, "User - '{user}'");
            if let Some(partition) = partition {
                let _ = write!(out, ":Partition='{partition}'");
            }
            if let Some(record) = db.user(&user) {
                if let Some(default) = &record.default_account {
                    let _ = write!(out, ":DefaultAccount='{default}'");
                }
                if record.admin != Admin::None {
                    let _ = write!(out, ":AdminLevel='{:?}'", record.admin);
                }
            }
            let coordinated: Vec<&str> = (db.accounts())
                .filter(|(_, a)| a.coordinators.contains(&user))
                .map(|(n, _)| n)
                .collect();
            if !coordinated.is_empty() {
                let _ = write!(out, ":Coordinator='{}'", coordinated.join(","));
            }
            assoc_fields(&mut out, db, id);
            out.push('\n');
        }
        for (name, id) in &accounts {
            let _ = write!(out, "Account - '{name}'");
            if let Some(record) = db.account(name) {
                let _ = write!(
                    out,
                    ":Description='{}':Organization='{}'",
                    record.description, record.organization
                );
                if record.users_are_coords {
                    out.push_str(":Flags='UsersAreCoords'");
                }
            }
            assoc_fields(&mut out, db, *id);
            out.push('\n');
        }
        parents.extend(accounts.into_iter().rev().map(|(_, id)| id));
    }
    out
}

/// The parts of one line, split at colons outside quotes.
fn parts(line: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let (mut quote, mut from) = (None, 0);
    for (at, c) in line.char_indices() {
        match quote {
            Some(q) if c == q => quote = None,
            None if c == '\'' || c == '"' => quote = Some(c),
            None if c == ':' => {
                out.push(&line[from..at]);
                from = at + 1;
            }
            _ => {}
        }
    }
    out.push(&line[from..]);
    out
}

fn bare(value: &str) -> &str {
    let value = value.trim();
    let quote = |q| value.strip_prefix(q).and_then(|v| v.strip_suffix(q));
    quote('\'').or_else(|| quote('"')).unwrap_or(value)
}

/// What one line of a file sets, and what is named besides.
#[derive(Debug, Default)]
struct Line {
    settings: Settings,
    partition: Option<String>,
    coordinates: Vec<String>,
}

fn line_settings(fields: &[&str]) -> Result<Line, String> {
    let mut line = Line::default();
    for field in fields {
        let Some((key, value)) = field.split_once('=') else {
            return Err(format!("Bad field '{field}'"));
        };
        let key = key.trim().to_ascii_lowercase();
        let value = bare(value).to_owned();
        match key.as_str() {
            "partition" => line.partition = Some(value),
            "coordinator" => line.coordinates = super::words::names(&value),
            "qos" => {
                // `+name` and `-name` add to and take from what comes from above.
                let (add, rest): (Vec<_>, Vec<_>) = super::words::names(&value)
                    .into_iter()
                    .partition(|n| n.starts_with('+'));
                let (remove, set): (Vec<_>, Vec<_>) =
                    rest.into_iter().partition(|n| n.starts_with('-'));
                let strip = |list: Vec<String>| -> Vec<String> {
                    list.iter().map(|n| n[1..].to_owned()).collect()
                };
                if !set.is_empty() || add.is_empty() && remove.is_empty() {
                    line.settings.qos.push((ListOp::Set, set));
                }
                if !add.is_empty() {
                    line.settings.qos.push((ListOp::Add, strip(add)));
                }
                if !remove.is_empty() {
                    line.settings.qos.push((ListOp::Remove, strip(remove)));
                }
            }
            _ => {
                let item = Item {
                    key: key.clone(),
                    op: ListOp::Set,
                    value,
                    set: true,
                };
                setting(&mut line.settings, &key, &item)?;
            }
        }
    }
    Ok(line)
}

/// What a file asks for: one operation for each line, and then the coordinators.
pub(super) fn read(text: &str, cluster: &str, db: &Accounts, clean: bool) -> Result<Op, String> {
    let mut ops = Vec::new();
    let mut coordinators = Vec::new();
    let mut parent: Option<String> = None;
    let mut seen_cluster = false;
    let mut accounts = BTreeSet::from([ROOT.to_owned()]);
    for (number, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let at = number + 1;
        let fields = parts(line);
        let head = fields.first().copied().unwrap_or_default();
        let Some((kind, name)) = head.split_once('-') else {
            return Err(format!(" line({at}) is not a line of a dump: {line}"));
        };
        let name = bare(name).to_ascii_lowercase();
        let rest = fields.get(1..).unwrap_or_default();
        let given = line_settings(rest).map_err(|why| format!(" line({at}) {why}"))?;
        match kind.trim().to_ascii_lowercase().as_str() {
            "qos" if seen_cluster => {
                return Err(
                    " You need to specify all QOS before the 'Cluster - $NAME' in your file"
                        .to_owned(),
                );
            }
            "qos" => ops.push(Op::AddQos {
                names: vec![name],
                settings: given.settings,
            }),
            "cluster" => {
                if name != cluster {
                    return Err(format!(
                        " This file is of cluster {name}, and purr keeps the accounts of \
                         {cluster} only: add cluster={cluster} to take them for this one"
                    ));
                }
                seen_cluster = true;
                if given.settings != Settings::default() {
                    ops.push(Op::Modify {
                        entity: Entity::Cluster,
                        filter: Filter::default(),
                        settings: Box::new(given.settings),
                    });
                }
            }
            _ if !seen_cluster => {
                return Err(
                    " You need to specify a cluster name first with 'Cluster - $NAME' in your \
                     file"
                        .to_owned(),
                );
            }
            "parent" => {
                let known = accounts.contains(&name) || !clean && db.account(&name).is_some();
                if !known {
                    return Err(format!(
                        " line({at}) You need to add this parent ({name}) as a child before you \
                         can add children to it."
                    ));
                }
                parent = Some(name);
            }
            "account" => {
                let mut settings = given.settings;
                settings.parent = parent.clone().or_else(|| Some(ROOT.to_owned()));
                accounts.insert(name.clone());
                ops.push(Op::AddAccounts {
                    names: vec![name],
                    settings,
                });
            }
            "user" => {
                let into = parent.clone().unwrap_or_else(|| ROOT.to_owned());
                if !given.coordinates.is_empty() {
                    coordinators.push(Op::AddCoordinators {
                        accounts: given.coordinates,
                        users: vec![name.clone()],
                    });
                }
                ops.push(Op::AddUsers {
                    names: vec![name],
                    accounts: vec![into],
                    partitions: given.partition.into_iter().collect(),
                    settings: given.settings,
                });
            }
            other => return Err(format!(" line({at}) Unknown kind of line: {other}")),
        }
    }
    if !seen_cluster {
        return Err(
            " You need to specify a cluster name first with 'Cluster - $NAME' in your file"
                .to_owned(),
        );
    }
    ops.append(&mut coordinators);
    Ok(Op::Load { ops, clean })
}

/// `dump <cluster> [file=name]`. Returns the exit status.
pub(super) fn run_dump(items: &[Item]) -> i32 {
    let mut cluster = None;
    let mut path = None;
    for item in items {
        match item.key.as_str() {
            "" | "cluster" => cluster = Some(item.value.to_ascii_lowercase()),
            "file" => path = Some(item.value.clone()),
            _ => {
                eprintln!(" Unknown option: {}={}", item.key, item.value);
                return 1;
            }
        }
    }
    let view = match Session::view() {
        Ok(view) => view,
        Err(status) => return status,
    };
    let cluster = cluster.unwrap_or_else(|| view.cluster.clone());
    if cluster != view.cluster {
        eprintln!(" Cluster {cluster} is not this one, {}", view.cluster);
        return 1;
    }
    let path = path.unwrap_or_else(|| format!("{cluster}.cfg"));
    match std::fs::write(&path, dump(&view)) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!(" Unable to write \"{path}\": {e}");
            1
        }
    }
}

/// `load <file> [clean] [cluster=name]`. Returns the exit status.
pub(super) fn run_load(session: &mut Session, items: &[Item]) -> i32 {
    let mut path = None;
    let mut clean = false;
    let mut target = None;
    for item in items {
        match item.key.as_str() {
            "" if item.value.eq_ignore_ascii_case("clean") => clean = true,
            "" | "file" => path = Some(item.value.clone()),
            "cluster" => target = Some(item.value.to_ascii_lowercase()),
            _ => {
                eprintln!(" Unknown option: {}={}", item.key, item.value);
                return 1;
            }
        }
    }
    let Some(path) = path else {
        eprintln!(" Need a file to load");
        return 1;
    };
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) => {
            let kind = e.kind().to_string();
            let why = if e.kind() == std::io::ErrorKind::NotFound {
                "No such file or directory".to_owned()
            } else {
                kind
            };
            eprintln!(" Unable to read \"file={path}\": {why}");
            return 1;
        }
    };
    let view = match Session::view() {
        Ok(view) => view,
        Err(status) => return status,
    };
    // `cluster=` says which cluster the file is for, whatever it names.
    let text = match target {
        Some(target) => retarget(&text, &target),
        None => text,
    };
    let op = match read(&text, &view.cluster, &view.accounts, clean) {
        Ok(op) => op,
        Err(why) => {
            eprintln!("{why}");
            return 1;
        }
    };
    crate::emit(&format!("For cluster {}\n", view.cluster));
    super::change::run_load(session, &op)
}

/// The file with its `Cluster` line naming `cluster`.
fn retarget(text: &str, cluster: &str) -> String {
    let mut out = String::new();
    for line in text.lines() {
        let fields = parts(line);
        let is_cluster = (fields.first().and_then(|h| h.split_once('-')))
            .is_some_and(|(kind, _)| kind.trim().eq_ignore_ascii_case("cluster"));
        if is_cluster {
            let rest = fields.get(1..).unwrap_or_default();
            let _ = write!(out, "Cluster - '{cluster}'");
            for field in rest {
                let _ = write!(out, ":{field}");
            }
        } else {
            out.push_str(line);
        }
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests;
