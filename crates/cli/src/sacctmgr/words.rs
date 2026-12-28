//! The words of a `sacctmgr` command: the verb, what it is about, and `key=value` pairs
//! before and after `where` and `set`.

use purr_conf::grammar;
use purr_core::acct::op::{ListOp, Settings};
use purr_core::acct::{
    Admin, Amount, Count, PreemptMode, Preempted, QosFlags, ResourceType, Shares,
};

/// What a command does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Verb {
    Add,
    Delete,
    Modify,
    Show,
    Dump,
    Load,
    Help,
    Quit,
    Version,
}

/// What it is about.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Subject {
    Account,
    Association,
    Cluster,
    Coordinator,
    Problem,
    Qos,
    Resource,
    Tres,
    User,
    /// Something that Slurm's database has and this one does not.
    Other(&'static str),
}

/// A word of the given list, which may be cut short to its first `least` letters.
fn among<T: Copy>(word: &str, table: &[(&str, usize, T)]) -> Option<T> {
    let word = word.to_ascii_lowercase();
    let found = table
        .iter()
        .find(|(full, least, _)| word.len() >= *least && full.starts_with(&word));
    found.map(|(_, _, value)| *value)
}

pub(super) fn verb(word: &str) -> Option<Verb> {
    among(
        word,
        &[
            ("add", 3, Verb::Add),
            ("create", 3, Verb::Add),
            ("delete", 3, Verb::Delete),
            ("remove", 3, Verb::Delete),
            ("modify", 3, Verb::Modify),
            ("update", 3, Verb::Modify),
            ("list", 1, Verb::Show),
            ("show", 2, Verb::Show),
            ("dump", 2, Verb::Dump),
            ("load", 2, Verb::Load),
            ("help", 1, Verb::Help),
            ("quit", 1, Verb::Quit),
            ("exit", 2, Verb::Quit),
            ("version", 3, Verb::Version),
        ],
    )
}

pub(super) fn subject(word: &str) -> Option<Subject> {
    use Subject as S;
    among(
        word,
        &[
            ("accounts", 2, S::Account),
            ("associations", 3, S::Association),
            ("clusters", 2, S::Cluster),
            ("coordinators", 3, S::Coordinator),
            ("problems", 1, S::Problem),
            ("qos", 1, S::Qos),
            ("tres", 2, S::Tres),
            ("users", 1, S::User),
            ("configuration", 3, S::Other("configuration")),
            ("events", 2, S::Other("event")),
            ("federations", 1, S::Other("federation")),
            ("resources", 4, S::Resource),
            ("reservations", 4, S::Other("reservation")),
            ("runawayjobs", 3, S::Other("runaway job")),
            ("stats", 3, S::Other("statistics of a database")),
            ("transactions", 3, S::Other("transaction")),
            ("wckeys", 1, S::Other("wckey")),
        ],
    )
}

/// A word after the verb and what it is about.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Item {
    /// In lower case; empty for a bare value.
    pub key: String,
    pub op: ListOp,
    pub value: String,
    /// True if it came after `set`.
    pub set: bool,
}

/// Splits words into items; `where` and `set` say which side the following are on.
pub(super) fn items(words: &[String]) -> Vec<Item> {
    let mut set = false;
    let mut out = Vec::new();
    for word in words {
        if word.eq_ignore_ascii_case("where") {
            set = false;
            continue;
        }
        if word.eq_ignore_ascii_case("set") {
            set = true;
            continue;
        }
        let end = word
            .find(|c: char| !c.is_ascii_alphabetic() && c != '_')
            .unwrap_or(word.len());
        let (key, rest) = word.split_at(end);
        let split = [
            ("+=", ListOp::Add),
            ("-=", ListOp::Remove),
            ("=", ListOp::Set),
        ]
        .into_iter()
        .find_map(|(sign, op)| Some((op, rest.strip_prefix(sign)?)));
        let item = match split {
            Some((op, value)) if !key.is_empty() => Item {
                key: key.to_ascii_lowercase(),
                op,
                value: unquoted(value).to_owned(),
                set,
            },
            _ => Item {
                key: String::new(),
                op: ListOp::Set,
                value: unquoted(word).to_owned(),
                set,
            },
        };
        out.push(item);
    }
    out
}

/// A value without the quotes around it.
fn unquoted(value: &str) -> &str {
    let quote = |q| value.strip_prefix(q).and_then(|v| v.strip_suffix(q));
    quote('\'').or_else(|| quote('"')).unwrap_or(value)
}

/// What a key names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Key {
    Names,
    Accounts,
    Users,
    Clusters,
    Partitions,
    Parent,
    Organization,
    Description,
    DefaultAccount,
    DefaultQos,
    AdminLevel,
    NewName,
    Flags,
    Shares,
    Priority,
    Qos,
    UsageFactor,
    UsageThreshold,
    LimitFactor,
    GraceTime,
    Preempt,
    PreemptMode,
    PreemptExemptTime,
    RawUsage,
    Count(Count),
    Tres(Amount),
    /// An old name for one resource of a limit, such as `GrpCPUs`.
    One(Amount, &'static str),
    Server,
    ServerType,
    ResourceCount,
    Allowed,
    Type,
    Format,
}

const KEYS: &[(&str, Key)] = &[
    ("names", Key::Names),
    ("name", Key::Names),
    ("accounts", Key::Accounts),
    ("account", Key::Accounts),
    ("acct", Key::Accounts),
    ("users", Key::Users),
    ("user", Key::Users),
    ("clusters", Key::Clusters),
    ("cluster", Key::Clusters),
    ("partitions", Key::Partitions),
    ("partition", Key::Partitions),
    ("parent", Key::Parent),
    ("organizations", Key::Organization),
    ("organization", Key::Organization),
    ("descriptions", Key::Description),
    ("description", Key::Description),
    ("defaultaccount", Key::DefaultAccount),
    ("defaultqos", Key::DefaultQos),
    ("defqos", Key::DefaultQos),
    ("adminlevel", Key::AdminLevel),
    ("admin", Key::AdminLevel),
    ("newname", Key::NewName),
    ("flags", Key::Flags),
    ("fairshare", Key::Shares),
    ("shares", Key::Shares),
    ("share", Key::Shares),
    ("priority", Key::Priority),
    ("qos", Key::Qos),
    ("qoslevel", Key::Qos),
    ("usagefactor", Key::UsageFactor),
    ("usagethreshold", Key::UsageThreshold),
    ("limitfactor", Key::LimitFactor),
    ("gracetime", Key::GraceTime),
    ("preempt", Key::Preempt),
    ("preemptmode", Key::PreemptMode),
    ("preemptexempttime", Key::PreemptExemptTime),
    ("rawusage", Key::RawUsage),
    ("grpjobs", Key::Count(Count::GrpJobs)),
    ("grpjobsaccrue", Key::Count(Count::GrpJobsAccrue)),
    ("grpsubmitjobs", Key::Count(Count::GrpSubmit)),
    ("grpsubmit", Key::Count(Count::GrpSubmit)),
    ("grpwall", Key::Count(Count::GrpWall)),
    ("maxjobs", Key::Count(Count::MaxJobs)),
    ("maxjobsaccrue", Key::Count(Count::MaxJobsAccrue)),
    ("maxsubmitjobs", Key::Count(Count::MaxSubmit)),
    ("maxsubmit", Key::Count(Count::MaxSubmit)),
    ("maxwalldurationperjob", Key::Count(Count::MaxWall)),
    ("maxwall", Key::Count(Count::MaxWall)),
    ("maxjobsperuser", Key::Count(Count::MaxJobsPu)),
    ("maxjobspu", Key::Count(Count::MaxJobsPu)),
    ("maxjobsperaccount", Key::Count(Count::MaxJobsPa)),
    ("maxjobspa", Key::Count(Count::MaxJobsPa)),
    ("maxsubmitjobsperuser", Key::Count(Count::MaxSubmitPu)),
    ("maxsubmitjobspu", Key::Count(Count::MaxSubmitPu)),
    ("maxsubmitpu", Key::Count(Count::MaxSubmitPu)),
    ("maxsubmitjobsperaccount", Key::Count(Count::MaxSubmitPa)),
    ("maxsubmitjobspa", Key::Count(Count::MaxSubmitPa)),
    ("maxsubmitpa", Key::Count(Count::MaxSubmitPa)),
    ("maxjobsaccrueperuser", Key::Count(Count::MaxJobsAccruePu)),
    ("maxjobsaccruepu", Key::Count(Count::MaxJobsAccruePu)),
    (
        "maxjobsaccrueperaccount",
        Key::Count(Count::MaxJobsAccruePa),
    ),
    ("maxjobsaccruepa", Key::Count(Count::MaxJobsAccruePa)),
    ("minpriothreshold", Key::Count(Count::MinPrioThreshold)),
    ("grptres", Key::Tres(Amount::GrpTres)),
    ("grptresmins", Key::Tres(Amount::GrpTresMins)),
    ("grptresrunmins", Key::Tres(Amount::GrpTresRunMins)),
    ("maxtresperjob", Key::Tres(Amount::MaxTresPj)),
    ("maxtrespj", Key::Tres(Amount::MaxTresPj)),
    ("maxtres", Key::Tres(Amount::MaxTresPj)),
    ("maxtrespernode", Key::Tres(Amount::MaxTresPn)),
    ("maxtrespn", Key::Tres(Amount::MaxTresPn)),
    ("maxtresminsperjob", Key::Tres(Amount::MaxTresMinsPj)),
    ("maxtresminspj", Key::Tres(Amount::MaxTresMinsPj)),
    ("maxtresmins", Key::Tres(Amount::MaxTresMinsPj)),
    ("maxtresperuser", Key::Tres(Amount::MaxTresPu)),
    ("maxtrespu", Key::Tres(Amount::MaxTresPu)),
    ("maxtresperaccount", Key::Tres(Amount::MaxTresPa)),
    ("maxtrespa", Key::Tres(Amount::MaxTresPa)),
    ("maxtresrunminsperuser", Key::Tres(Amount::MaxTresRunMinsPu)),
    ("maxtresrunminspu", Key::Tres(Amount::MaxTresRunMinsPu)),
    (
        "maxtresrunminsperaccount",
        Key::Tres(Amount::MaxTresRunMinsPa),
    ),
    ("maxtresrunminspa", Key::Tres(Amount::MaxTresRunMinsPa)),
    ("mintresperjob", Key::Tres(Amount::MinTresPj)),
    ("mintres", Key::Tres(Amount::MinTresPj)),
    ("grpcpus", Key::One(Amount::GrpTres, "cpu")),
    ("grpmemory", Key::One(Amount::GrpTres, "mem")),
    ("grpmem", Key::One(Amount::GrpTres, "mem")),
    ("grpnodes", Key::One(Amount::GrpTres, "node")),
    ("grpcpumins", Key::One(Amount::GrpTresMins, "cpu")),
    ("grpcpurunmins", Key::One(Amount::GrpTresRunMins, "cpu")),
    ("maxcpusperjob", Key::One(Amount::MaxTresPj, "cpu")),
    ("maxcpus", Key::One(Amount::MaxTresPj, "cpu")),
    ("maxnodesperjob", Key::One(Amount::MaxTresPj, "node")),
    ("maxnodes", Key::One(Amount::MaxTresPj, "node")),
    ("maxcpumins", Key::One(Amount::MaxTresMinsPj, "cpu")),
    ("maxcpusperuser", Key::One(Amount::MaxTresPu, "cpu")),
    ("maxnodesperuser", Key::One(Amount::MaxTresPu, "node")),
    ("server", Key::Server),
    ("servertype", Key::ServerType),
    ("count", Key::ResourceCount),
    ("percentallowed", Key::Allowed),
    ("allowed", Key::Allowed),
    ("type", Key::Type),
    ("format", Key::Format),
];

/// What a key stands for: its whole name, or a beginning that only one key has.
pub(super) fn key(word: &str) -> Result<Key, String> {
    if let Some((_, key)) = KEYS.iter().find(|(name, _)| *name == word) {
        return Ok(*key);
    }
    let mut found = KEYS.iter().filter(|(name, _)| name.starts_with(word));
    match found.next() {
        Some((_, key)) if !word.is_empty() && found.all(|(_, other)| other == key) => Ok(*key),
        _ => Err(format!("Unknown option: {word}")),
    }
}

/// Names in a list, in lower case as they are kept.
pub(super) fn names(value: &str) -> Vec<String> {
    let each = value
        .split(',')
        .map(|n| unquoted(n.trim()).to_ascii_lowercase());
    each.filter(|n| !n.is_empty()).collect()
}

/// A number, where `-1` takes the setting away.
fn number(key: &str, value: &str) -> Result<Option<u64>, String> {
    if value == "-1" {
        return Ok(None);
    }
    let parsed = value.parse().ok();
    parsed.map(Some).ok_or_else(|| bad(key, value))
}

fn bad(key: &str, value: &str) -> String {
    format!("Bad value \"{value}\" for {key}")
}

/// A wall time in minutes; `-1` and `unlimited` take the limit away, zero is zero.
fn minutes(key: &str, value: &str) -> Result<Option<u64>, String> {
    if grammar::minute_count(value) == Some(0) {
        return Ok(Some(0));
    }
    let span = grammar::duration(value).map_err(|_| bad(key, value))?;
    let mins = u64::try_from(span.secs() / 60).map_err(|_| bad(key, value))?;
    Ok((!span.is_unlimited()).then_some(mins))
}

/// A decimal number in millionths.
fn millionths(key: &str, value: &str) -> Result<Option<u64>, String> {
    if value == "-1" {
        return Ok(None);
    }
    let (whole, part) = value.split_once('.').unwrap_or((value, ""));
    let digits = |s: &str| s.bytes().all(|b| b.is_ascii_digit());
    let fraction = format!("{part:0<6}");
    let parsed = (!whole.is_empty() || !part.is_empty())
        .then(|| digits(whole) && digits(part) && part.len() <= 6)
        .filter(|fine| *fine)
        .and_then(|_| {
            let whole: u64 = if whole.is_empty() {
                0
            } else {
                whole.parse().ok()?
            };
            whole
                .checked_mul(1_000_000)?
                .checked_add(fraction.parse().ok()?)
        });
    parsed.map(Some).ok_or_else(|| bad(key, value))
}

/// The name of a resource as limits are kept by it: in lower case, but for the model of a
/// device.
fn resource(name: &str) -> String {
    match name.split_once(':') {
        Some((kind, model)) => format!("{}:{model}", kind.to_ascii_lowercase()),
        None => name.to_ascii_lowercase(),
    }
}

/// A limit on one resource: what, which resource, how, and how much.
type Limit = (Amount, String, ListOp, Option<u64>);

/// `cpu=4,mem=1G,gres/gpu=-1`: each resource with what to do to its limit.
fn resources(key: &str, amount: Amount, op: ListOp, value: &str) -> Result<Vec<Limit>, String> {
    let each = value.split(',').filter(|v| !v.trim().is_empty());
    each.map(|one| {
        let (name, count) = one.split_once('=').ok_or_else(|| bad(key, value))?;
        let name = resource(name.trim());
        let count = one_resource(key, amount, &name, count.trim())?;
        Ok((amount, name, op, count))
    })
    .collect()
}

/// The amount of one resource: memory in MB unless it has a unit, anything else a number,
/// which may end in `K`, `M` or `G`.
fn one_resource(key: &str, amount: Amount, name: &str, value: &str) -> Result<Option<u64>, String> {
    if value == "-1" {
        return Ok(None);
    }
    // In a resource-minute field a lone lowercase m means minutes.
    // An uppercase M retains the binary multiplier. Keep bare u64 totals.
    let timed = matches!(
        amount,
        Amount::GrpTresMins
            | Amount::GrpTresRunMins
            | Amount::MaxTresMinsPj
            | Amount::MaxTresRunMinsPu
            | Amount::MaxTresRunMinsPa
    );
    let multiplier = value
        .strip_suffix('M')
        .is_some_and(|v| v.bytes().all(|c| c.is_ascii_digit() || c == b'.'));
    if timed
        && !multiplier
        && let Some(n) = grammar::minute_count(value)
    {
        return Ok(Some(n));
    }
    if name == "mem" {
        let mb = grammar::memory_mb(value).map_err(|_| bad(key, value))?;
        return Ok(Some(mb));
    }
    let (digits, shift) = match value.chars().last().map(|c| c.to_ascii_uppercase()) {
        Some('K') => (&value[..value.len() - 1], 10),
        Some('M') => (&value[..value.len() - 1], 20),
        Some('G') => (&value[..value.len() - 1], 30),
        _ => (value, 0),
    };
    let count: Option<u64> = digits.parse().ok();
    let count = count.and_then(|c| c.checked_mul(1 << shift));
    count.map(Some).ok_or_else(|| bad(key, value))
}

/// The bits of the flags of a QOS named in a list.
fn qos_flags(value: &str) -> Result<u32, String> {
    if value == "-1" {
        return Ok(0);
    }
    names(value).iter().try_fold(0, |mask, name| {
        let found = (QosFlags::NAMED.iter()).find(|(_, n)| n.eq_ignore_ascii_case(name));
        let (flag, _) = found.ok_or_else(|| format!("Unknown QOS flag '{name}'"))?;
        Ok(mask | flag.0)
    })
}

fn preempt_mode(value: &str) -> Result<Option<PreemptMode>, String> {
    if value == "-1" {
        return Ok(None);
    }
    let mut mode = PreemptMode::default();
    for name in names(value) {
        match name.as_str() {
            "cluster" => mode.action = Preempted::Cluster,
            "cancel" => mode.action = Preempted::Cancel,
            "requeue" => mode.action = Preempted::Requeue,
            "suspend" => mode.action = Preempted::Suspend,
            "gang" => mode.gang = true,
            "within" => mode.within = true,
            _ => return Err(bad("PreemptMode", value)),
        }
    }
    Ok(Some(mode))
}

fn admin(value: &str) -> Result<Admin, String> {
    let admin = among(
        value,
        &[
            ("none", 1, Admin::None),
            ("operator", 1, Admin::Operator),
            ("administrator", 1, Admin::Administrator),
            ("superuser", 1, Admin::Administrator),
        ],
    );
    admin.ok_or_else(|| bad("AdminLevel", value))
}

/// Takes one setting of `set`, or of `add`, into `into`.
pub(super) fn setting(into: &mut Settings, key_word: &str, item: &Item) -> Result<(), String> {
    let (value, op) = (item.value.as_str(), item.op);
    let text = || (!value.is_empty()).then(|| value.to_ascii_lowercase());
    match key(key_word)? {
        Key::Description => into.description = Some(value.to_ascii_lowercase()),
        Key::Organization => into.organization = Some(value.to_ascii_lowercase()),
        Key::Parent => into.parent = text(),
        Key::DefaultAccount => into.default_account = text(),
        Key::NewName => into.new_name = text(),
        Key::AdminLevel => into.admin = Some(admin(value)?),
        Key::Flags => flags(into, op, value)?,
        Key::Shares => {
            let shares = match value.to_ascii_lowercase().as_str() {
                "parent" | "2147483647" => Some(Shares::Parent),
                "-1" => None,
                _ => {
                    // exhaustive-ok: matching &str shares value; numeric count parsed in fallback
                    let n = value.parse().map_err(|_| bad(key_word, value))?;
                    Some(Shares::Count(n))
                }
            };
            into.shares = Some(shares);
        }
        Key::Priority => {
            let priority = number(key_word, value)?;
            let fits = |p| u32::try_from(p).map_err(|_| bad(key_word, value));
            into.priority = Some(priority.map(fits).transpose()?);
        }
        Key::DefaultQos => {
            let name = (value != "-1").then(text).flatten();
            into.default_qos = Some(name);
        }
        Key::Qos => {
            let listed = if value == "-1" {
                Vec::new()
            } else {
                names(value)
            };
            into.qos.push((op, listed));
        }
        Key::Preempt => {
            let listed = if value == "-1" {
                Vec::new()
            } else {
                names(value)
            };
            into.preempt.push((op, listed));
        }
        Key::UsageFactor => into.usage_factor = Some(millionths(key_word, value)?),
        Key::UsageThreshold => into.usage_threshold = Some(millionths(key_word, value)?),
        Key::LimitFactor => into.limit_factor = Some(millionths(key_word, value)?),
        Key::GraceTime => {
            let secs = if value == "-1" {
                None
            } else {
                Some(grammar::seconds(value).ok_or_else(|| bad(key_word, value))?)
            };
            let fits = |s| u32::try_from(s).map_err(|_| bad(key_word, value));
            into.grace_secs = Some(secs.map(fits).transpose()?);
        }
        Key::PreemptMode => into.preempt_mode = Some(preempt_mode(value)?),
        Key::PreemptExemptTime => {
            let mins = minutes(key_word, value)?;
            let secs = |m: u64| u32::try_from(m * 60).map_err(|_| bad(key_word, value));
            into.preempt_exempt_secs = Some(mins.map(secs).transpose()?);
        }
        Key::RawUsage => {
            if value != "0" {
                return Err("Usage can only be set to 0".to_owned());
            }
            into.reset_usage = true;
        }
        Key::Count(count) => {
            let n = if count == Count::GrpWall || count == Count::MaxWall {
                minutes(key_word, value)?
            } else {
                number(key_word, value)?
            };
            into.counts.push((count, n));
        }
        Key::Tres(amount) => into.tres.extend(resources(key_word, amount, op, value)?),
        Key::One(amount, name) => {
            let n = one_resource(key_word, amount, name, value)?;
            into.tres.push((amount, name.to_owned(), op, n));
        }
        Key::Server => into.server = text(),
        Key::ServerType => into.server_type = text(),
        Key::ResourceCount => {
            let count = number(key_word, value)?;
            let fits = |c| u32::try_from(c).map_err(|_| bad(key_word, value));
            into.count = Some(count.map(fits).transpose()?);
        }
        Key::Allowed => {
            let allowed = number(key_word, value)?;
            let fits = |a: u64| {
                u8::try_from(a)
                    .ok()
                    .filter(|&n| n <= 100)
                    .ok_or_else(|| bad(key_word, value))
            };
            into.allowed = Some(allowed.map(fits).transpose()?);
        }
        Key::Type => {
            let kind = match value.to_ascii_lowercase().as_str() {
                "license" | "licenses" => ResourceType::License,
                _ => return Err(bad(key_word, value)), // exhaustive-ok: matching &str resource type name; unknown values rejected
            };
            into.resource_type = Some(kind);
        }
        Key::Names | Key::Accounts | Key::Users | Key::Clusters | Key::Partitions => {
            return Err(format!("Unknown option: {key_word}={value}"));
        }
        Key::Format => return Err(format!("Unknown option: {key_word}={value}")),
    }
    Ok(())
}

/// `Flags=` of a QOS, or `UsersAreCoords` of an account.
fn flags(into: &mut Settings, op: ListOp, value: &str) -> Result<(), String> {
    let lower = value.to_ascii_lowercase();
    if lower == "usersarecoords" {
        into.users_are_coords = Some(op != ListOp::Remove);
    } else if lower == "nousersarecoords" {
        into.users_are_coords = Some(false);
    } else {
        into.flags.push((op, qos_flags(value)?));
    }
    Ok(())
}

#[cfg(test)]
mod tests;
