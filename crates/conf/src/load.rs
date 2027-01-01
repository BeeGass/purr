//! Reading the files and putting together what they say.

use std::collections::{BTreeSet, HashSet};
use std::net::Ipv6Addr;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use purr_core::budget::PREFIX as BUDGET_PREFIX;
use purr_core::cluster::{ClusterConfig, Disposition, EnforceLimits, PreemptType, SelectBy};
use purr_core::license;
use purr_core::spec::MemReq;
use purr_core::time::Span;
use purr_core::topology::Plugin;
use purr_sys::user;

use crate::syntax::{Line, Place, Source};
use crate::{
    CONTROLLER_PORT, ConfError, DaemonConfig, Jwt, Loaded, Notice, PeerCluster, accounting,
    budgets, grammar, gres, nodes, plugins, settings, topology,
};

/// One setting, with what is needed to complain about it.
#[derive(Clone, Copy)]
pub(crate) struct Field<'a> {
    pub(crate) place: &'a Place,
    pub(crate) key: &'a str,
    pub(crate) text: &'a str,
}

impl Field<'_> {
    pub(crate) fn wrong(&self) -> ConfError {
        let (key, text) = (self.key, self.text);
        self.place.error(format!("invalid value for {key}: {text}"))
    }

    pub(crate) fn number<T: FromStr>(&self) -> Result<T, ConfError> {
        self.text.parse().map_err(|_| self.wrong())
    }

    /// Comma-separated byte values and inclusive ranges. Parse the endpoints
    /// before expanding a range, so the result has at most 256 distinct codes.
    fn exit_codes(self) -> Result<Vec<u8>, ConfError> {
        let code = |word: &str| {
            if !word.bytes().all(|b| b.is_ascii_digit()) {
                return Err(self.wrong());
            }
            word.parse::<u8>().map_err(|_| self.wrong())
        };
        let mut codes = BTreeSet::new();
        for item in self.text.split(',').map(str::trim) {
            let (first, last) = item.split_once('-').unwrap_or((item, item));
            let (first, last) = (code(first)?, code(last)?);
            if first > last {
                return Err(self.wrong());
            }
            codes.extend(first..=last);
        }
        Ok(codes.into_iter().collect())
    }

    pub(crate) fn flag(&self) -> Result<bool, ConfError> {
        match self.text.to_ascii_lowercase().as_str() {
            "yes" | "true" | "1" => Ok(true),
            "no" | "false" | "0" => Ok(false),
            _ => Err(self.wrong()),
        }
    }

    pub(crate) fn preempt_mode(&self) -> Result<(Disposition, bool), ConfError> {
        let mut mode = None;
        let mut gang = false;
        let items = list(self.text);
        if items.is_empty() {
            return Err(self
                .place
                .error("PreemptMode must be OFF, CANCEL, REQUEUE, SUSPEND or GANG"));
        }
        for item in items {
            let next = match item.to_ascii_lowercase().as_str() {
                "off" => Disposition::Off,
                "cancel" => Disposition::Cancel,
                "requeue" => Disposition::Requeue,
                "suspend" => Disposition::Suspend,
                "gang" => {
                    gang = true;
                    continue;
                }
                _ => {
                    return Err(self
                        .place
                        .error("PreemptMode must be OFF, CANCEL, REQUEUE, SUSPEND or GANG"));
                }
            };
            if mode.replace(next).is_some() {
                return Err(self
                    .place
                    .error("PreemptMode may specify at most one disposition"));
            }
        }
        Ok((mode.unwrap_or(Disposition::Off), gang))
    }

    /// `OverTimeLimit` in minutes, or `UNLIMITED`.
    pub(crate) fn over_time(self) -> Result<Span, ConfError> {
        if self.text.eq_ignore_ascii_case("unlimited") {
            Ok(Span::UNLIMITED)
        } else {
            let minutes = grammar::minute_count(self.text)
                .and_then(|m| u16::try_from(m).ok())
                .ok_or_else(|| self.wrong())?;
            Ok(Span::from_mins(minutes.into()))
        }
    }

    pub(crate) fn seconds(&self) -> Result<Span, ConfError> {
        grammar::seconds(self.text)
            .and_then(|n| u32::try_from(n).ok())
            .map(|s| Span::from_secs(s.into()))
            .ok_or_else(|| self.wrong())
    }

    /// A limit in the format of `--time`.
    pub(crate) fn duration(&self) -> Result<Span, ConfError> {
        grammar::duration(self.text).map_err(|_| self.wrong())
    }

    /// A duration in a setting of our own, exact to the second.
    fn exact(&self) -> Result<Span, ConfError> {
        grammar::exact(self.text).map_err(|_| self.wrong())
    }

    /// The same, or none if it is unlimited.
    fn limit(&self) -> Result<Option<Span>, ConfError> {
        Ok(Some(self.exact()?).filter(|d| *d != Span::UNLIMITED))
    }

    /// For how long records are kept, written as Slurm's `PurgeJobAfter` is: a number of
    /// months, or of `hours`, `days` or `months`; `unlimited` for ever. No other units, so
    /// that nobody who means months is given minutes and loses their records.
    fn kept(&self) -> Result<Option<Span>, ConfError> {
        if self.text.eq_ignore_ascii_case("unlimited") {
            return Ok(None);
        }
        let digits = self.text.chars().take_while(char::is_ascii_digit).count();
        let (number, unit) = self.text.split_at(digits);
        let hours: i64 = match unit.to_ascii_lowercase().as_str() {
            "hour" | "hours" => 1,
            "day" | "days" => 24,
            "" | "month" | "months" => 30 * 24,
            _ => return Err(self.wrong()),
        };
        let kept = number.parse::<u32>().ok().filter(|&n| n > 0);
        let kept = kept.ok_or_else(|| self.wrong())?;
        Ok(Some(Span::from_mins(i64::from(kept) * hours * 60)))
    }

    /// A memory limit in MB; zero and `UNLIMITED` mean none.
    pub(crate) fn memory(&self) -> Result<Option<u64>, ConfError> {
        if self.text.eq_ignore_ascii_case("unlimited") {
            return Ok(None);
        }
        Ok(Some(self.mib()?).filter(|mb| *mb > 0))
    }

    /// A size measured in MiB when it has no suffix.
    pub(crate) fn mib(&self) -> Result<u64, ConfError> {
        grammar::memory_mb(self.text).map_err(|_| self.wrong())
    }
}

// GUARDRAIL-ALLOW(DESIGN-BOOL-STATE-MATRIX): owner=API-DESIGN reason=orthogonal flags (strict, first_come, jwt)
/// What has been read so far.
pub(crate) struct Builder {
    /// A unified configuration cannot rely on compatibility fallbacks.
    pub(crate) strict: bool,
    rejected: Option<ConfError>,
    pub(crate) cluster: ClusterConfig,
    pub(crate) daemon: DaemonConfig,
    pub(crate) notices: Vec<Notice>,
    /// `SlurmdPort`, for nodes without a `Port`.
    pub(crate) node_port: u16,
    /// `PriorityType=priority/basic`, under which the weights do nothing.
    first_come: bool,
    /// `SlurmctldHost` lines seen; only the first controller is used.
    controllers: u32,
    /// The directory of the files, from which a relative `KeyFile` is meant.
    dir: PathBuf,
    /// What the files say about plugins.
    wanted: plugins::Wanted,
    /// `AuthAltTypes=auth/jwt`, and what `AuthAltParameters` says about it.
    jwt: bool,
    jwt_params: Jwt,
}

impl Builder {
    fn new(dir: &Path) -> Self {
        Self {
            strict: false,
            rejected: None,
            cluster: ClusterConfig::default(),
            daemon: DaemonConfig::default(),
            notices: Vec::new(),
            node_port: 6818,
            first_come: false,
            controllers: 0,
            wanted: plugins::Wanted::default(),
            jwt: false,
            jwt_params: Jwt::default(),
            dir: dir.to_owned(),
        }
    }

    pub(crate) fn notice(&mut self, place: &Place, key: &str, severe: bool, text: &str) {
        if self.strict && self.rejected.is_none() {
            self.rejected = Some(place.error(format!("{key}: {text}")));
        }
        self.notices.push(Notice {
            place: place.to_string(),
            key: key.to_owned(),
            text: text.to_owned(),
            severe,
        });
    }

    /// A setting that is not read into the configuration.
    pub(crate) fn unused(&mut self, f: Field<'_>) {
        if let Some((severe, text)) = settings::unused(f.key, f.text) {
            self.notice(f.place, f.key, severe, text);
        }
    }

    /// Sets a memory default or limit, of which only one kind may be given.
    pub(crate) fn mem(
        slot: &mut Option<MemReq>,
        f: Field<'_>,
        kind: fn(u64) -> MemReq,
    ) -> Result<(), ConfError> {
        let value = f.memory()?.map(kind);
        let same = |a: MemReq, b: MemReq| std::mem::discriminant(&a) == std::mem::discriminant(&b);
        if let (Some(old), Some(new)) = (*slot, value)
            && !same(old, new)
        {
            return Err(f
                .place
                .error("only one of the memory per CPU, node or GPU may be set"));
        }
        *slot = value.or(*slot);
        Ok(())
    }

    fn setting(&mut self, f: Field<'_>) -> Result<(), ConfError> {
        let params = &mut self.cluster.params;
        match f.key.to_ascii_lowercase().as_str() {
            // Slurm keeps cluster names in lower case.
            "clustername" => self.cluster.name = f.text.to_ascii_lowercase(),
            "grestypes" => self.cluster.gres_types = list(f.text),
            "licenses" => params.licenses = licenses(f)?,
            "topologyplugin" => {
                self.cluster.topology.plugin = match f.text.to_ascii_lowercase().as_str() {
                    "topology/flat" | "topology/default" | "topology/none" => Plugin::Flat,
                    "topology/tree" => Plugin::Tree,
                    "topology/block" => Plugin::Block,
                    _ => return Err(f.wrong()),
                };
            }
            "topologyparam" => topology::params(self, f)?,
            "slurmctldhost" | "controlmachine" => self.controller(f),
            "controladdr" | "slurmctldaddr" => {
                let addr = &mut self.daemon.controller_addr;
                addr.get_or_insert_with(|| f.text.to_owned());
            }
            "authalttypes" => self.auth_types(f),
            "authaltparameters" => self.auth_parameters(f)?,
            "slurmctldport" => self.daemon.controller_port = first_port(f)?,
            "slurmdport" => self.node_port = first_port(f)?,
            "statesavelocation" => self.daemon.state_dir = f.text.into(),
            "slurmdspooldir" => self.daemon.spool_dir = f.text.into(),
            "slurmctldlogfile" => self.daemon.ctld_log = Some(f.text.into()),
            "slurmdlogfile" => {
                self.daemon.node_log = Some(f.text.into());
                let why = "node daemons log to standard error, which systemd keeps in its journal";
                self.notice(f.place, f.key, false, why);
            }
            "slurmuser" => {
                self.daemon.slurm_user = Some(f.text.to_owned());
                match user::by_name(f.text)
                    .map(|u| u.uid)
                    .or_else(|| f.text.parse().ok())
                {
                    Some(uid) => params.operators = vec![uid],
                    None => self.notice(f.place, f.key, true, "no such user on this machine"),
                }
            }
            "firstjobid" => params.first_job = f.number()?,
            "maxjobcount" => params.max_jobs = f.number()?,
            "maxarraysize" => params.max_array = f.number()?,
            "minjobage" => params.min_job_age = f.seconds()?,
            "killwait" => params.kill_wait = f.seconds()?,
            "shepherdgracefloor" => {
                let text = f.text.trim();
                let floor = if let Some(ms) = text.strip_suffix("ms") {
                    ms.trim()
                        .parse::<u64>()
                        .ok()
                        .map(|v| Span(v as i64))
                        .ok_or_else(|| f.wrong())?
                } else {
                    f.seconds()?
                };
                if floor.0 < 0 || floor.0 > 60_000 {
                    return Err(f
                        .place
                        .error("ShepherdGraceFloor must be between 0 and 60s"));
                }
                params.node.shepherd_grace_floor = Some(floor);
            }
            "overtimelimit" => params.over_time = f.over_time()?,
            "defcpupergpu" => {
                let n: u32 = f.number()?;
                params.def_cpu_per_gpu = (n > 0).then_some(n);
            }
            "slurmdtimeout" => {
                // With zero a silent node is waited for as long as it takes.
                let timeout = f.seconds()?;
                let never = timeout == Span::default();
                params.node_timeout = if never { Span::UNLIMITED } else { timeout };
            }
            "returntoservice" => params.return_to_service = f.number()?,
            "allowspecresourcesusage" => params.allow_spec_resources_usage = f.flag()?,
            "jobrequeue" => params.requeue = f.flag()?,
            "rebootprogram" => {
                params.node.reboot_program = if f.text.eq_ignore_ascii_case("none") {
                    None
                } else if Path::new(f.text).is_absolute() && !f.text.contains(char::is_whitespace) {
                    Some(f.text.to_owned())
                } else {
                    return Err(f.wrong());
                };
            }
            "resumetimeout" => {
                let seconds = f.seconds()?.secs();
                if !(1..=86_400).contains(&seconds) {
                    return Err(f.wrong());
                }
                params.node.resume_timeout = Some(seconds as u32);
            }
            "mailprog" => {
                params.mail_program = if f.text.is_empty() || f.text.eq_ignore_ascii_case("none") {
                    None
                } else if Path::new(f.text).is_absolute() && !f.text.contains(char::is_whitespace) {
                    Some(f.text.to_owned())
                } else {
                    return Err(f.wrong());
                }
            }
            "maildomain" => {
                if !purr_core::mail::valid_domain(f.text) {
                    return Err(f.wrong());
                }
                params.mail_domain = Some(f.text.to_owned());
            }
            // Like MpiDefault, srun reads this on the login host.
            "killonbadexit" => {
                f.flag()?;
            }
            "preempttype" => {
                params.preempt_type = match f.text.to_ascii_lowercase().as_str() {
                    "preempt/none" | "none" => PreemptType::None,
                    "preempt/qos" | "qos" => PreemptType::Qos,
                    "preempt/partition_prio" | "partition_prio" => PreemptType::Partition,
                    _ => return Err(f.wrong()),
                }
            }
            "preemptmode" => {
                let (mode, gang) = f.preempt_mode()?;
                params.preempt_mode = mode;
                params.preempt_gang = gang;
            }
            "schedulertimeslice" => {
                let span = f.seconds()?;
                if span == Span(0) {
                    return Err(f.wrong());
                }
                params.scheduler_time_slice = span;
            }
            "scronparameters" => {
                for option in list(f.text) {
                    if option.eq_ignore_ascii_case("enable") {
                        params.scron_enabled = true;
                    } else {
                        return Err(f
                            .place
                            .error(format!("invalid value for ScronParameters: {option}")));
                    }
                }
            }
            "preemptexempttime" => params.preempt_exempt = f.duration()?,
            "maxbatchrequeue" => params.max_requeue = f.number()?,
            "requeueexit" => params.requeue_exit = f.exit_codes()?,
            "requeueexithold" => params.requeue_exit_hold = f.exit_codes()?,
            "enforcepartlimits" => {
                params.enforce = match f.text.to_ascii_uppercase().as_str() {
                    "NO" => EnforceLimits::No,
                    "ANY" => EnforceLimits::Any,
                    "YES" | "ALL" => EnforceLimits::All,
                    _ => return Err(f.wrong()),
                }
            }
            "selecttypeparameters" => self.select(f)?,
            "defmempercpu" => Self::mem(&mut params.def_mem, f, MemReq::PerCpu)?,
            "defmempernode" => Self::mem(&mut params.def_mem, f, MemReq::PerNode)?,
            "defmempergpu" => Self::mem(&mut params.def_mem, f, MemReq::PerGpu)?,
            "maxmempercpu" => Self::mem(&mut params.max_mem, f, MemReq::PerCpu)?,
            "maxmempernode" => Self::mem(&mut params.max_mem, f, MemReq::PerNode)?,
            "schedulerparameters" => self.scheduler(f)?,
            "dependencyparameters" => {
                for option in list(f.text) {
                    if option.eq_ignore_ascii_case("kill_invalid_depend") {
                        self.cluster.params.kill_invalid_dep = true;
                    } else {
                        self.notice(f.place, &option, false, "has no effect in purr");
                    }
                }
            }
            "preemptparameters" => {
                for option in list(f.text) {
                    if option.eq_ignore_ascii_case("reclaim_licenses") {
                        self.cluster.params.reclaim_licenses = true;
                    } else {
                        self.notice(f.place, &option, false, "has no effect in purr");
                    }
                }
            }
            "prioritytype" => {
                self.first_come = f.text.eq_ignore_ascii_case("priority/basic");
                if !self.first_come && !f.text.eq_ignore_ascii_case("priority/multifactor") {
                    self.unused(f);
                }
            }
            "priorityweightage" => params.weights.age = f.number()?,
            "priorityweightfairshare" => params.weights.fairshare = f.number()?,
            "priorityweightqos" => params.weights.qos = f.number()?,
            "priorityweightassoc" => params.weights.assoc = f.number()?,
            "priorityweighttres" => self.tres_weights(f)?,
            "accountingstorageenforce" => self.enforce(f)?,
            "accountingstoragetype" => {
                if !f.text.eq_ignore_ascii_case("accounting_storage/none") {
                    let why = "purr keeps the accounts and the history itself";
                    self.notice(f.place, f.key, false, why);
                }
            }
            "prioritydecayhalflife" => {
                let half = f.duration()?;
                // Zero and unlimited both keep all usage.
                params.accounting.half_life = if half.is_unlimited() { Span(0) } else { half };
            }
            "priorityusageresetperiod" => params.accounting.reset = accounting::reset_period(f)?,
            "prioritycalcperiod" => params.accounting.calc_period = f.duration()?,
            "priorityflags" => self.priority_flags(f)?,
            "fairsharedampeningfactor" => params.accounting.dampening = f.number()?,
            "priorityweightjobsize" => params.weights.job_size = f.number()?,
            "priorityweightpartition" => params.weights.partition = f.number()?,
            "prioritymaxage" => params.weights.max_age = f.duration()?,
            "priorityfavorsmall" => params.weights.favor_small = f.flag()?,
            "namespacetype" | "jobcontainertype" => {
                params.node.private_tmp = match f.text.to_ascii_lowercase().as_str() {
                    "namespace/tmpfs" | "job_container/tmpfs" => {
                        Some(purr_core::cluster::PrivateTmp::default())
                    }
                    "none" | "namespace/none" | "job_container/none"
                        if params.node.private_tmp.is_none() =>
                    {
                        None
                    }
                    _ => return Err(f.wrong()),
                };
            }
            "prologslurmctld" => params.ctld_prolog.push(f.text.to_owned()),
            "epilogslurmctld" => params.ctld_epilog.push(f.text.to_owned()),
            "jobsubmitplugins" => {
                let entries = list(f.text).into_iter().map(|e| (f.place.clone(), e));
                self.wanted.submit.extend(entries);
            }
            "clifilterplugins" => {
                let entries = list(f.text).into_iter().map(|e| (f.place.clone(), e));
                self.wanted.filter.extend(entries);
            }
            "clifilterparameters" => {
                let mut wanted = std::mem::take(&mut self.wanted);
                wanted.filter_parameters(self, f);
                self.wanted = wanted;
            }
            "plugstackconfig" => {
                self.wanted.plugstack = Some((f.place.clone(), f.text.into()));
            }
            "prolog" => params.node.prolog.push(f.text.to_owned()),
            "epilog" => params.node.epilog.push(f.text.to_owned()),
            "taskprolog" => params.node.task_prolog = Some(f.text.to_owned()),
            "taskepilog" => params.node.task_epilog = Some(f.text.to_owned()),
            "healthcheckprogram" => params.node.health_check = Some(f.text.to_owned()),
            "healthcheckinterval" => params.node.health_every = f.seconds()?,
            "healthchecknodestate" => {
                if !f
                    .text
                    .split(',')
                    .any(|state| state.eq_ignore_ascii_case("any"))
                {
                    let why = "the health check runs on every node, whatever its state";
                    self.notice(f.place, f.key, false, why);
                }
            }
            "unkillablesteptimeout" => params.node.unkillable_after = f.seconds()?,
            "jobacctgatherfrequency" => {
                // Either a number of seconds or a list such as "task=30,energy=0".
                for item in list(f.text) {
                    let (kind, secs) = item.split_once('=').unwrap_or(("task", &item));
                    if kind.eq_ignore_ascii_case("task") {
                        params.node.sample_every = Field { text: secs, ..f }.seconds()?;
                    }
                }
            }
            _ => self.unused(f),
        }
        Ok(())
    }

    fn auth_types(&mut self, f: Field<'_>) {
        for kind in list(f.text) {
            if kind.eq_ignore_ascii_case("auth/jwt") {
                self.jwt = true;
            } else {
                self.notice(f.place, &kind, false, "this authentication is not provided");
            }
        }
    }

    fn auth_parameters(&mut self, f: Field<'_>) -> Result<(), ConfError> {
        for item in list(f.text) {
            let (name, value) = item.split_once('=').unwrap_or((&item, ""));
            let name = name.to_ascii_lowercase();
            match name.as_str() {
                "jwt_key" => self.jwt_params.key_file = Some(value.into()),
                "disable_token_creation" => self.jwt_params.only_operators_mint = true,
                "max_token_lifespan" => {
                    let field = Field { text: value, ..f };
                    self.jwt_params.max_lifespan =
                        Some(grammar::seconds(value).ok_or_else(|| field.wrong())?);
                }
                "jwks" | "userclaimfield" | "use_jwt_client_ids" | "use_jwt_client_ids_only" => {
                    let why = "not supported: tokens are signed with jwt_key and name a user of \
                               this cluster in sun";
                    self.notice(f.place, &name, false, why);
                }
                _ => self.notice(f.place, &name, false, "has no effect in purr"),
            }
        }
        Ok(())
    }

    /// `name` or `name(address)`, once for each controller.
    fn controller(&mut self, f: Field<'_>) {
        self.controllers += 1;
        if self.controllers > 1 {
            let why = "there is no backup controller; only the first one is used";
            self.notice(f.place, f.key, true, why);
            return;
        }
        let (name, addr) = f.text.split_once('(').unwrap_or((f.text, ""));
        name.clone_into(&mut self.daemon.controller_host);
        let addr = addr.trim_end_matches(')');
        if !addr.is_empty() {
            self.daemon.controller_addr = Some(addr.to_owned());
        }
    }

    fn select(&mut self, f: Field<'_>) -> Result<(), ConfError> {
        let params = &mut self.cluster.params;
        let mut ignored = Vec::new();
        for item in list(f.text) {
            let upper = item.to_ascii_uppercase();
            let (unit, memory) = match upper.strip_suffix("_MEMORY") {
                Some(unit) => (unit, true),
                None => (upper.as_str(), false),
            };
            match unit {
                "CR_CPU" => (params.select, params.select_memory) = (SelectBy::Cpu, memory),
                "CR_CORE" => (params.select, params.select_memory) = (SelectBy::Core, memory),
                "CR" if memory => params.select_memory = true,
                "CR_SOCKET" => {
                    params.select_memory = memory;
                    ignored.push((item, true, "cores are handed out, not whole sockets"));
                }
                "CR_ONE_TASK_PER_CORE" => params.one_task_per_core = true,
                "CR_LLN" => params.lln = true,
                "CR_PACK_NODES" => params.pack_nodes = true,
                "CR_CORE_DEFAULT_DIST_BLOCK" => {
                    ignored.push((item, false, "has no effect in purr"));
                }
                _ => return Err(f.wrong()),
            }
        }
        for (item, severe, text) in ignored {
            self.notice(f.place, &item, severe, text);
        }
        Ok(())
    }

    fn scheduler(&mut self, f: Field<'_>) -> Result<(), ConfError> {
        for option in list(f.text) {
            let (name, value) = option.split_once('=').unwrap_or((&option, ""));
            let name = name.to_ascii_lowercase();
            match name.as_str() {
                "bf_max_job_test" => {
                    let field = Field { text: value, ..f };
                    self.cluster.params.reserve_depth = field.number()?;
                }
                "kill_invalid_depend" => self.cluster.params.kill_invalid_dep = true,
                "enable_user_top" => {
                    if option.contains('=') {
                        return Err(f.wrong());
                    }
                    self.cluster.params.enable_user_top = true;
                }
                "allow_zero_lic" => self.cluster.params.allow_zero_lic = true,
                "spec_cores_first" => {
                    if option.contains('=') {
                        return Err(f.wrong());
                    }
                    self.cluster.params.spec_cores_first = true;
                }
                "max_switch_wait" => {
                    let field = Field { text: value, ..f };
                    self.cluster.params.max_switch_wait = field.seconds()?;
                }
                // Licences are always planned for.
                "bf_licenses" => {}
                _ => {
                    let (severe, text) = settings::scheduler_parameter(&name);
                    self.notice(f.place, &option, severe, text);
                }
            }
        }
        Ok(())
    }

    fn cgroup(&mut self, f: Field<'_>) -> Result<(), ConfError> {
        let limits = &mut self.cluster.params.node;
        let percent = || {
            let value: f32 = f
                .text
                .trim_end_matches('%')
                .parse()
                .map_err(|_| f.wrong())?;
            (value >= 0.0 && value.is_finite())
                .then_some(value)
                .ok_or_else(|| f.wrong())
        };
        match f.key.to_ascii_lowercase().as_str() {
            "constraincores" => limits.constrain_cores = f.flag()?,
            "constrainramspace" => limits.constrain_ram = f.flag()?,
            "constrainswapspace" => limits.constrain_swap = f.flag()?,
            "constraindevices" => limits.constrain_devices = f.flag()?,
            "allowedramspace" => limits.allowed_ram_percent = percent()?,
            "allowedswapspace" => limits.allowed_swap_percent = percent()?,
            _ => {
                if let Some((severe, text)) = settings::cgroup(f.key, f.text) {
                    self.notice(f.place, f.key, severe, text);
                }
            }
        }
        Ok(())
    }

    /// `PeerCluster=name [Controller=host[:port]] KeyFile=path` in `purr.conf`.
    fn peer(&mut self, line: &Line) -> Result<(), ConfError> {
        let place = &line.place;
        let mut peer = PeerCluster {
            name: String::new(),
            controller: None,
            key_file: PathBuf::new(),
        };
        for (key, text) in &line.pairs {
            let f = Field { place, key, text };
            match key.to_ascii_lowercase().as_str() {
                "peercluster" => peer.name = text.to_ascii_lowercase(),
                "controller" => peer.controller = Some(host_port(text).ok_or_else(|| f.wrong())?),
                // Without a name of a file there is none, rather than that of the directory.
                "keyfile" if !text.is_empty() => peer.key_file = self.dir.join(text),
                "keyfile" => {}
                _ => self.notice(place, key, true, "not a setting of a PeerCluster line"),
            }
        }
        let name = &peer.name;
        // The name becomes part of a socket's path.
        let plain = |c: char| c.is_ascii_alphanumeric() || "-_.".contains(c);
        let wrong = if name.is_empty() || peer.key_file.as_os_str().is_empty() {
            "needs a name and a KeyFile"
        } else if name.starts_with('.') || name.len() > 40 || !name.chars().all(plain) {
            "is not a usable cluster name"
        } else if *name == self.cluster.name {
            "is this cluster itself"
        } else if self.daemon.peers.iter().any(|p| p.name == *name) {
            "is configured twice"
        } else {
            self.daemon.peers.push(peer);
            return Ok(());
        };
        Err(place.error(format!("PeerCluster \"{name}\" {wrong}")))
    }

    /// `Partition=name[,...]` in `purr.conf`, followed by how its jobs share what is reserved
    /// but idle, and whether they have to belong to a scope.
    fn sharing(&mut self, line: &Line) -> Result<(), ConfError> {
        let place = &line.place;
        let Some((_, value)) = line.pairs.first() else {
            return Ok(());
        };
        let patterns = purr_core::hostlist::patterns(value, 65_536, false)
            .ok_or_else(|| place.error("invalid partition list"))?;
        let names = if purr_core::hostlist::magic(value) {
            let inventory: Vec<_> = self
                .cluster
                .partitions
                .iter()
                .map(|p| p.name.as_str())
                .collect();
            purr_core::hostlist::resolve("partition", &patterns, &inventory)
                .map_err(|why| place.error(why))?
        } else {
            patterns
        };
        for name in names {
            let mut partitions = self.cluster.partitions.iter();
            let Some(at) = partitions.position(|p| p.name == name) else {
                return Err(place.error(format!("there is no partition \"{name}\"")));
            };
            let mut sharing = self.cluster.partitions[at].sharing;
            if let Some(rule) = crate::gpu_mode::pool(line)? {
                let p = &mut self.cluster.partitions[at];
                if p.gpu_mode != purr_core::gpu_mode::Rule::Legacy {
                    return Err(place.error(format!("GPU policy repeated for {name}")));
                }
                p.gpu_mode = purr_core::gpu_mode::Rule::Packed(Box::new(rule));
            }
            for (key, text) in line.pairs.iter().skip(1) {
                let f = Field { place, key, text };
                match key.to_ascii_lowercase().as_str() {
                    "requirescope" => self.cluster.partitions[at].require_scope = f.flag()?,
                    "compact" => self.cluster.partitions[at].compact = f.flag()?,
                    "gpupairing" => self.cluster.partitions[at].gpu_pairing = f.flag()?,
                    "spare" => sharing.spare = f.flag()?,
                    "lend" => sharing.lend = f.flag()?,
                    // In seconds, as Slurm has it.
                    "gracetime" => sharing.grace = f.seconds().or_else(|_| f.exact())?,
                    "idlegpuwarn" => sharing.idle_warn = f.limit()?,
                    "idlegpuend" => sharing.idle_end = f.limit()?,
                    key if crate::gpu_mode::field(key) => {}
                    _ => self.notice(place, key, true, "not a setting of a Partition line"),
                }
            }
            if sharing.spare && sharing.lend {
                let why = "cannot be Spare and Lend, since guests have nothing to lend";
                return Err(place.error(format!("partition \"{name}\" {why}")));
            }
            if sharing.spare && self.cluster.partitions[at].compact {
                return Err(place.error(format!(
                    "partition \"{name}\" cannot be both Spare and Compact"
                )));
            }
            self.cluster.partitions[at].sharing = sharing;
        }
        Ok(())
    }

    /// `purr.conf`: what Slurm has no setting for.
    fn own(&mut self, f: Field<'_>) -> Result<(), ConfError> {
        let limits = &mut self.cluster.params.node;
        match f.key.to_ascii_lowercase().as_str() {
            "keyfile" => self.daemon.key_file = Some(self.dir.join(f.text)),
            "commitmode" => {
                let mode = purr_core::cluster::CommitMode::parse(f.text);
                self.daemon.commit_mode = mode.ok_or_else(|| f.wrong())?;
            }
            "luaplugin" => self.wanted.bridge = Some(f.text.into()),
            "keephistory" => self.cluster.params.keep_history = f.kept()?,
            "keepevents" => self.cluster.params.keep_events = f.flag()?,
            "launchtree" => {
                let width = f.number::<u8>()?;
                if usize::from(width) > purr_core::fanout::MAX {
                    return Err(f.wrong());
                }
                self.cluster.params.launch_tree = width;
            }
            "tracephases" => limits.trace_phases = f.flag()?,
            "ociruntime" => {
                limits.oci_runtime = if f.text.eq_ignore_ascii_case("none") {
                    None
                } else if purr_core::oci::absolute(f.text) && !f.text.contains(char::is_whitespace)
                {
                    Some(f.text.to_owned())
                } else {
                    return Err(f.wrong());
                };
            }
            "requiretenant" => limits.require_tenant = f.flag()?,
            "slowlaunchms" => limits.slow.launch_ms = f.number()?,
            "slowfencems" => limits.slow.fence_ms = f.number()?,
            "slowclockmhz" => limits.slow.clock_mhz = f.number()?,
            "undowindow" => {
                // Bare numbers count seconds, including zero to switch undo off.
                // Reject clock notation, which --time rounds up to whole minutes.
                let span = if f.text.ends_with(|c: char| c.is_ascii_alphabetic()) {
                    f.exact()?
                } else {
                    f.seconds()?
                };
                if span.is_unlimited() {
                    return Err(f.wrong());
                }
                self.cluster.params.undo_window = Some(span);
            }
            "privatetmp" => {
                let enabled = f.flag()?;
                if !enabled && limits.private_tmp.is_some() {
                    return Err(f
                        .place
                        .error("PrivateTmp=no conflicts with the selected namespace plugin"));
                }
                if enabled {
                    limits.private_tmp.get_or_insert_default();
                }
            }
            "enforceshards" => limits.enforce_shards = f.flag()?,
            "sampleinterval" => limits.sample_every = f.seconds().or_else(|_| f.exact())?,
            "sparebelow" => {
                let percent = f.text.trim_end_matches('%').parse().ok();
                limits.spare_below = percent.filter(|p| *p <= 100).ok_or_else(|| f.wrong())?;
            }
            "gpumeter" => limits.gpu_meter = Some(f.text.to_owned()),
            "balancefabric" => limits.balance_fabric = f.flag()?,
            "learnpower" => limits.learn_power = f.flag()?,
            "placementmeter" => {
                if !std::path::Path::new(f.text).is_absolute() || f.text.len() > 4096 {
                    return Err(f.wrong());
                }
                limits.placement_meter = Some(f.text.to_owned());
            }
            "lendafter" => {
                // "0" is no time here, not all of it.
                let at_once = f.seconds().ok().filter(|s| *s == Span(0));
                self.cluster.params.lend_after = at_once.map_or_else(|| f.exact(), Ok)?;
            }
            "sparemargin" => {
                limits.spare_margin_mb = grammar::memory_mb(f.text).map_err(|_| f.wrong())?;
            }
            _ => self.notice(f.place, f.key, true, "not a setting of purr.conf"),
        }
        Ok(())
    }

    /// Only fixed temporary mount points are supported. An unknown directive
    /// can change the requested isolation and must not be silently ignored.
    fn container(&mut self, f: Field<'_>) -> Result<(), ConfError> {
        let Some(tmp) = self.cluster.params.node.private_tmp.as_mut() else {
            return Err(f.wrong());
        };
        match f.key.to_ascii_lowercase().as_str() {
            "basepath" => {
                let path = Path::new(f.text);
                if !path.is_absolute()
                    || path.parent().is_none()
                    || f.text.contains('%')
                    || path
                        .components()
                        .any(|c| c == std::path::Component::ParentDir)
                {
                    return Err(f.wrong());
                }
                tmp.base = Some(f.text.to_owned());
            }
            "autobasepath" => tmp.auto_base = f.flag()?,
            "dirs" => {
                let dirs = list(f.text);
                if !dirs.iter().any(|d| d == "/tmp")
                    || dirs
                        .iter()
                        .any(|d| !matches!(d.as_str(), "/tmp" | "/dev/shm" | "/var/tmp"))
                {
                    return Err(f.wrong());
                }
                tmp.shm = dirs.iter().any(|d| d == "/dev/shm");
                tmp.var_tmp = dirs.iter().any(|d| d == "/var/tmp");
            }
            "shared" | "entirestepinns" if !f.flag()? => {}
            _ => {
                return Err(f
                    .place
                    .error(format!("unsupported job_container.conf setting {}", f.key)));
            }
        }
        Ok(())
    }

    fn each(
        &mut self,
        lines: &[Line],
        read: fn(&mut Self, Field<'_>) -> Result<(), ConfError>,
    ) -> Result<(), ConfError> {
        for line in lines {
            for (key, text) in &line.pairs {
                let place = &line.place;
                if text.is_empty()
                    && matches!(
                        key.to_ascii_lowercase().as_str(),
                        "privatetmp" | "namespacetype" | "jobcontainertype" | "undowindow"
                    )
                {
                    return Err(place.error(format!("{key} requires an explicit value")));
                }
                if text.is_empty() {
                    self.notice(place, key, false, "has no value and is ignored");
                    continue;
                }
                read(self, Field { place, key, text })?;
            }
        }
        Ok(())
    }
}

/// The items of a comma separated value.
pub(crate) fn list(text: &str) -> Vec<String> {
    let items = text.split(',').map(str::trim);
    items.filter(|s| !s.is_empty()).map(str::to_owned).collect()
}

/// `Licenses=name[:count],...`.
fn licenses(f: Field<'_>) -> Result<Vec<(String, u32)>, ConfError> {
    let read = license::parse(f.text).filter(|read| !read.any);
    let items = read.ok_or_else(|| f.wrong())?.items;
    budgets::check_pools(f.place, items.len())?;
    if items
        .iter()
        .any(|(name, _)| name.trim_start().starts_with(BUDGET_PREFIX))
    {
        return Err(f.place.error(format!(
            "names starting with {BUDGET_PREFIX} are reserved and cannot appear in Licenses"
        )));
    }
    Ok(items
        .into_iter()
        .map(|(name, n)| (name.to_owned(), n))
        .collect())
}

/// A port, or the first of a range such as `6817-6820`.
fn first_port(f: Field<'_>) -> Result<u16, ConfError> {
    let first = f.text.split_once('-').map_or(f.text, |(first, _)| first);
    Field { text: first, ..f }.number()
}

/// `host[:port]` of a controller, with the port filled in.
fn host_port(text: &str) -> Option<String> {
    let bracketed = text.starts_with('[');
    let (host, port) = match text.rsplit_once(':') {
        // A colon within brackets, or one of several without them, is part of the address.
        Some((host, port)) if !port.contains(']') && (bracketed || !host.contains(':')) => {
            (host, port.parse().ok().filter(|p| *p > 0)?)
        }
        _ => (text, CONTROLLER_PORT),
    };
    if bracketed || !host.contains(':') {
        (!host.is_empty()).then(|| format!("{host}:{port}"))
    } else {
        host.parse::<Ipv6Addr>()
            .ok()
            .map(|a| format!("[{a}]:{port}"))
    }
}

/// True if the first pair of a line has this key.
fn is(line: &Line, key: &str) -> bool {
    line.pairs
        .first()
        .is_some_and(|(k, _)| k.eq_ignore_ascii_case(key))
}

/// Reads a `purr.conf` that [stands alone](crate::stands_alone): the clusters that this host
/// may use, and none of its own. What it returns has no nodes and no partitions.
///
/// # Errors
///
/// Returns `ConfError` if reading `path` or any included file fails, or if a
/// `PeerCluster` entry is invalid.
pub fn load_peers(path: &Path) -> Result<Loaded, ConfError> {
    let dir = path.parent().unwrap_or(Path::new("."));
    let mut source = Source::new(dir);
    source.read(path)?;
    let mut b = Builder::new(dir);
    for line in source.take() {
        if is(&line, "PeerCluster") {
            b.peer(&line)?;
        } else if let Some((key, _)) = line.pairs.first() {
            let why = "means nothing on a host that belongs to no cluster";
            b.notice(&line.place, key, false, why);
        }
    }
    Ok(Loaded {
        cluster: b.cluster,
        daemon: b.daemon,
        notices: b.notices,
        files: source.files,
        source: None,
    })
}

/// Reads a self-contained `.toml` document, or `slurm.conf` and its companion files.
///
/// # Errors
///
/// Returns `ConfError` if reading the document or companion files fails, no
/// nodes are configured, or any setting, node, partition, topology, or
/// companion entry is invalid.
pub fn load(path: &Path) -> Result<Loaded, ConfError> {
    let dir = path.parent().unwrap_or(Path::new("."));
    let mut source = Source::new(dir);
    let mut unified = crate::unified::read(path)?;
    let mut lines = if let Some(doc) = &mut unified {
        source.files.push(path.to_owned());
        doc.take("slurm.conf")
    } else {
        source.read(path)?;
        source.take()
    };
    let accepted = crate::ConfigSource::capture(
        path,
        &lines,
        unified.as_mut().map(|t| std::mem::take(&mut t.1)),
    );
    // Lines that describe nodes and partitions are read after the settings they depend on.
    let mut take = |key: &str| -> Vec<Line> {
        let (found, rest) = std::mem::take(&mut lines)
            .into_iter()
            .partition(|l| is(l, key));
        lines = rest;
        found
    };
    let (node_lines, down_lines) = (take("NodeName"), take("DownNodes"));
    let (set_lines, partition_lines) = (take("NodeSet"), take("PartitionName"));

    let mut b = Builder::new(dir);
    b.strict = unified.is_some();
    b.each(&lines, Builder::setting)?;
    let start = Place {
        file: path.to_owned().into(),
        line: 0,
    };
    if b.cluster.name.is_empty() {
        b.cluster.name = "cluster".into();
        b.notice(&start, "ClusterName", false, "not set; using \"cluster\"");
    }
    if b.controllers == 0 {
        b.notice(
            &start,
            "SlurmctldHost",
            true,
            "not set; using \"localhost\"",
        );
    }

    let mut nodes = nodes::read(&mut b, &node_lines, &down_lines)?;
    if nodes.is_empty() {
        return Err(start.error("no node is configured"));
    }
    let mut beside = |name: &str| -> Result<Vec<Line>, ConfError> {
        if let Some(doc) = &mut unified {
            return Ok(doc.take(name));
        }
        let file = dir.join(name);
        if file.exists() {
            source.read(&file)?;
        }
        Ok(source.take())
    };
    // Without a plugin the file is not looked at, whatever it holds.
    let network = if b.cluster.topology.plugin == Plugin::Flat {
        Vec::new()
    } else {
        beside("topology.conf")?
    };
    let names: Vec<String> = nodes.iter().map(|n| n.config.name.clone()).collect();
    topology::apply(&mut b, &names, &network, &start)?;
    let gres_lines = beside("gres.conf")?;
    gres::apply(&mut b, &mut nodes, &gres_lines)?;
    b.each(&beside("cgroup.conf")?, Builder::cgroup)?;
    let own = beside("purr.conf")?;
    let (soak, own): (Vec<Line>, Vec<Line>) = own.into_iter().partition(|l| is(l, "Soak"));
    b.cluster.params.node.soak = crate::soak::read(&soak, nodes.len())?;
    if b.cluster.params.node.soak.is_none()
        && nodes
            .iter()
            .any(|n| n.config.initial == purr_core::cluster::NodeAdmin::Soak)
    {
        return Err(start.error("State=SOAK requires a Soak=yes policy in purr.conf"));
    }
    let (peers, own): (Vec<Line>, Vec<Line>) = own.into_iter().partition(|l| is(l, "PeerCluster"));
    let (federation, own): (Vec<Line>, Vec<Line>) =
        own.into_iter().partition(|l| is(l, "Federation"));
    let (sharing, own): (Vec<Line>, Vec<Line>) = own.into_iter().partition(|l| is(l, "Partition"));
    let (budgets, own): (Vec<Line>, Vec<Line>) = own.into_iter().partition(|l| is(l, "Budget"));
    let (credit_lines, own): (Vec<Line>, Vec<Line>) =
        own.into_iter().partition(|l| is(l, "Credits"));
    b.cluster.params.market = crate::credits::market(&credit_lines)?;
    let (hardware, own): (Vec<Line>, Vec<Line>) =
        own.into_iter().partition(|l| is(l, "HardwareProfile"));
    let (pools, own): (Vec<Line>, Vec<Line>) = own.into_iter().partition(|l| is(l, "CxlPool"));
    let (tenants, own): (Vec<Line>, Vec<Line>) = own.into_iter().partition(|l| is(l, "Tenant"));
    // Mixed sites must opt out explicitly, regardless of declaration order.
    b.cluster.params.node.require_tenant = !tenants.is_empty();
    let (scrubs, own): (Vec<Line>, Vec<Line>) = own.into_iter().partition(|l| is(l, "GpuScrub"));
    let (lines_of_plugins, own): (Vec<Line>, Vec<Line>) =
        own.into_iter().partition(|l| is(l, "Plugin"));
    b.each(&own, Builder::own)?;
    if b.cluster.params.node.private_tmp.is_some() {
        let container = beside("job_container.conf")?;
        if let Some(line) = container
            .iter()
            .find(|l| l.pairs.iter().any(|(_, v)| v.is_empty()))
        {
            return Err(line.place.error("empty value in job_container.conf"));
        }
        b.each(&container, Builder::container)?;
        if let Some(tmp) = &b.cluster.params.node.private_tmp
            && let Some(base) = tmp.base.as_deref().map(Path::new)
        {
            for (target, enabled) in [
                ("/tmp", true),
                ("/dev/shm", tmp.shm),
                ("/var/tmp", tmp.var_tmp),
            ] {
                if enabled && (base.starts_with(target) || Path::new(target).starts_with(base)) {
                    return Err(start.error(format!("BasePath and {target} overlap")));
                }
            }
        }
    }
    for line in &peers {
        b.peer(line)?;
    }
    if b.strict {
        if b.daemon.controller_port == 0 {
            return Err(start.error("SlurmctldPort cannot be zero"));
        }
        if !b.jwt && b.jwt_params != Jwt::default() {
            return Err(start.error("AuthAltParameters requires AuthAltTypes = \"auth/jwt\""));
        }
    }
    crate::federation::load(&mut b, &federation, dir)?;
    b.daemon.jwt = b.jwt.then(|| std::mem::take(&mut b.jwt_params));
    b.cluster.nodes = nodes.into_iter().map(|n| n.config).collect();
    if !b.cluster.params.node.constrain_cores
        && (b.cluster.params.allow_spec_resources_usage
            || b.cluster.nodes.iter().any(|n| !n.specialized.is_empty()))
    {
        return Err(start.error("CPU specialization requires ConstrainCores=yes in cgroup.conf"));
    }
    b.cluster.partitions = nodes::partitions(&mut b, &partition_lines, &set_lines)?;
    for p in &mut b.cluster.partitions {
        p.sharing.grace = b.cluster.params.kill_wait;
    }
    for line in &sharing {
        b.sharing(line)?;
    }
    crate::gpu_mode::finish(&mut b.cluster, &start)?;
    budgets::apply(&mut b.cluster, &budgets)?;
    let slow = b.cluster.params.node.slow;
    if (slow.launch_ms > 0 || slow.fence_ms > 0) && !b.cluster.params.node.trace_phases {
        return Err(start.error("SlowLaunchMs and SlowFenceMs require TracePhases=yes"));
    }
    if b.cluster.params.node.learn_power
        && (b.cluster.params.node.placement_meter.is_none()
            || !b.cluster.params.budgets.iter().any(|d| d.limit.watts > 0))
    {
        return Err(start.error("LearnPower requires a PlacementMeter and a Watts budget"));
    }
    b.cluster.params.node.gpu_pairing = b.cluster.partitions.iter().any(|p| p.gpu_pairing);
    crate::equipment::apply(&mut b.cluster, &hardware)?;
    crate::equipment::pools(&mut b.cluster, &pools)?;
    crate::tenant::apply(&mut b.cluster, &tenants)?;
    crate::gpu_scrub::apply(&mut b.cluster, &scrubs, &gres_lines)?;
    if b.cluster.params.node.require_tenant
        && (b.cluster.partitions.is_empty()
            || b.cluster.partitions.iter().any(|p| {
                !b.cluster
                    .params
                    .node
                    .tenants
                    .iter()
                    .any(|policy| policy.partition == p.name)
            }))
    {
        return Err(
            start.error("RequireTenant needs a protected Tenant policy for every partition")
        );
    }
    let mut wanted = std::mem::take(&mut b.wanted);
    // A relative path is beside the files, as with `Include`.
    if let Some((_, path)) = &mut wanted.plugstack {
        *path = dir.join(&*path);
    }
    let found = plugins::assemble(&mut b, &wanted, &lines_of_plugins, dir)?;
    let on_nodes = found.iter().filter(|p| p.hooks.iter().any(|h| h.on_node()));
    b.cluster.params.node.plugins = on_nodes.cloned().collect();
    b.cluster.params.plugins = found;
    if b.cluster.partitions.is_empty() {
        b.notice(
            &start,
            "PartitionName",
            true,
            "there is no partition to run jobs in",
        );
    }

    let params = &mut b.cluster.params;
    if params.preempt_type == PreemptType::Qos && !params.accounting.enforce.qos {
        return Err(start.error("preempt/qos requires AccountingStorageEnforce=qos"));
    }
    params.node.kill_wait = params.kill_wait;
    params.node.over_time = params.over_time;
    params.node.part_over_time = b
        .cluster
        .partitions
        .iter()
        .filter_map(|p| p.over_time.map(|ot| (p.name.clone(), ot)))
        .collect();
    let any_gang = params.preempt_gang || b.cluster.partitions.iter().any(|p| p.preempt_gang);
    if any_gang && params.scheduler_time_slice == Span(0) {
        params.scheduler_time_slice = Span::from_secs(30);
    }
    if b.first_come {
        params.weights = purr_core::cluster::PriorityWeights::default();
        params.accounting.tres_weights.clear();
    }
    if let Some(doc) = unified {
        if let Some(error) = b.rejected {
            return Err(error);
        }
        doc.validate(&start, &b.cluster)?;
    }
    // A line for a hundred nodes would otherwise say the same thing a hundred times.
    let mut said = HashSet::new();
    let fresh = |n: &Notice| said.insert((n.place.clone(), n.key.clone(), n.text.clone()));
    b.notices.retain(fresh);
    Ok(Loaded {
        cluster: b.cluster,
        daemon: b.daemon,
        notices: b.notices,
        files: source.files,
        source: Some(std::sync::Arc::new(accepted)),
    })
}
