//! `NodeName`, `DownNodes`, `NodeSet` and `PartitionName` lines.

use std::collections::{BTreeMap, HashSet};

use purr_core::cluster::{NodeAdmin, NodeConfig, PartitionConfig, PartitionState};
use purr_core::hostlist;
use purr_core::spec::{GresReq, MemReq, Per};
use purr_sys::user;

use crate::load::{Builder, Field, list};
use crate::syntax::{Line, Place};
use crate::{ConfError, accounting, grammar, settings};

/// Slurm's own limit, and well past anything this has to handle.
const MAX_NODES: usize = 65_536;

/// A node, with what `gres.conf` still has to say about its resources.
pub(crate) struct Node {
    pub(crate) config: NodeConfig,
    /// `Gres=` of `slurm.conf`.
    pub(crate) gres: Vec<GresReq>,
    pub(crate) place: Place,
}

/// The settings of one line on top of the `DEFAULT` lines before it, by lower-case key.
#[derive(Clone, Default)]
struct Settings(BTreeMap<String, (String, String, Place)>);

impl Settings {
    fn add(&mut self, line: &Line) {
        for (key, text) in &line.pairs {
            let entry = (key.clone(), text.clone(), line.place.clone());
            self.0.insert(key.to_ascii_lowercase(), entry);
        }
    }

    fn get(&self, key: &str) -> Option<Field<'_>> {
        let (key, text, place) = self.0.get(key)?;
        Some(Field { place, key, text })
    }

    fn fields(&self) -> impl Iterator<Item = (&str, Field<'_>)> {
        self.0.iter().map(|(low, (key, text, place))| {
            let field = Field { place, key, text };
            (low.as_str(), field)
        })
    }

    /// A count that must not be zero.
    fn count(&self, key: &str) -> Result<Option<u32>, ConfError> {
        let read = |f: Field<'_>| match f.number() {
            Ok(0) => Err(f.wrong()),
            other => other,
        };
        self.get(key).map(read).transpose()
    }
}

/// Walks the lines that start with `key`, handing each one that is not `DEFAULT` to `each`
/// together with its name and settings.
fn with_defaults(
    lines: &[Line],
    mut each: impl FnMut(&str, &Settings, &Place) -> Result<(), ConfError>,
) -> Result<(), ConfError> {
    let mut defaults = Settings::default();
    for line in lines {
        let Some((_, name)) = line.pairs.first() else {
            continue;
        };
        if name.eq_ignore_ascii_case("DEFAULT") {
            defaults.add(line);
        } else {
            let mut settings = defaults.clone();
            settings.add(line);
            each(name, &settings, &line.place)?;
        }
    }
    Ok(())
}

fn expand(f: Field<'_>) -> Result<Vec<String>, ConfError> {
    hostlist::expand(f.text).ok_or_else(|| f.wrong())
}

/// Sockets, cores per socket and threads per core, however they were written.
fn topology(b: &mut Builder, set: &Settings, place: &Place) -> Result<[u16; 3], ConfError> {
    let boards = set.count("boards")?.unwrap_or(1);
    let threads = set.count("threadspercore")?;
    let cores = set.count("corespersocket")?;
    let per_board = set.count("sockets")?.or(set.count("socketsperboard")?);
    let sockets = per_board.map(|n| n.saturating_mul(boards));
    let cpus = set.count("cpus")?.or(set.count("procs")?);

    let t = threads.unwrap_or(1);
    let (sockets, cores, mut t) = match (sockets, cores, cpus) {
        (None, None, Some(n)) => (boards, n / boards.saturating_mul(t), t),
        (None, Some(c), Some(n)) => (n / c.saturating_mul(t), c, t),
        (Some(s), None, Some(n)) => (s, n / s.saturating_mul(t), t),
        (s, c, _) => (s.unwrap_or(boards), c.unwrap_or(1), t),
    };
    if let Some(f) = set.get("cpus").or_else(|| set.get("procs")) {
        let in_cores = sockets.saturating_mul(cores);
        let n = cpus.unwrap_or_default();
        if !b.strict && n == in_cores {
            // Only whole cores are to be handed out.
            t = 1;
        } else if n != in_cores.saturating_mul(t) {
            let why = "does not match the sockets, cores and threads, which are used";
            b.notice(f.place, f.key, true, why);
        }
    }
    let narrow = |n: u32| u16::try_from(n).ok().filter(|n| *n > 0);
    match (narrow(sockets), narrow(cores), narrow(t)) {
        (Some(s), Some(c), Some(t)) => Ok([s, c, t]),
        _ => Err(place.error("the processor counts of this node make no sense")),
    }
}

/// Drops the `(S:0-1)` socket notes that `scontrol` prints and some files repeat.
fn without_sockets(text: &str) -> String {
    let mut depth = 0_i32;
    let outside = |c: &char| {
        depth += i32::from(*c == '(') - i32::from(*c == ')');
        depth == 0 && *c != ')'
    };
    text.chars().filter(outside).collect()
}

/// `Gres=name[:type][:no_consume]:count,...`
fn node_gres(b: &mut Builder, f: Field<'_>) -> Result<Vec<GresReq>, ConfError> {
    let text = without_sockets(f.text);
    let endless: Vec<&str> = text
        .split(',')
        .filter(|item| item.contains(":no_consume"))
        .filter_map(|item| item.split(':').next())
        .collect();
    let plain = text.replace(":no_consume", "");
    let mut out = grammar::gres(&plain, Per::Node).map_err(|_| f.wrong())?;
    for g in out
        .iter_mut()
        .filter(|g| endless.contains(&g.kind.as_str()))
    {
        g.count = u32::MAX;
        let why = "no_consume resources are counted as plentiful instead";
        b.notice(f.place, f.key, false, why);
    }
    Ok(out)
}

fn admin(f: Field<'_>, b: &mut Builder) -> Result<NodeAdmin, ConfError> {
    Ok(match f.text.to_ascii_uppercase().as_str() {
        "UNKNOWN" | "IDLE" => NodeAdmin::Up,
        "DOWN" => NodeAdmin::Down,
        "SOAK" => NodeAdmin::Soak,
        "QUARANTINE" => NodeAdmin::Quarantine,
        "DRAIN" | "FAIL" | "FAILING" => NodeAdmin::Drain,
        "FUTURE" | "CLOUD" => {
            let why = "future and cloud nodes are not supported; the node is down";
            b.notice(f.place, f.key, true, why);
            NodeAdmin::Down
        }
        _ => return Err(f.wrong()),
    })
}

/// Resolve abstract logical CPU IDs to distinct physical cores. Retain
/// list order for a job that overrides the size of the site's reservation.
fn specialized(
    s: &Settings,
    node: &NodeConfig,
    first: bool,
    place: &Place,
) -> Result<Vec<u32>, ConfError> {
    let (count, list) = (s.get("corespeccount"), s.get("cpuspeclist"));
    if count.is_none() && list.is_none() {
        return Ok(Vec::new());
    }
    if count.is_some() && list.is_some() {
        return Err(place.error("CoreSpecCount and CpuSpecList are mutually exclusive"));
    }
    let threads = u32::from(node.threads_per_core);
    let total = node
        .cores()
        .checked_mul(threads)
        .filter(|n| *n <= 65_536)
        .ok_or_else(|| {
            place.error("CPU specialization needs at most 65536 logical processors per node")
        })?;
    let mut cores = Vec::new();
    if let Some(f) = count {
        let n: u32 = f.number()?;
        if n >= node.cores() {
            return Err(f.wrong());
        }
        for rank in 0..n {
            cores.push(
                purr_core::specialization::core_at(
                    node.sockets,
                    node.cores_per_socket,
                    first,
                    rank,
                )
                .ok_or_else(|| f.wrong())?,
            );
        }
    }
    if let Some(f) = list {
        let mut seen = HashSet::new();
        let mut expanded = 0u32;
        for span in f.text.split(',') {
            let (a, b) = span.split_once('-').unwrap_or((span, span));
            let lower = a.parse::<u32>().map_err(|_| f.wrong())?;
            let upper = b.parse::<u32>().map_err(|_| f.wrong())?;
            if upper >= total || lower > upper {
                return Err(f.wrong());
            }
            expanded = expanded.saturating_add(upper - lower + 1);
            if expanded > 65_536 {
                return Err(f.wrong());
            }
            for cpu in lower..=upper {
                let core = cpu / threads;
                if seen.insert(core) {
                    cores.push(core);
                }
            }
        }
        if cores.len() >= node.cores() as usize {
            return Err(f.wrong());
        }
    }
    Ok(cores)
}

/// Everything a `NodeName` line says about each of its nodes.
fn node(b: &mut Builder, s: &Settings, place: &Place) -> Result<Node, ConfError> {
    let [sockets, cores_per_socket, threads_per_core] = topology(b, s, place)?;
    let mut config = NodeConfig::simple("", 1, 1, 1);
    (
        config.sockets,
        config.cores_per_socket,
        config.threads_per_core,
    ) = (sockets, cores_per_socket, threads_per_core);
    config.specialized = specialized(s, &config, b.cluster.params.spec_cores_first, place)?;
    let mut gres = Vec::new();
    let mut held_back = 0;
    let mut memory = None;
    for (key, f) in s.fields() {
        match key {
            "realmemory" => memory = Some(f.mib()?),
            "memspeclimit" => {
                held_back = f.mib()?;
                if !b.strict {
                    let why = "this much of RealMemory is not offered to jobs";
                    b.notice(f.place, f.key, false, why);
                }
            }
            "tmpdisk" => config.tmp_mb = f.mib()?,
            "weight" => config.weight = f.number()?,
            "features" | "feature" => config.features = list(f.text),
            "gres" => gres = node_gres(b, f)?,
            "state" => config.initial = admin(f, b)?,
            "reason" => config.reason = Some(f.text.to_owned()),
            // Read elsewhere.
            "nodename" | "nodehostname" | "nodeaddr" | "port" | "cpus" | "procs" | "boards"
            | "sockets" | "socketsperboard" | "corespersocket" | "threadspercore"
            | "corespeccount" | "cpuspeclist" => {}
            _ => {
                let (severe, text) = settings::node(key);
                b.notice(f.place, f.key, severe, text);
            }
        }
    }
    if memory.is_none() {
        let why = "not set; the node is taken to have 1 MB";
        b.notice(place, "RealMemory", true, why);
    }
    config.mem_mb = if b.strict {
        let declared = s.count("cpus")?.or(s.count("procs")?);
        purr_core::cluster::node_capacity(
            [sockets, cores_per_socket, threads_per_core],
            declared, memory.unwrap_or(0), held_back,
        ).ok_or_else(|| place.error("CPU count must match the layout and fit u32, and RealMemory must exceed MemSpecLimit"))?
    } else {
        memory.unwrap_or(1).saturating_sub(held_back)
    };
    Ok(Node {
        config,
        gres,
        place: place.clone(),
    })
}

pub(crate) fn read(b: &mut Builder, lines: &[Line], down: &[Line]) -> Result<Vec<Node>, ConfError> {
    let mut out: Vec<Node> = Vec::new();
    let mut seen = HashSet::new();
    with_defaults(lines, |names, s, place| {
        let name_field = s
            .get("nodename")
            .ok_or_else(|| place.error("no node name"))?;
        if hostlist::magic(name_field.text) {
            return Err(place.error("NodeName declares nodes and cannot use wildcards"));
        }
        let names_list = expand(name_field)?;
        // A name, host name, address or port for each node, or one for all of them.
        let each = |key: &str, otherwise: &[String]| -> Result<Vec<String>, ConfError> {
            let Some(f) = s.get(key) else {
                return Ok(otherwise.to_vec());
            };
            let found = match key {
                "port" if !f.text.starts_with('[') => hostlist::expand(&format!("[{}]", f.text)),
                _ => hostlist::expand(f.text),
            };
            found
                .filter(|v| v.len() == 1 || v.len() == names_list.len())
                .ok_or_else(|| f.wrong())
        };
        let hostnames = each("nodehostname", &names_list)?;
        let addrs = each("nodeaddr", &hostnames)?;
        let ports = each("port", &[b.node_port.to_string()])?;
        if names_list.is_empty() || out.len() + names_list.len() > MAX_NODES {
            return Err(place.error(format!("\"{names}\" names no node, or too many")));
        }
        let base = node(b, s, place)?;
        for (i, name) in names_list.iter().enumerate() {
            if !seen.insert(name.clone()) {
                b.notice(place, name, true, "configured twice; the first line counts");
                continue;
            }
            let pick = |v: &[String]| v.get(i).or_else(|| v.first()).cloned().unwrap_or_default();
            let port = pick(&ports);
            let mut config = base.config.clone();
            config.name.clone_from(name);
            config.hostname = pick(&hostnames);
            config.addr = pick(&addrs);
            config.port = port
                .parse()
                .map_err(|_| place.error(format!("invalid Port: {port}")))?;
            out.push(Node {
                config,
                gres: base.gres.clone(),
                place: place.clone(),
            });
        }
        Ok(())
    })?;
    for line in down {
        down_nodes(b, line, &mut out)?;
    }
    Ok(out)
}

/// `DownNodes=list State=... Reason=...`
fn down_nodes(b: &mut Builder, line: &Line, nodes: &mut [Node]) -> Result<(), ConfError> {
    let mut s = Settings::default();
    s.add(line);
    let Some(names) = s.get("downnodes") else {
        return Ok(());
    };
    if hostlist::magic(names.text) {
        return Err(names
            .place
            .error("DownNodes requires explicit node names or ranges"));
    }
    let state = s.get("state").map(|f| admin(f, b)).transpose()?;
    let reason = s.get("reason").map(|f| f.text.to_owned());
    for name in expand(names)? {
        match nodes.iter_mut().find(|n| n.config.name == name) {
            Some(n) => {
                n.config.initial = state.unwrap_or(NodeAdmin::Down);
                n.config.reason.clone_from(&reason);
            }
            None => b.notice(&line.place, &name, false, "is not a configured node"),
        }
    }
    Ok(())
}

/// The nodes a partition names: `ALL`, node sets, or lists of nodes.
fn members(
    f: Field<'_>,
    nodes: &[NodeConfig],
    sets: &BTreeMap<String, Vec<String>>,
) -> Result<Vec<String>, ConfError> {
    if f.text.eq_ignore_ascii_case("ALL") {
        return Ok(nodes.iter().map(|n| n.name.clone()).collect());
    }
    let inventory: Vec<_> = nodes.iter().map(|n| n.name.as_str()).collect();
    let known: HashSet<_> = inventory.iter().copied().collect();
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for item in hostlist::patterns(f.text, MAX_NODES, false).ok_or_else(|| f.wrong())? {
        if let Some(set) = sets.get(&item) {
            for name in set {
                if seen.insert(name.clone()) {
                    out.push(name.clone());
                }
            }
        } else if !hostlist::magic(&item) && !known.contains(item.as_str()) {
            return Err(f.place.error(format!("{}: no node \"{item}\"", f.key)));
        } else if seen.insert(item.clone()) {
            out.push(item);
        }
    }
    if out.iter().any(|name| hostlist::magic(name)) {
        return hostlist::resolve("node", &out, &inventory).map_err(|why| f.place.error(why));
    }
    Ok(out)
}

fn node_sets(b: &mut Builder, lines: &[Line]) -> Result<BTreeMap<String, Vec<String>>, ConfError> {
    let mut sets = BTreeMap::new();
    for line in lines {
        let mut s = Settings::default();
        s.add(line);
        let Some(name) = s.get("nodeset").map(|f| f.text.to_owned()) else {
            continue;
        };
        let mut names = s
            .get("nodes")
            .map(|f| members(f, &b.cluster.nodes, &BTreeMap::new()))
            .transpose()?
            .unwrap_or_default();
        if let Some(feature) = s.get("feature") {
            let with = |n: &&NodeConfig| n.features.iter().any(|x| x == feature.text);
            let found = b.cluster.nodes.iter().filter(with);
            names.extend(found.map(|n| n.name.clone()));
        }
        if b.strict {
            if sets.contains_key(&name) {
                return Err(line.place.error(format!("duplicate NodeSet {name}")));
            }
            if names.is_empty()
                || names
                    .iter()
                    .any(|n| !b.cluster.nodes.iter().any(|known| n == &known.name))
            {
                return Err(line
                    .place
                    .error(format!("NodeSet {name} must name existing nodes")));
            }
        }
        sets.insert(name, names);
    }
    Ok(sets)
}

/// `AllowGroups`, as group ids. Nobody, rather than everybody, if none of them exists.
/// The names of accounts or QOS, which are kept in lower case; `nothing` stands for none.
fn names(f: Field<'_>, nothing: &str) -> Vec<String> {
    if f.text.eq_ignore_ascii_case(nothing) {
        return Vec::new();
    }
    list(f.text)
        .iter()
        .map(|n| n.to_ascii_lowercase())
        .collect()
}

fn groups(b: &mut Builder, f: Field<'_>) -> Vec<u32> {
    if f.text.eq_ignore_ascii_case("ALL") {
        return Vec::new();
    }
    let mut ids = Vec::new();
    for name in list(f.text) {
        match user::group_id(&name).or_else(|| name.parse().ok()) {
            Some(id) => ids.push(id),
            None => b.notice(f.place, &name, true, "no such group on this machine"),
        }
    }
    if ids.is_empty() {
        ids.push(u32::MAX);
    }
    ids
}

fn partition(
    b: &mut Builder,
    name: &str,
    s: &Settings,
    sets: &BTreeMap<String, Vec<String>>,
) -> Result<PartitionConfig, ConfError> {
    let mut p = PartitionConfig::simple(name, Vec::new());
    p.preempt = b.cluster.params.preempt_mode;
    p.preempt_gang = b.cluster.params.preempt_gang;
    p.default = false;
    for (key, f) in s.fields() {
        let unlimited =
            f.text.eq_ignore_ascii_case("unlimited") || f.text.eq_ignore_ascii_case("infinite");
        match key {
            "partitionname" => {}
            "nodes" => p.nodes = members(f, &b.cluster.nodes, sets)?,
            "default" => p.default = f.flag()?,
            "maxtime" => p.max_time = f.duration()?,
            "defaulttime" if f.text.eq_ignore_ascii_case("none") => p.default_time = None,
            "defaulttime" => p.default_time = Some(f.duration()?),
            "state" => {
                p.state = match f.text.to_ascii_uppercase().as_str() {
                    "UP" => PartitionState::Up,
                    "DOWN" => PartitionState::Down,
                    "DRAIN" => PartitionState::Drain,
                    "INACTIVE" => PartitionState::Inactive,
                    _ => return Err(f.wrong()),
                }
            }
            "defmempercpu" => Builder::mem(&mut p.def_mem, f, MemReq::PerCpu)?,
            "defmempernode" => Builder::mem(&mut p.def_mem, f, MemReq::PerNode)?,
            "defmempergpu" => Builder::mem(&mut p.def_mem, f, MemReq::PerGpu)?,
            "defcpupergpu" => {
                let n: u32 = f.number()?;
                p.def_cpu_per_gpu = (n > 0).then_some(n);
            }
            "overtimelimit" => p.over_time = Some(f.over_time()?),
            "maxmempercpu" => Builder::mem(&mut p.max_mem, f, MemReq::PerCpu)?,
            "maxmempernode" => Builder::mem(&mut p.max_mem, f, MemReq::PerNode)?,
            "minnodes" => p.min_nodes = f.number()?,
            "maxnodes" if unlimited => p.max_nodes = None,
            "maxnodes" => p.max_nodes = Some(f.number()?),
            // The setting the next two replaced.
            "priority" => (p.priority_tier, p.priority_factor) = (f.number()?, f.number()?),
            "prioritytier" => p.priority_tier = f.number()?,
            "preemptmode" => {
                let (mode, gang) = f.preempt_mode()?;
                p.preempt = mode;
                p.preempt_gang = gang;
            }
            "gracetime" => p.preempt_grace = f.seconds()?,
            "priorityjobfactor" => p.priority_factor = f.number()?,
            "oversubscribe" | "shared" => {
                let mode = f.text.split(':').next().unwrap_or_default();
                match mode.to_ascii_uppercase().as_str() {
                    "NO" => {}
                    "EXCLUSIVE" => p.exclusive = true,
                    "YES" => b.notice(f.place, f.key, false, "jobs never share a core"),
                    "FORCE" => {
                        let why = "jobs never share a core, so fewer run at once";
                        b.notice(f.place, f.key, true, why);
                    }
                    _ => return Err(f.wrong()),
                }
            }
            "hidden" => p.hidden = f.flag()?,
            "rootonly" => p.root_only = f.flag()?,
            "reqresv" => p.require_reservation = f.flag()?,
            "lln" => p.lln = f.flag()?,
            "allowgroups" => p.allow_gids = groups(b, f),
            "allowaccounts" => p.allow_accounts = names(f, "ALL"),
            "denyaccounts" => p.deny_accounts = names(f, "NONE"),
            "allowqos" => p.allow_qos = names(f, "ALL"),
            "denyqos" => p.deny_qos = names(f, "NONE"),
            "qos" => p.qos = names(f, "N/A").into_iter().next(),
            "tresbillingweights" => p.billing_weights = accounting::billing_weights(f)?,
            _ => {
                if let Some((severe, text)) = settings::partition(f.key, f.text) {
                    b.notice(f.place, f.key, severe, text);
                }
            }
        }
    }
    if b.cluster.params.preempt_type == purr_core::cluster::PreemptType::None {
        p.preempt = purr_core::cluster::Disposition::Off;
    }
    if let (Some(f), Some(default)) = (s.get("defaulttime"), p.default_time)
        && default > p.max_time
    {
        b.notice(f.place, f.key, false, "is above MaxTime");
    }
    Ok(p)
}

pub(crate) fn partitions(
    b: &mut Builder,
    lines: &[Line],
    set_lines: &[Line],
) -> Result<Vec<PartitionConfig>, ConfError> {
    let sets = node_sets(b, set_lines)?;
    let mut out: Vec<PartitionConfig> = Vec::new();
    with_defaults(lines, |name, s, place| {
        if hostlist::magic(name) {
            return Err(place.error("PartitionName declares a partition and cannot use wildcards"));
        }
        if out.iter().any(|p| p.name == name) {
            b.notice(place, name, true, "configured twice; the first line counts");
            return Ok(());
        }
        let p = partition(b, name, s, &sets)?;
        // The last partition marked as the default is it.
        if p.default {
            if b.strict && out.iter().any(|other| other.default) {
                return Err(place.error("only one partition can be the default"));
            }
            for other in &mut out {
                other.default = false;
            }
        }
        out.push(p);
        Ok(())
    })?;
    Ok(out)
}
