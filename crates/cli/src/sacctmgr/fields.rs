//! The columns of `sacctmgr show`: their names, headers and widths.

/// One column that can be shown.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Field {
    /// The name, in lower case; aliases lead to it.
    pub name: &'static str,
    pub header: &'static str,
    /// Right justified unless negative.
    pub width: i32,
}

macro_rules! fields {
    ($($name:literal, $header:literal, $width:literal;)*) => {
        const FIELDS: &[Field] = &[$(Field { name: $name, header: $header, width: $width }),*];
    };
}

fields! {
    "account", "Account", 10;
    "adminlevel", "Admin", 9;
    "classification", "Class", 9;
    "cluster", "Cluster", 10;
    "controlhost", "ControlHost", 15;
    "controlport", "ControlPort", 12;
    "coordinators", "Coord Accounts", 20;
    "count", "Count", 8;
    "defaultaccount", "Def Acct", 10;
    "defaultqos", "Def QOS", 9;
    "defaultwckey", "Def WCKey", 10;
    "description", "Descr", 20;
    "features", "Features", 20;
    "federation", "Federation", 10;
    "fedstate", "FedState", 12;
    "flags", "Flags", 20;
    "gracetime", "GraceTime", 10;
    "grpcpumins", "GrpCPUMins", 11;
    "grpcpurunmins", "GrpCPURunMins", 13;
    "grpcpus", "GrpCPUs", 8;
    "grpjobs", "GrpJobs", 7;
    "grpjobsaccrue", "GrpJobsAccrue", 13;
    "grpmem", "GrpMem", 7;
    "grpnodes", "GrpNodes", 8;
    "grpsubmit", "GrpSubmit", 9;
    "grptres", "GrpTRES", 13;
    "grptresmins", "GrpTRESMins", 13;
    "grptresrunmins", "GrpTRESRunMin", 13;
    "grpwall", "GrpWall", 11;
    "id", "ID", 6;
    "lineage", "Lineage", -20;
    "limitfactor", "LimitFactor", 11;
    "maxcpumins", "MaxCPUMins", 11;
    "maxcpus", "MaxCPUs", 8;
    "maxjobs", "MaxJobs", 7;
    "maxjobsaccrue", "MaxJobsAccrue", 13;
    "maxjobsaccruepa", "MaxJobsAccruePA", 15;
    "maxjobsaccruepu", "MaxJobsAccruePU", 15;
    "maxjobspa", "MaxJobsPA", 9;
    "maxjobspu", "MaxJobsPU", 9;
    "maxnodes", "MaxNodes", 8;
    "maxsubmit", "MaxSubmit", 9;
    "maxsubmitpa", "MaxSubmitPA", 11;
    "maxsubmitpu", "MaxSubmitPU", 11;
    "maxtres", "MaxTRES", 13;
    "maxtresmins", "MaxTRESMins", 13;
    "maxtrespa", "MaxTRESPA", 13;
    "maxtrespernode", "MaxTRESPerNode", 14;
    "maxtrespu", "MaxTRESPU", 13;
    "maxtresrunminspa", "MaxTRESRunMinsPA", 16;
    "maxtresrunminspu", "MaxTRESRunMinsPU", 16;
    "maxwall", "MaxWall", 11;
    "minpriothreshold", "MinPrioThres", 12;
    "mintres", "MinTRES", 13;
    "name", "Name", 10;
    "nodecount", "NodeCount", 9;
    "nodenames", "NodeName", -15;
    "organization", "Org", 20;
    "parentid", "ParentID", 8;
    "parentname", "ParentName", 10;
    "partition", "Partition", 10;
    "percentallowed", "PercentAllowed", 14;
    "preempt", "Preempt", 10;
    "preemptexempttime", "PreemptExemptTime", 19;
    "preemptmode", "PreemptMode", 11;
    "priority", "Priority", 10;
    "problem", "Problem", 40;
    "qos", "QOS", 20;
    "qosraw", "QOS_RAW", 10;
    "rpc", "RPC", 5;
    "server", "Server", 12;
    "servertype", "ServerType", 10;
    "share", "Share", 9;
    "tres", "TRES", 20;
    "type", "Type", 8;
    "usagefactor", "UsageFactor", 11;
    "usagethreshold", "UsageThres", 10;
    "user", "User", 10;
}

/// Other names that `format=` takes.
const ALIASES: &[(&str, &str)] = &[
    ("acct", "account"),
    ("admin", "adminlevel"),
    ("allowed", "percentallowed"),
    ("defqos", "defaultqos"),
    ("fairshare", "share"),
    ("grpsubmitjobs", "grpsubmit"),
    ("maxcpusperjob", "maxcpus"),
    ("maxnodesperjob", "maxnodes"),
    ("maxsubmitjobs", "maxsubmit"),
    ("maxtresperjob", "maxtres"),
    ("maxtrespj", "maxtres"),
    ("maxtresminsperjob", "maxtresmins"),
    ("maxtresminspj", "maxtresmins"),
    ("maxtresperaccount", "maxtrespa"),
    ("maxtresperuser", "maxtrespu"),
    ("maxtrespn", "maxtrespernode"),
    ("maxtresrunminsperaccount", "maxtresrunminspa"),
    ("maxtresrunminsperuser", "maxtresrunminspu"),
    ("maxsubmitjobspa", "maxsubmitpa"),
    ("maxsubmitjobsperaccount", "maxsubmitpa"),
    ("maxsubmitjobspu", "maxsubmitpu"),
    ("maxsubmitjobsperuser", "maxsubmitpu"),
    ("maxjobsperaccount", "maxjobspa"),
    ("maxjobsperuser", "maxjobspu"),
    ("maxwalldurationperjob", "maxwall"),
    ("mintresperjob", "mintres"),
    ("org", "organization"),
    ("parent", "parentname"),
    ("qoslevel", "qos"),
];

/// The column a name stands for: its whole name or alias, or a beginning of only one.
pub(super) fn field(word: &str) -> Option<&'static Field> {
    let word = word.to_ascii_lowercase();
    let named = |name: &str| FIELDS.iter().find(|f| f.name == name);
    let alias = ALIASES.iter().find(|(a, _)| *a == word);
    if let Some(found) = named(&word).or_else(|| alias.and_then(|(_, f)| named(f))) {
        return Some(found);
    }
    let by_name = FIELDS.iter().filter(|f| f.name.starts_with(&word));
    let by_alias = ALIASES.iter().filter(|(a, _)| a.starts_with(&word));
    let mut found = by_name.chain(by_alias.filter_map(|(_, f)| named(f)));
    let first = found.next().filter(|_| !word.is_empty())?;
    found.all(|other| other == first).then_some(first)
}

/// A column with the width it is shown with.
#[derive(Clone, Copy, Debug)]
pub(super) struct Column {
    pub field: &'static Field,
    pub width: i32,
}

/// Reads `format=name,name%width,...`.
pub(super) fn columns(format: &str) -> Result<Vec<Column>, String> {
    let each = format.split(',').filter(|f| !f.is_empty());
    each.map(|one| {
        let (name, width) = match one.split_once('%') {
            Some((name, width)) => (name, width.parse::<i32>().ok()),
            None => (one, None),
        };
        let found = field(name).ok_or_else(|| format!("Unknown field '{name}'"))?;
        Ok(Column {
            field: found,
            width: width.unwrap_or(found.width),
        })
    })
    .collect()
}

#[cfg(test)]
mod tests;
