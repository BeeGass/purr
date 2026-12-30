//! `scontrol create|update|delete|show reservation`.

use purr_conf::grammar;
use purr_core::hostlist;
use purr_core::license;
use purr_core::msg::{ApiError, ErrorCode, Reply, Request, ReserveSpec};
use purr_core::reserve::Reservation;
use purr_core::time::{Span, Time};
use purr_core::view::ClusterView;

use crate::agent;
use crate::args;
use crate::ctl::{self, Controller, CtlError};
use crate::json::{Json, Num};
use crate::text;

use super::Scontrol;

/// What a key of `create` and `update` stands for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Key {
    Name,
    Start,
    End,
    Duration,
    Users,
    Groups,
    Nodes,
    Count,
    CoreCnt,
    Partition,
    Flags,
    Licenses,
    Accounts,
    AllowedPartitions,
    Comment,
    Features,
    Qos,
    /// One of Slurm's that there is nothing behind here.
    Refused(&'static str),
}

const KEYS: &[(&str, Key)] = &[
    ("reservationname", Key::Name),
    ("reservation", Key::Name),
    ("starttime", Key::Start),
    ("endtime", Key::End),
    ("duration", Key::Duration),
    ("users", Key::Users),
    ("groups", Key::Groups),
    ("nodes", Key::Nodes),
    ("nodecnt", Key::Count),
    ("nodecount", Key::Count),
    ("partitionname", Key::Partition),
    ("flags", Key::Flags),
    ("accounts", Key::Accounts),
    ("allowedpartitions", Key::AllowedPartitions),
    ("burstbuffer", Key::Refused("BurstBuffer")),
    ("comment", Key::Comment),
    ("corecnt", Key::CoreCnt),
    ("features", Key::Features),
    ("licenses", Key::Licenses),
    ("maxstartdelay", Key::Refused("MaxStartDelay")),
    ("qos", Key::Qos),
    ("tres", Key::Refused("TRES")),
    ("watts", Key::Refused("Watts")),
];

/// Flags of Slurm's that are not supported.
const OTHER_FLAGS: &str = "FLEX FORCE_START MAGNETIC PART_NODES \
                           REPLACE REPLACE_DOWN SPEC_NODES STATIC_ALLOC TIME_FLOAT USER_DELETE";

/// The key a word means: its full name or a beginning that means only one.
fn key(word: &str) -> Option<Key> {
    let word = word.to_ascii_lowercase();
    if let Some((_, key)) = KEYS.iter().find(|k| k.0 == word) {
        return Some(*key);
    }
    let mut meant = KEYS.iter().filter(|k| k.0.starts_with(&word)).map(|k| k.1);
    let first = meant.next()?;
    meant.all(|other| other == first).then_some(first)
}

/// True if a word of `update` names a reservation.
pub(super) fn names_one(name: &str) -> bool {
    key(name) == Some(Key::Name)
}

/// `=`, `+=` or `-=`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Op {
    Set,
    Add,
    Remove,
}

/// A list that is set, or added to or taken from.
#[derive(Debug)]
struct Edit<T>(Vec<(Op, Vec<T>)>);

impl<T> Default for Edit<T> {
    fn default() -> Self {
        Self(Vec::new())
    }
}

impl<T: Clone + PartialEq> Edit<T> {
    /// The list after what was asked for, if anything was, in the order it was given.
    fn apply(&self, current: &[T]) -> Option<Vec<T>> {
        let mut list = current.to_vec();
        for (op, items) in &self.0 {
            match op {
                Op::Set => list.clear(),
                Op::Add => {}
                Op::Remove => list.retain(|item| !items.contains(item)),
            }
            if *op != Op::Remove {
                for item in items {
                    if !list.contains(item) {
                        list.push(item.clone());
                    }
                }
            }
        }
        (!self.0.is_empty()).then_some(list)
    }
}

/// What the words of `create` or `update` say.
#[derive(Debug, Default)]
struct Asked {
    name: Option<String>,
    start: Option<Time>,
    end: Option<Time>,
    duration: Option<Span>,
    users: Edit<u32>,
    groups: Edit<u32>,
    /// `ALL`, or names.
    nodes: Edit<String>,
    count: Option<u32>,
    core_cnt: Option<Vec<u32>>,
    partition: Option<String>,
    flags: Vec<(Op, String)>,
    licenses: Option<Vec<(String, u32)>>,
    comment: Option<String>,
    accounts: Edit<String>,
    allowed_partitions: Edit<String>,
    qos: Option<String>,
    features: Edit<String>,
}

/// Splits a list of items into consecutive `Op` runs, supporting element-level `+`/`-` prefixes.
fn parse_edits<'a, T>(
    op: Op,
    word: &str,
    items: impl IntoIterator<Item = &'a str>,
    invalid: impl Fn(&str) -> String,
    mut parse: impl FnMut(&str) -> Result<T, String>,
) -> Result<Vec<(Op, Vec<T>)>, String> {
    let mut runs: Vec<(Op, Vec<T>)> = Vec::new();
    let mut saw_prefixed = false;
    let mut saw_plain = false;
    for raw in items {
        let (item_op, rest, prefixed) = match raw.split_at_checked(1) {
            Some(("+", rest)) => (Op::Add, rest, true),
            Some(("-", rest)) => (Op::Remove, rest, true),
            _ => (op, raw, false), // exhaustive-ok: optional '+'/'-' element prefix
        };
        if prefixed {
            if op != Op::Set {
                return Err(format!("Cannot combine +=/-= with +/- prefix in {word}"));
            }
            if rest.is_empty() || rest.starts_with(['+', '-']) {
                return Err(invalid(raw));
            }
            saw_prefixed = true;
        } else {
            saw_plain = true;
        }
        let value = parse(rest)?;
        if let Some((last_op, last)) = runs.last_mut()
            && *last_op == item_op
        {
            last.push(value);
        } else {
            runs.push((item_op, vec![value]));
        }
    }
    if op == Op::Set && saw_prefixed && saw_plain {
        return Err(format!("Cannot mix plain and +/- entries in {word}"));
    }
    if runs.is_empty() {
        runs.push((op, Vec::new()));
    }
    Ok(runs)
}

/// How long a reservation without end lasts, as with Slurm.
const UNLIMITED: Span = Span::from_mins(365 * 24 * 60);

/// Reads the words, or says what is wrong with one.
fn read(words: &[String], now: Time) -> Result<Asked, String> {
    let mut asked = Asked::default();
    for word in words {
        let unknown = || format!("Unknown parameter {word}");
        if word.eq_ignore_ascii_case("skip") {
            return Err("Skip is not supported by purr".into());
        }
        let (name, value) = word.split_once('=').ok_or_else(unknown)?;
        let (name, op) = match (name.strip_suffix('+'), name.strip_suffix('-')) {
            (Some(name), _) => (name, Op::Add),
            (_, Some(name)) => (name, Op::Remove),
            _ => (name, Op::Set), // exhaustive-ok: tuple of optional '+'/'-' suffix strips
        };
        let found = key(name).ok_or_else(unknown)?;
        let listed = || value.split(',').filter(|v| !v.is_empty());
        let time = || {
            let at = grammar::instant(value, now, false);
            at.map_err(|e| e.to_string())
        };
        if op != Op::Set
            && !matches!(
                found,
                Key::Users
                    | Key::Groups
                    | Key::Nodes
                    | Key::Flags
                    | Key::Accounts
                    | Key::AllowedPartitions
                    | Key::Features
            )
        {
            return Err(unknown());
        }
        match found {
            Key::Name => asked.name = Some(value.to_owned()),
            Key::Start => asked.start = Some(time()?),
            Key::End => asked.end = Some(time()?),
            Key::Duration => {
                let span = grammar::duration(value).map_err(|e| e.to_string())?;
                asked.duration = Some(if span.is_unlimited() { UNLIMITED } else { span });
            }
            Key::Users | Key::Groups => {
                let users = found == Key::Users;
                let what = if users { "user" } else { "group" };
                let id = |v: &str| {
                    let id = if users {
                        args::uid(v)
                    } else {
                        v.parse().ok().or_else(|| purr_sys::user::group_id(v))
                    };
                    id.ok_or_else(|| format!("Invalid {what}: {v}"))
                };
                let runs = parse_edits(op, word, listed(), |v| format!("Invalid {what}: {v}"), id)?;
                let edit = if users {
                    &mut asked.users
                } else {
                    &mut asked.groups
                };
                edit.0.extend(runs);
            }
            Key::Nodes => {
                if value.eq_ignore_ascii_case("all") {
                    asked.nodes.0.push((op, vec!["ALL".to_owned()]));
                } else {
                    let bad = || format!("Invalid node name {value}");
                    let names = hostlist::patterns(value, 1 << 16, false).ok_or_else(bad)?;
                    let runs = parse_edits(
                        op,
                        word,
                        names.iter().map(String::as_str),
                        |v| format!("Invalid node name {v}"),
                        |name| {
                            if name.eq_ignore_ascii_case("all") {
                                return Err("Nodes=ALL must be used alone".into());
                            }
                            Ok(name.to_owned())
                        },
                    )?;
                    asked.nodes.0.extend(runs);
                }
            }
            Key::Count => {
                let (number, unit) = match value.strip_suffix(['k', 'K']) {
                    Some(number) => (number, 1024),
                    None => (value, 1),
                };
                let count = number.parse::<u32>().ok().filter(|n| *n > 0);
                let count = count.and_then(|n| n.checked_mul(unit));
                asked.count = Some(count.ok_or_else(|| format!("Invalid node count {value}"))?);
            }
            Key::CoreCnt => {
                let mut counts = Vec::new();
                for part in value.split(',') {
                    let parsed = part.trim().parse::<u32>().ok().filter(|n| *n > 0);
                    let Some(n) = parsed else {
                        return Err(format!("Invalid core count {value}"));
                    };
                    counts.push(n);
                }
                if counts.is_empty() {
                    return Err(format!("Invalid core count {value}"));
                }
                asked.core_cnt = Some(counts);
            }
            Key::Partition => asked.partition = Some(value.to_owned()),
            Key::Licenses => {
                let read = license::parse(value).filter(|read| !read.any);
                let read = read.ok_or("Invalid license specification")?;
                let items = read.items.into_iter().filter(|item| item.1 > 0);
                asked.licenses = Some(items.map(|(name, n)| (name.to_owned(), n)).collect());
            }
            Key::Flags => {
                // Each may also say for itself whether it is added or removed.
                let flags = listed().map(|flag| match flag.split_at_checked(1) {
                    Some(("+", flag)) => (Op::Add, flag.to_ascii_uppercase()),
                    Some(("-", flag)) => (Op::Remove, flag.to_ascii_uppercase()),
                    _ => (op, flag.to_ascii_uppercase()), // exhaustive-ok: Option<(&str, &str)> for non-'+'/'-' flag prefixes
                });
                asked.flags.extend(flags);
            }
            Key::Comment => {
                asked.comment = Some(value.to_owned());
            }
            Key::Accounts => {
                let runs = parse_edits(
                    op,
                    word,
                    listed(),
                    |v| format!("Invalid account: {v}"),
                    |name| Ok(name.to_ascii_lowercase()),
                )?;
                asked.accounts.0.extend(runs);
            }
            Key::AllowedPartitions => {
                let runs = parse_edits(
                    op,
                    word,
                    listed(),
                    |v| format!("Invalid partition: {v}"),
                    |name| Ok(name.to_owned()),
                )?;
                asked.allowed_partitions.0.extend(runs);
            }
            Key::Qos => {
                asked.qos = Some(value.to_ascii_lowercase());
            }
            Key::Features => {
                let runs = parse_edits(
                    op,
                    word,
                    listed(),
                    |v| format!("Invalid feature: {v}"),
                    |name| Ok(name.to_owned()),
                )?;
                asked.features.0.extend(runs);
            }
            Key::Refused(key) => return Err(format!("{key} is not supported by purr")),
        }
    }
    Ok(asked)
}

const REPEATS: [(&str, i64); 3] = [("HOURLY", 60), ("DAILY", 24 * 60), ("WEEKLY", 7 * 24 * 60)];

/// The request for what was asked, about `current` if that is being changed.
fn spec(
    asked: Asked,
    current: Option<&Reservation>,
    cluster: &ClusterView,
) -> Result<ReserveSpec, String> {
    let old = current.cloned().unwrap_or_default();
    let mut spec = ReserveSpec {
        name: asked.name,
        update: current.is_some(),
        start: asked.start,
        end: asked.end,
        duration: asked.duration,
        count: asked.count,
        uids: asked.users.apply(&old.uids),
        gids: asked.groups.apply(&old.gids),
        licenses: asked.licenses,
        comment: asked.comment.map(|c| (!c.is_empty()).then_some(c)),
        accounts: asked.accounts.apply(&old.accounts),
        allowed_partitions: asked.allowed_partitions.apply(&old.allowed_partitions),
        qos: asked.qos.map(|q| (!q.is_empty()).then_some(q)),
        features: asked.features.apply(&old.features),
        core_cnt: asked.core_cnt,
        ..ReserveSpec::default()
    };
    let every = |name: &str| {
        let repeat = REPEATS.iter().find(|r| r.0 == name)?;
        Some(Span::from_mins(repeat.1))
    };
    for (op, flag) in &asked.flags {
        let on = *op != Op::Remove;
        match flag.as_str() {
            "MAINT" => spec.maintenance = Some(on),
            "IGNORE_JOBS" => spec.ignore_jobs = on,
            "OVERLAP" => spec.overlap = on,
            "NO_HOLD_JOBS_AFTER" | "NO_HOLD_JOBS_AFTER_END" => spec.no_hold_jobs_after = Some(on),
            "PURGE_COMP" => spec.purge_comp = Some(on.then(|| Span::from_mins(5))),
            // Seen to by [`complete`].
            "LICENSE_ONLY" | "ANY_NODES" => {}
            name if name.starts_with("PURGE_COMP=") => {
                let bad = || format!("Error parsing flags {name}");
                if !on {
                    return Err(bad());
                }
                let (_, raw_val) = name.split_once('=').ok_or_else(bad)?;
                let span = if !raw_val.bytes().any(|b| b.is_ascii_alphabetic())
                    && let Some(mins) = grammar::minute_count(raw_val)
                {
                    Span::from_mins(i64::try_from(mins).map_err(|_| bad())?)
                } else {
                    let span = grammar::exact(raw_val).map_err(|_| bad())?;
                    if span.is_unlimited() {
                        return Err(bad());
                    }
                    span
                };
                spec.purge_comp = Some(Some(span));
            }
            name => {
                let Some(span) = every(name) else {
                    let other = OTHER_FLAGS
                        .split(' ')
                        .any(|f| name.split('=').next() == Some(f));
                    return Err(if other {
                        format!("Flags={name} is not supported by purr")
                    } else {
                        format!("Error parsing flags {name}")
                    });
                };
                if on && spec.every.flatten().is_some_and(|other| other != span) {
                    return Err("Reservation has multiple reoccurring flags".into());
                }
                if on {
                    spec.every = Some(Some(span));
                } else if old.period.every == Some(span) {
                    spec.every = Some(None);
                }
            }
        }
    }
    let partition = asked.partition.as_deref();
    let part = partition.and_then(|name| cluster.partitions.iter().find(|p| p.name == name));
    // `ALL` means those of the partition, if one is named.
    let all = |names: Vec<String>| {
        if !names.iter().any(|n| n == "ALL") {
            return names;
        }
        match part {
            Some(part) => part.nodes.clone(),
            None => cluster
                .nodes
                .iter()
                .map(|n| n.config.name.clone())
                .collect(),
        }
    };
    spec.nodes = asked.nodes.apply(&old.nodes).map(all);
    // A partition without nodes or a count means all of it.
    if spec.nodes.is_none() && spec.count.is_none() {
        spec.nodes = part.map(|part| part.nodes.clone());
    }
    spec.partition = asked.partition;
    Ok(spec)
}

/// Why words make no request about a reservation.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Unmade {
    /// Said before anything is asked of the controller.
    Mistaken(String),
    /// As the controller would refuse it.
    Refused(ErrorCode),
    /// A change that would name both users and groups.
    Both,
}

/// The request that the words of `create` or `update reservation` make, on this cluster.
pub(crate) fn request(
    words: &[String],
    update: bool,
    cluster: &ClusterView,
    glob: bool,
) -> Result<ReserveSpec, Unmade> {
    let mistaken = |why: &str| Unmade::Mistaken(why.to_owned());
    let mut asked = read(words, cluster.now).map_err(Unmade::Mistaken)?;
    if let Some(name) = &mut asked.partition
        && hostlist::magic(name)
    {
        crate::glob::consent(name, glob).map_err(Unmade::Mistaken)?;
        *name = crate::glob::single_partition(name, cluster).map_err(Unmade::Mistaken)?;
    }
    if asked
        .nodes
        .0
        .iter()
        .any(|(_, names)| names.iter().any(|n| hostlist::magic(n)))
    {
        if !glob {
            return Err(mistaken("wildcard selection requires explicit --glob"));
        }
        let inventory: Vec<_> = match &asked.partition {
            Some(name) => {
                let part = cluster
                    .partitions
                    .iter()
                    .find(|p| &p.name == name)
                    .ok_or(Unmade::Refused(ErrorCode::InvalidPartition))?;
                part.nodes.iter().map(String::as_str).collect()
            }
            None => cluster
                .nodes
                .iter()
                .map(|n| n.config.name.as_str())
                .collect(),
        };
        for (_, names) in &mut asked.nodes.0 {
            if names.iter().any(|n| hostlist::magic(n)) {
                *names = crate::glob::resolve(names, &inventory).map_err(Unmade::Mistaken)?;
            }
        }
    }
    if !update {
        asked.name = asked.name.filter(|name| !name.is_empty());
    }
    let current = if update {
        let name = asked.name.as_deref().unwrap_or_default();
        let found = cluster.reservations.iter().find(|r| r.name == name);
        Some(found.ok_or(Unmade::Refused(ErrorCode::Reservation))?)
    } else {
        None
    };
    let known = |name: &String| cluster.partitions.iter().any(|p| p.name == *name);
    if asked.partition.as_ref().is_some_and(|name| !known(name)) {
        return Err(Unmade::Refused(ErrorCode::InvalidPartition));
    }
    let licenses_only = asked.flags.iter().any(|(op, flag)| {
        *op != Op::Remove && matches!(flag.as_str(), "LICENSE_ONLY" | "ANY_NODES")
    });
    let spec = spec(asked, current, cluster).map_err(Unmade::Mistaken)?;
    if spec
        .allowed_partitions
        .as_ref()
        .is_some_and(|list| list.iter().any(|name| !known(name)))
    {
        return Err(Unmade::Refused(ErrorCode::InvalidPartition));
    }
    if both(&spec, current) {
        return Err(if update {
            Unmade::Both
        } else {
            mistaken(
                "Users and Groups are mutually exclusive.  You can have one or the other, but \
                 not both",
            )
        });
    }
    if let (Some(end), Some(start)) = (spec.end, spec.start)
        && end < start
    {
        return Err(mistaken("Start time cannot be after end time"));
    }
    if !update {
        complete(&spec, licenses_only).map_err(mistaken)?;
    }
    Ok(spec)
}

/// True if both users and groups would be named, which Slurm does not allow.
fn both(spec: &ReserveSpec, current: Option<&Reservation>) -> bool {
    let named = |new: &Option<Vec<u32>>, old: Option<&Vec<u32>>| {
        new.as_ref().or(old).is_some_and(|list| !list.is_empty())
    };
    named(&spec.uids, current.map(|r| &r.uids)) && named(&spec.gids, current.map(|r| &r.gids))
}

/// What Slurm asks of a new reservation before it sends it. `licenses_only` says that the flags
/// allow one without nodes.
fn complete(spec: &ReserveSpec, licenses_only: bool) -> Result<(), &'static str> {
    let nodes = spec.nodes.is_some() || spec.count.is_some() || spec.core_cnt.is_some();
    let licenses = spec.licenses.as_ref().is_some_and(|l| !l.is_empty());
    let none = |list: &Option<Vec<u32>>| list.as_ref().is_none_or(Vec::is_empty);
    let none_str = |list: &Option<Vec<String>>| list.as_ref().is_none_or(Vec::is_empty);
    let has_qos = spec
        .qos
        .as_ref()
        .and_then(Option::as_deref)
        .is_some_and(|q| !q.is_empty());
    let has_access = !none(&spec.uids)
        || !none(&spec.gids)
        || !none_str(&spec.accounts)
        || !none_str(&spec.allowed_partitions)
        || has_qos;
    if spec.start.is_none() {
        Err("A start time must be given")
    } else if spec.end.is_none() && spec.duration.is_none() {
        Err("An end time or duration must be given")
    } else if licenses_only && nodes {
        Err("Flags=LICENSE_ONLY is for a reservation of licenses alone")
    } else if licenses && !nodes && !licenses_only {
        Err("A reservation of licenses alone needs Flags=LICENSE_ONLY")
    } else if !(nodes || licenses && licenses_only) {
        Err("CoreCnt, Nodes, NodeCnt, TRES or Watts must be specified")
    } else if !has_access {
        Err("Either Users/Groups, AllowedPartitions, QOS and/or Accounts must be specified")
    } else {
        Ok(())
    }
}

/// The name of an occurrence that repeats.
fn repeats(every: Span) -> Option<&'static str> {
    let repeat = REPEATS.iter().find(|r| Span::from_mins(r.1) == every);
    repeat.map(|r| r.0)
}

/// The flags of a reservation as Slurm writes them.
fn flags(reservation: &Reservation) -> Vec<String> {
    let mut out = Vec::new();
    if reservation.maintenance {
        out.push("MAINT".to_owned());
    }
    if let Some(every) = reservation.period.every.and_then(repeats) {
        out.push(every.to_owned());
    }
    if reservation.nodes.is_empty() {
        out.push("ANY_NODES".to_owned());
    }
    if reservation.no_hold_jobs_after {
        out.push("NO_HOLD_JOBS_AFTER".to_owned());
    }
    if let Some(purge) = reservation.purge_comp {
        if purge.secs() % 60 == 0 {
            out.push(format!("PURGE_COMP={}", purge.secs() / 60));
        } else {
            out.push(format!("PURGE_COMP={}s", purge.secs()));
        }
    }
    out
}

/// `name:count` of the licences of a reservation.
fn licenses(reservation: &Reservation) -> String {
    let each = reservation.licenses.iter();
    let each = each.map(|(name, n)| format!("{name}:{n}"));
    each.collect::<Vec<_>>().join(",")
}

/// The names of users or groups, or `(null)`.
fn listed(ids: &[u32], name: impl Fn(u32) -> Option<String>) -> String {
    let each = ids
        .iter()
        .map(|id| name(*id).unwrap_or_else(|| id.to_string()));
    let all = each.collect::<Vec<_>>().join(",");
    if all.is_empty() { "(null)".into() } else { all }
}

fn user(uid: u32) -> Option<String> {
    purr_sys::user::by_uid(uid).map(|u| u.name)
}

/// Hardware threads and cores of the nodes of a reservation.
fn size(reservation: &Reservation, cluster: &ClusterView) -> (u32, u32) {
    let nodes = cluster.nodes.iter().map(|n| &n.config);
    let held = nodes.filter(|n| reservation.nodes.contains(&n.name));
    if let Some(core_cnt) = reservation.total_core_cnt() {
        let threads = cluster
            .nodes
            .iter()
            .filter(|n| reservation.nodes.contains(&n.config.name))
            .map(|n| u32::from(n.config.threads_per_core.max(1)))
            .next()
            .unwrap_or(1);
        return (core_cnt.saturating_mul(threads), core_cnt);
    }
    held.fold((0, 0), |(cpus, cores), n| {
        (cpus + n.cpus(), cores + n.cores())
    })
}

fn or_null_opt(opt: Option<&str>) -> &str {
    opt.filter(|s| !s.is_empty()).unwrap_or("(null)")
}

/// A reservation as `scontrol show reservation` writes it.
fn record(reservation: &Reservation, cluster: &ClusterView) -> Vec<String> {
    let at = cluster.now;
    let (from, until) = reservation.period.next(at).unwrap_or_default();
    let (cpus, cores) = size(reservation, cluster);
    let state = if from <= at { "ACTIVE" } else { "INACTIVE" };
    let or_null_list = |list: &[String]| {
        if list.is_empty() {
            "(null)".to_owned()
        } else {
            list.join(",")
        }
    };
    let tail = match reservation.comment.as_deref() {
        Some(comment) if !comment.is_empty() => format!("MaxStartDelay=(null) Comment={comment}"),
        _ => "MaxStartDelay=(null)".into(), // exhaustive-ok: absent or empty comment omits suffix
    };
    vec![
        format!(
            "ReservationName={} StartTime={} EndTime={} Duration={}",
            reservation.name,
            text::timestamp(from),
            text::timestamp(until),
            text::long_duration((until - from).secs()),
        ),
        format!(
            "Nodes={} NodeCnt={} CoreCnt={cores} Features={} PartitionName=(null) Flags={}",
            if reservation.nodes.is_empty() {
                "(null)".into()
            } else {
                text::node_list(&reservation.nodes)
            },
            reservation.nodes.len(),
            or_null_list(&reservation.features),
            flags(reservation).join(","),
        ),
        if reservation.nodes.is_empty() {
            "TRES=(null)".into()
        } else {
            format!("TRES=cpu={cpus}")
        },
        format!(
            "AllowedPartitions={} QOS={}",
            or_null_list(&reservation.allowed_partitions),
            or_null_opt(reservation.qos.as_deref()),
        ),
        format!(
            "Users={} Groups={} Accounts={} Licenses={} State={state} BurstBuffer=(null)",
            listed(&reservation.uids, user),
            listed(&reservation.gids, purr_sys::user::group_name),
            or_null_list(&reservation.accounts),
            if reservation.licenses.is_empty() {
                "(null)".into()
            } else {
                licenses(reservation)
            },
        ),
        tail,
    ]
}

/// A reservation as `--json` writes it.
pub(crate) fn json(j: &mut Json, reservation: &Reservation, cluster: &ClusterView) {
    let (from, until) = reservation.period.next(cluster.now).unwrap_or_default();
    let (cpus, cores) = size(reservation, cluster);
    let names = |ids: &[u32], name: &dyn Fn(u32) -> Option<String>| {
        Some(listed(ids, name))
            .filter(|n| n != "(null)")
            .unwrap_or_default()
    };
    let at = |t: Time| Num::from(Some(t.secs()));
    j.str("accounts", &reservation.accounts.join(","));
    j.str(
        "allowed_partitions",
        &reservation.allowed_partitions.join(","),
    );
    j.str("burst_buffer", "");
    j.str("comment", reservation.comment.as_deref().unwrap_or(""));
    j.raw("core_count", cores);
    j.arr("core_specializations", |_| {});
    j.num("end_time", at(until));
    j.str("features", &reservation.features.join(","));
    j.strs("flags", flags(reservation));
    j.str(
        "groups",
        &names(&reservation.gids, &purr_sys::user::group_name),
    );
    j.str("licenses", &licenses(reservation));
    j.raw("max_start_delay", 0);
    j.str("name", &reservation.name);
    j.raw("node_count", reservation.nodes.len());
    j.str("node_list", &text::node_list(&reservation.nodes));
    j.str("partition", "");
    let purge_time = reservation
        .purge_comp
        .map_or(Num::Unset, |span| Num::Is(span.secs()));
    j.obj("purge_completed", |j| j.num("time", purge_time));
    j.str("qos", reservation.qos.as_deref().unwrap_or(""));
    j.num("start_time", at(from));
    j.obj("watts", |_| {});
    j.str("tres", &format!("cpu={cpus}"));
    j.str("users", &names(&reservation.uids, &user));
}

impl Scontrol {
    /// Says what is wrong with a request before it is sent.
    fn mistaken(&mut self, why: &str, what: &str) {
        self.fail(format_args!(
            "scontrol: error: {why}.  No reservation {what}."
        ));
    }

    /// Says why the controller refused.
    fn denied(&mut self, call: &str, why: &ApiError) {
        if self.answers_programs() {
            self.status = 1;
            return agent::Error::refused(why, None).report(None);
        }
        self.fail(format_args!("{call}: {why}"));
        // A name alone adds nothing to what was typed.
        let bare = |detail: &str| why.code == ErrorCode::Reservation && !detail.contains(' ');
        let said = |detail: &&str| !self.options.quiet && !bare(detail);
        if let Some(detail) = ctl::detail(why).filter(said) {
            eprintln!("{detail}");
        }
    }

    /// Sends a change to the reservations. The answer of one that worked is returned.
    fn reserve(&mut self, call: &str, request: Request) -> Option<Reply> {
        self.acted = true;
        match self.target.connect().and_then(|mut c| c.request(request)) {
            Ok(reply @ Reply::Reserved(_)) => return Some(reply),
            Ok(Reply::Failed(failed)) => match failed.first() {
                None => return Some(Reply::Failed(failed)),
                Some((_, why)) => self.denied(call, why),
            },
            Ok(Reply::Refused(why)) => self.denied(call, &why),
            Ok(_) => self.lost("scontrol", &CtlError::Unexpected),
            Err(why) => self.lost("scontrol", &why),
        }
        None
    }

    /// `create reservation ...` and `update ReservationName=...`.
    pub(super) fn make_reservation(&mut self, words: &[String], update: bool) {
        let what = if update { "modified" } else { "created" };
        let call = "slurm_load_reservations";
        let Some(cluster) = self.ask(call, Controller::cluster) else {
            return;
        };
        let made = request(words, update, &cluster, self.options.glob);
        let call = if update {
            "slurm_update error"
        } else {
            "Error creating the reservation"
        };
        let spec = match made {
            Ok(spec) => spec,
            Err(Unmade::Mistaken(why)) => return self.mistaken(&why, what),
            Err(Unmade::Refused(code)) => return self.denied(call, &code.into()),
            Err(Unmade::Both) => {
                let why = "Reservations can't have users and groups specified, only one or \
                           the other";
                return self.fail(format_args!("{call}: {why}"));
            }
        };
        let Some(Reply::Reserved(name)) = self.reserve(call, Request::Reserve(Box::new(spec)))
        else {
            return;
        };
        if self.answers_programs() {
            if !update {
                // The one line of a command that worked, with the name it may have made up.
                self.acted = false;
                crate::emit(&Json::compact(|j| {
                    j.raw("ok", true);
                    j.str("reservation", &name);
                }));
            }
        } else if update {
            crate::emit("Reservation updated.\n");
        } else {
            crate::emit(&format!("Reservation created: {name}\n"));
        }
    }

    /// `delete ReservationName=NAME` and `delete reservation NAME`.
    pub(super) fn delete(&mut self, words: &[String]) {
        let form = "scontrol: error: Proper format is 'delete <ENTITY>=<ID>' or 'delete \
                    <ENTITY> <ID>'";
        let (entity, name, typed) = match words {
            [word] => match word.split_once('=') {
                Some((entity, name)) => (entity, name, word),
                None => return self.fail(form),
            },
            [entity, name] => (entity.as_str(), name.as_str(), entity),
            _ => return self.fail(form),
        };
        if key(entity) != Some(Key::Name) {
            return self.fail(format_args!(
                "scontrol: error: delete {entity}: only reservations can be deleted"
            ));
        }
        let call = format!("delete_reservation {typed}");
        self.reserve(&call, Request::Unreserve(name.to_owned()));
    }

    /// `show reservation[s] [NAME]`.
    pub(super) fn show_reservations(&mut self, name: Option<&str>) {
        let call = "slurm_load_reservations";
        let Some(cluster) = self.ask(call, Controller::cluster) else {
            return;
        };
        let all = cluster.reservations.iter();
        let filters = match crate::glob::list(name) {
            Ok(names) => names,
            Err(why) => return self.fail(why),
        };
        let chosen: Vec<&Reservation> = all
            .filter(|r| name.is_none() || crate::glob::any(&filters, &r.name))
            .collect();
        if let (true, Some(name)) = (chosen.is_empty(), name) {
            return self.fail(format_args!("Reservation {name} not found"));
        }
        if self.answers_programs() {
            for r in chosen {
                crate::emit(&Json::compact(|j| agent::reservation(j, r, &cluster)));
            }
        } else if self.options.json {
            crate::emit(&Json::document(|j| {
                j.arr("reservations", |j| {
                    for r in &chosen {
                        j.obj("", |j| json(j, r, &cluster));
                    }
                });
                j.num("last_update", Num::from(Some(cluster.now.secs())));
                j.trailer(&["show"], &cluster.name);
            }));
        } else if chosen.is_empty() {
            crate::emit("No reservations in the system\n");
        } else {
            let each = chosen.iter().map(|r| record(r, &cluster));
            self.records(&each.collect::<Vec<_>>());
        }
    }
}

#[cfg(test)]
mod tests;
