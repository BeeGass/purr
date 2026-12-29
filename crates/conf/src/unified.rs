//! Schema 1. Feed typed TOML tables directly into the same semantic readers as
//! the compatibility files. Values never pass through Include, quoting or expansion
//! of another setting. The table, not a user-controlled key, selects the reader.

use std::collections::{BTreeMap, HashSet};
use std::io::Read;
use std::path::Path;

use purr_core::cluster::ClusterConfig;
use purr_core::spec::MemReq;
use serde::Deserialize;

use crate::ConfError;
use crate::syntax::{Line, MAX_FILE, Place};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Document {
    schema: u32,
    cluster: Row,
    nodes: Vec<Row>,
    partitions: Vec<Row>,
    #[serde(default)]
    node_sets: Vec<Row>,
    #[serde(default)]
    down: Vec<Row>,
    #[serde(default)]
    gres: Vec<Row>,
    #[serde(default)]
    topology: Vec<Row>,
    #[serde(default)]
    cgroup: Row,
    #[serde(default)]
    purr: Row,
    #[serde(default)]
    container: Row,
    #[serde(default)]
    sharing: Vec<Row>,
    #[serde(default)]
    budgets: Vec<Row>,
    #[serde(default)]
    credits: Vec<Row>,
    #[serde(default)]
    hardware_profiles: Vec<Row>,
    #[serde(default)]
    cxl_pools: Vec<Row>,
    #[serde(default)]
    gpu_scrubs: Vec<Row>,
    #[serde(default)]
    tenants: Vec<Row>,
    #[serde(default)]
    soak: Vec<Row>,
    #[serde(default)]
    federation: Vec<Row>,
    #[serde(default)]
    peers: Vec<Row>,
    #[serde(default)]
    plugins: Vec<Row>,
}

type Row = BTreeMap<String, toml::Spanned<Value>>;

#[derive(Deserialize)]
#[serde(untagged)]
enum Value {
    Flag(bool),
    Integer(i64),
    Decimal(f64),
    Text(String),
    List(Vec<String>),
}

impl Value {
    fn setting(self, key: &str, table: &str, place: &Place) -> Result<String, ConfError> {
        let wrong = |what: &str| place.error(format!("{key} needs {what} in [{table}]"));
        let low = key.to_ascii_lowercase();
        let field = low.as_str();
        let flag = matches!(
            field,
            "jobrequeue"
                | "allowspecresourcesusage"
                | "killonbadexit"
                | "priorityfavorsmall"
                | "default"
                | "hidden"
                | "rootonly"
                | "reqresv"
                | "lln"
                | "constraincores"
                | "constrainramspace"
                | "constrainswapspace"
                | "constraindevices"
                | "privatetmp"
                | "enforceshards"
                | "autobasepath"
                | "entirestepinns"
                | "requirescope"
                | "spare"
                | "lend"
                | "compact"
                | "gpupairing"
                | "balancefabric"
                | "learnpower"
                | "keepevents"
                | "tracephases"
                | "requiretenant"
                | "soak"
        ) || (table == "container" && field == "shared");
        let number = matches!(
            field,
            "cpus"
                | "corespeccount"
                | "procs"
                | "sockets"
                | "boards"
                | "socketsperboard"
                | "corespersocket"
                | "threadspercore"
                | "realmemory"
                | "memspeclimit"
                | "tmpdisk"
                | "weight"
                | "slurmctldport"
                | "slurmdport"
                | "minnodes"
                | "priority"
                | "prioritytier"
                | "priorityjobfactor"
                | "firstjobid"
                | "maxjobcount"
                | "maxarraysize"
                | "minjobage"
                | "killwait"
                | "slurmdtimeout"
                | "returntoservice"
                | "maxbatchrequeue"
                | "healthcheckinterval"
                | "unkillablesteptimeout"
                | "linkspeed"
                | "launchtree"
                | "slowlaunchms"
                | "slowfencems"
                | "slowclockmhz"
                | "credits"
                | "cpurate"
                | "gpurate"
                | "cheappercent"
                | "peers"
                | "rounds"
                | "maxcelsius"
                | "mpsuid"
                | "mpspercent"
                | "mpsmaxbusy"
                | "cpuwatts"
                | "gpuwatts"
                | "peakcpuwatts"
                | "peakgpuwatts"
                | "slices"
                | "uidbase"
                | "uidcount"
        );
        let list = matches!(
            field,
            "grestypes"
                | "gres"
                | "nodelist"
                | "nodes"
                | "nodename"
                | "downnodes"
                | "nodeaddr"
                | "nodehostname"
                | "feature"
                | "features"
                | "file"
                | "multiplefiles"
                | "switches"
                | "sites"
                | "blocksizes"
                | "dirs"
                | "partition"
                | "partitions"
                | "hooks"
                | "licenses"
                | "allowgroups"
                | "allowaccounts"
                | "denyaccounts"
                | "allowqos"
                | "denyqos"
                | "taskplugin"
                | "jobsubmitplugins"
                | "clifilterplugins"
                | "requeueexit"
                | "requeueexithold"
                | "accountingstorageenforce"
                | "priorityflags"
                | "schedulerparameters"
                | "selecttypeparameters"
                | "authalttypes"
                | "authaltparameters"
        );
        let valid = |s: &str| !s.trim().is_empty() && !s.chars().any(char::is_control);
        match self {
            Self::Flag(b) if flag => Ok(b.to_string()),
            _ if flag => Err(wrong("a boolean")),
            Self::Integer(n)
                if n >= 0
                    && (number
                        || matches!(
                            field,
                            "port"
                                | "watts"
                                | "defaultwatts"
                                | "iomibps"
                                | "defaultiomibps"
                                | "networkmbps"
                                | "defaultnetworkmbps"
                                | "metadataops"
                                | "defaultmetadataops"
                                | "nvmemib"
                                | "defaultnvmemib"
                                | "memorymib"
                                | "minfreemib"
                                | "heatseconds"
                                | "timeoutseconds"
                                | "intervalseconds"
                                | "leaseseconds"
                                | "attachmib"
                                | "mpsmemory"
                                | "count"
                                | "maxnodes"
                                | "overtimelimit"
                                | "gracetime"
                                | "defmempernode"
                                | "defmempercpu"
                                | "defmempergpu"
                                | "maxmempercpu"
                                | "maxmempernode"
                                | "timeout"
                                | "undowindow"
                                | "sampleinterval"
                                | "lendafter"
                                | "allowedramspace"
                                | "allowedswapspace"
                                | "sparebelow"
                                | "sparemargin"
                                | "maxtime"
                                | "defaulttime"
                                | "priorityweightage"
                                | "priorityweightfairshare"
                                | "priorityweightqos"
                                | "priorityweightassoc"
                                | "priorityweightjobsize"
                                | "priorityweightpartition"
                                | "fairsharedampeningfactor"
                                | "jobacctgatherfrequency"
                        )) =>
            {
                Ok(n.to_string())
            }
            _ if number => Err(wrong("a nonnegative integer")),
            Self::Decimal(n)
                if n.is_finite() && matches!(field, "allowedramspace" | "allowedswapspace") =>
            {
                Ok(n.to_string())
            }
            Self::Text(s) if valid(&s) => Ok(s),
            Self::List(v) if list && !v.is_empty() && v.iter().all(|s| valid(s)) => Ok(v.join(",")),
            _ => Err(wrong("a compatible, nonempty value")),
        }
    }
}

/// Aliases cannot specify the same setting twice, even with other capitalization.
fn canonical(key: &str) -> &str {
    match key {
        "controlmachine" => "slurmctldhost",
        "controladdr" => "slurmctldaddr",
        "procs" => "cpus",
        "socketsperboard" => "sockets",
        "features" => "feature",
        "jobcontainertype" => "namespacetype",
        "multiplefiles" => "file",
        _ => key,
    }
}

#[derive(Default)]
pub(crate) struct Tables(BTreeMap<&'static str, Vec<Line>>, pub(crate) String);

impl Tables {
    pub(crate) fn take(&mut self, name: &str) -> Vec<Line> {
        self.0.remove(name).unwrap_or_default()
    }

    pub(crate) fn validate(&self, start: &Place, c: &ClusterConfig) -> Result<(), ConfError> {
        // The compatibility reader conditionally visits these companion files.
        for (name, lines) in &self.0 {
            if let Some(line) = lines.first() {
                let why = if *name == "topology.conf" {
                    "[[topology]] requires TopologyPlugin = \"topology/tree\" or \"topology/block\""
                } else {
                    "[container] requires PrivateTmp = true or the tmpfs plugin"
                };
                return Err(line.place.error(why));
            }
        }
        let valid_name = |name: &str| {
            !name.is_empty()
                && !name.starts_with('.')
                && name
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"_-.".contains(&c))
        };
        if !valid_name(&c.name)
            || c.nodes.iter().any(|n| !valid_name(&n.name))
            || c.partitions.iter().any(|p| !valid_name(&p.name))
        {
            return Err(start.error("invalid cluster, node or partition name"));
        }
        if c.nodes.iter().any(|n| n.port == 0) {
            return Err(start.error("a node port cannot be zero"));
        }
        if c.gres_types.iter().collect::<HashSet<_>>().len() != c.gres_types.len() {
            return Err(start.error("GresTypes contains duplicate resources"));
        }
        let memory: BTreeMap<_, _> = c.nodes.iter().map(|n| (&n.name, n.mem_mb)).collect();
        for p in &c.partitions {
            let error = |s: &str| start.error(format!("partition {}: {s}", p.name));
            if p.nodes.is_empty()
                || p.min_nodes as usize > p.nodes.len()
                || p.max_nodes.is_some_and(|max| max < p.min_nodes.max(1))
            {
                return Err(error("Nodes, MinNodes and MaxNodes allow no job"));
            }
            let def = p.def_mem.or(c.params.def_mem);
            let max = p.max_mem.or(c.params.max_mem);
            match (def, max) {
                (Some(MemReq::PerNode(d)), Some(MemReq::PerNode(m)))
                | (Some(MemReq::PerCpu(d)), Some(MemReq::PerCpu(m) | MemReq::PerNode(m)))
                    if d > m =>
                {
                    return Err(error("default memory exceeds the maximum"));
                }
                _ => {}
            }
            if let Some(MemReq::PerNode(d) | MemReq::PerCpu(d)) = def {
                let available = p
                    .nodes
                    .iter()
                    .filter(|n| memory.get(*n).is_some_and(|m| *m >= d))
                    .count();
                if available < p.min_nodes.max(1) as usize {
                    return Err(error("default memory exceeds available memory"));
                }
            }
        }
        Ok(())
    }
}

struct Locations {
    source: Place,
    newlines: Vec<usize>,
}

impl Locations {
    fn at(&self, offset: usize) -> Place {
        Place {
            file: self.source.file.clone(),
            line: 1 + self.newlines.partition_point(|n| *n < offset),
        }
    }

    fn fill(
        &self,
        tables: &mut Tables,
        filename: &'static str,
        table: &str,
        id: &str,
        rows: Vec<Row>,
    ) -> Result<(), ConfError> {
        let out = tables.0.entry(filename).or_default();
        let scalar = matches!(table, "cluster" | "cgroup" | "container" | "purr");
        let mut declared = HashSet::new();
        for row in rows {
            let mut seen = HashSet::new();
            let mut pairs = Vec::new();
            let mut place = None;
            for (key, v) in row {
                let at = self.at(v.span().start);
                let low = key.to_ascii_lowercase();
                let k = low.as_str();
                if !seen.insert(canonical(k).to_owned()) {
                    return Err(at.error(format!("duplicate setting {key}")));
                }
                if !key.bytes().all(|c| c.is_ascii_alphanumeric())
                    || key.is_empty()
                    || (scalar
                        && matches!(
                            k,
                            "nodename"
                                | "partitionname"
                                | "nodeset"
                                | "downnodes"
                                | "peercluster"
                                | "partition"
                                | "plugin"
                                | "budget"
                                | "soak"
                                | "hardwareprofile"
                                | "cxlpool"
                                | "gpuscrub"
                                | "tenant"
                                | "credits"
                                | "federation"
                                | "include"
                        ))
                    || (table == "down" && !matches!(k, "downnodes" | "state" | "reason"))
                    || (table == "node_sets" && !matches!(k, "nodeset" | "nodes" | "feature"))
                {
                    return Err(at.error(format!("{key} is not a setting in [{table}]")));
                }
                let text = v.into_inner().setting(&key, table, &at)?;
                if scalar {
                    out.push(Line {
                        place: at,
                        pairs: vec![(key, text)],
                    });
                } else {
                    if k == id {
                        if matches!(k, "nodename" | "partitionname")
                            && text.eq_ignore_ascii_case("default")
                        {
                            return Err(at.error(
                                "write each node or partition explicitly instead of DEFAULT",
                            ));
                        }
                        if table == "sharing"
                            && text
                                .split(',')
                                .any(|name| !declared.insert(name.trim().to_owned()))
                        {
                            return Err(at.error("multiple sharing rules for one partition"));
                        }
                        place = Some(at);
                    } else if place.is_none() {
                        place = Some(at);
                    }
                    pairs.push((key, text));
                }
            }
            if scalar {
                continue;
            }
            let place = place.unwrap_or_else(|| self.source.clone());
            if id.is_empty() {
                let kinds: &[&str] = match table {
                    "gres" => &["name", "autodetect"],
                    _ => &["switchname", "blockname", "blocksizes"],
                };
                if kinds.iter().filter(|k| seen.contains(**k)).count() != 1 {
                    return Err(
                        place.error(format!("[[{table}]] requires one of {}", kinds.join(", ")))
                    );
                }
                if (seen.contains("autodetect") || seen.contains("blocksizes")) && seen.len() != 1 {
                    return Err(place.error("AutoDetect and BlockSizes need their own table"));
                }
            } else {
                let pos = pairs
                    .iter()
                    .position(|(k, _)| k.eq_ignore_ascii_case(id))
                    .ok_or_else(|| place.error(format!("[[{table}]] requires {id}")))?;
                pairs.swap(0, pos);
                if table == "plugins"
                    && let Some(i) = pairs
                        .iter()
                        .position(|(k, _)| k.eq_ignore_ascii_case("option"))
                {
                    pairs.swap(1, i);
                }
            }
            out.push(Line { place, pairs });
        }
        Ok(())
    }
}

/// Read just this file. Neither TOML nor a failed parse falls back to legacy configuration.
pub(crate) fn read(path: &Path) -> Result<Option<Tables>, ConfError> {
    if !path
        .extension()
        .is_some_and(|s| s.eq_ignore_ascii_case("toml"))
    {
        return Ok(None);
    }
    let source = Place {
        file: path.to_owned().into(),
        line: 0,
    };
    let mut text = String::new();
    std::fs::File::open(path)
        .and_then(|f| f.take(MAX_FILE + 1).read_to_string(&mut text))
        .map_err(|e| source.error(e.to_string()))?;
    if text.len() as u64 > MAX_FILE {
        return Err(source.error("the configuration is too large"));
    }
    let loc = Locations {
        source,
        newlines: text.match_indices('\n').map(|(i, _)| i).collect(),
    };
    let doc: Document = toml::from_str(&text)
        .map_err(|e| loc.at(e.span().map_or(0, |s| s.start)).error(e.message()))?;
    if doc.schema != 1 {
        return Err(loc
            .source
            .error("unsupported configuration schema, expected schema = 1"));
    }
    let mut t = Tables(BTreeMap::new(), text);
    for (file, name, key, rows) in [
        ("slurm.conf", "cluster", "", vec![doc.cluster]),
        ("slurm.conf", "nodes", "nodename", doc.nodes),
        ("slurm.conf", "partitions", "partitionname", doc.partitions),
        ("slurm.conf", "node_sets", "nodeset", doc.node_sets),
        ("slurm.conf", "down", "downnodes", doc.down),
        ("topology.conf", "topology", "", doc.topology),
        ("gres.conf", "gres", "", doc.gres),
        ("cgroup.conf", "cgroup", "", vec![doc.cgroup]),
        ("job_container.conf", "container", "", vec![doc.container]),
        ("purr.conf", "purr", "", vec![doc.purr]),
        ("purr.conf", "sharing", "partition", doc.sharing),
        ("purr.conf", "budgets", "budget", doc.budgets),
        ("purr.conf", "credits", "credits", doc.credits),
        (
            "purr.conf",
            "hardware_profiles",
            "hardwareprofile",
            doc.hardware_profiles,
        ),
        ("purr.conf", "cxl_pools", "cxlpool", doc.cxl_pools),
        ("purr.conf", "gpu_scrubs", "gpuscrub", doc.gpu_scrubs),
        ("purr.conf", "soak", "soak", doc.soak),
        ("purr.conf", "tenants", "tenant", doc.tenants),
        ("purr.conf", "federation", "federation", doc.federation),
        ("purr.conf", "peers", "peercluster", doc.peers),
        ("purr.conf", "plugins", "plugin", doc.plugins),
    ] {
        loc.fill(&mut t, file, name, key, rows)?;
    }
    Ok(Some(t))
}
