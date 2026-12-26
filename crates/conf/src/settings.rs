//! What to say about settings that are not read into the configuration. Each answer is
//! whether the difference is severe, and why.

type Verdict = (bool, &'static str);

const NO_EFFECT: Verdict = (false, "has no effect in purr");
const POLLING: Verdict = (false, "purr schedules on events; nothing here polls");
const TYPO: Verdict = (true, "unknown setting; is it a typo?");

/// Settings of slurm.conf(5) that are honoured as long as they keep one of these values.
/// Comma separated values may name several of them.
#[rustfmt::skip]
const EXPECTED: &[(&str, &str, bool, &str)] = &[
    ("AccountingStorageEnforce", "none", true, "no association, limit or QOS is enforced"),
    ("AccountingStorageType", "accounting_storage/none", false, "purr keeps its own history"),
    ("AllowSpecResourcesUsage", "no 0", false, "has no effect in purr"),
    ("DisableRootJobs", "no 0", true, "root may run jobs"),
    ("InactiveLimit", "0", false, "interactive jobs end when their client goes away"),
    ("JobAcctGatherType", "jobacct_gather/linux jobacct_gather/cgroup", false, "usage is measured"),
    ("JobCompType", "jobcomp/none", false, "purr keeps its own history"),
    ("JobFileAppend", "no 0", true, "output files are truncated unless a job asks to append"),
    ("KillOnBadExit", "no 0", true, "steps go on when a task fails, unless srun is told"),
    ("MCSPlugin", "mcs/none", true, "jobs of different groups share nodes"),
    ("MpiDefault", "none", true, "no PMI is provided to MPI programs"),
    ("PreemptMode", "off", true, "no job is preempted"),
    ("PreemptType", "preempt/none", true, "no job is preempted"),
    ("PriorityWeightAssoc", "0", true, "associations do not exist here"),
    ("PriorityWeightFairshare", "0", true, "there is no fair share"),
    ("PriorityWeightQOS", "0", true, "QOS does not exist here"),
    ("PriorityWeightTRES", "", true, "the resources a job asks for do not change its priority"),
    ("PrivateData", "none", true, "every user sees every job"),
    ("ProctrackType", "proctrack/cgroup", false, "processes are tracked with cgroups"),
    ("PrologFlags", "alloc contain", false, "only Alloc and Contain are provided"),
    ("PropagateResourceLimits", "all", false, "the submitter's limits are applied"),
    ("ResvOverRun", "0", false, "jobs end with their reservation"),
    ("SchedulerType", "sched/backfill", false, "the scheduler always backfills"),
    ("SelectType", "select/cons_tres select/cons_res", true, "cores are shared, not whole nodes"),
    ("SwitchType", "switch/none", false, "has no effect in purr"),
    ("TaskPlugin", "task/cgroup task/affinity task/none", false, "has no effect in purr"),
    ("TLSType", "tls/none", false, "nodes talk over Noise, which encrypts"),
    ("TopologyPlugin", "topology/flat topology/default", false, "has no effect in purr"),
    ("UsePAM", "no 0", true, "PAM limits are not applied"),
    ("VSizeFactor", "0", true, "virtual memory is not limited"),
    ("WaitTime", "0", false, "tasks are not ended when the first one is"),
];

/// Settings whose absence changes what jobs may do or how safe the machine is.
const MISSED: &[(&str, &str)] = &[
    ("BackupAddr", "there is no backup controller"),
    ("BackupController", "there is no backup controller"),
    ("BurstBufferType", "there are no burst buffers"),
    ("CliFilterPlugins", "no client filter runs"),
    ("DefCpuPerGPU", "GPU jobs get only the CPUs they ask for"),
    (
        "JobSubmitPlugins",
        "no submit plugin runs, so its rules are not applied",
    ),
    ("Licenses", "licenses are not counted or limited"),
    ("NamespaceType", "jobs get no private file systems"),
    ("NodeFeaturesPlugins", "node features cannot be changed"),
    ("PlugStackConfig", "SPANK plugins do not run"),
    ("RequeueExit", "exit codes do not requeue jobs"),
    ("RequeueExitHold", "exit codes do not requeue jobs"),
    ("ResvEpilog", "does not run"),
    ("ResvProlog", "does not run"),
    ("SrunEpilog", "does not run"),
    ("SrunProlog", "does not run"),
];

/// The rest of slurm.conf(5), which makes no difference here.
const IRRELEVANT: &str = "
    AccountingStorageBackupHost AccountingStorageExternalHost AccountingStorageHost
    AccountingStorageLoc AccountingStorageParameters AccountingStoragePass AccountingStoragePort
    AccountingStorageTRES AccountingStorageUser AccountingStoreFlags AcctGatherEnergyType
    AcctGatherFilesystemType AcctGatherInterconnectType AcctGatherNodeFreq AcctGatherProfileType
    AuthAltParameters AuthAltTypes AuthInfo BatchStartTimeout BcastExclude BcastParameters
    CertgenParameters CertgenType CertmgrParameters CertmgrType CliFilterParameters
    CommunicationParameters CompleteWait CpuFreqDef CpuFreqGovernors CredType CryptoType
    DebugFlags EioTimeout EpilogMsgTime EpilogTimeout FairShareDampeningFactor
    FederationParameters GpuFreqDef GroupUpdateForce GroupUpdateTime HashPlugin
    HttpParserType InteractiveStepOptions
    JobAcctGatherParams JobCompHost JobCompLoc JobCompParams JobCompPass JobCompPassScript
    JobCompPort JobCompUser LaunchParameters LogTimeFormat MCSParameters MailDomain MailProg
    MaxDBDMsgs MaxJobId MaxNodeCount MaxStepCount MaxTasksPerNode MessageTimeout MetricsType
    MpiParams PluginDir PrEpParameters PrEpPlugins PreemptExemptTime PreemptParameters
    PriorityCalcPeriod PriorityDecayHalfLife PriorityFlags PriorityParameters
    PrioritySiteFactorParameters PrioritySiteFactorPlugin PriorityUsageResetPeriod
    PrologEpilogTimeout PrologTimeout PropagatePrioProcess PropagateResourceLimitsExcept
    RebootProgram ReconfigFlags ResumeFailProgram ResumeProgram ResumeRate ResumeTimeout
    SchedulerTimeSlice ScronParameters SlurmSchedLogFile
    SlurmSchedLogLevel SlurmctldDebug SlurmctldParameters SlurmctldPidFile
    SlurmctldPrimaryOffProg SlurmctldPrimaryOnProg SlurmctldSyslogDebug SlurmctldTimeout
    SlurmdDebug SlurmdParameters SlurmdPidFile SlurmdSyslogDebug SlurmdUser SrunPortRange
    SuspendExcNodes SuspendExcParts SuspendExcStates SuspendProgram SuspendRate SuspendTime
    SuspendTimeout SwitchParameters TCPTimeout TLSParameters TaskPluginParam TmpFS
    TopologyParam TrackWCKey TreeWidth UnkillableStepProgram UrlParserType X11Parameters
    CacheGroups CheckpointType DefaultStorageHost DefaultStorageType DefaultStorageUser
    FastSchedule JobCredentialPrivateKey JobCredentialPublicCertificate LaunchType RoutePlugin";

fn named(list: &str, key: &str) -> bool {
    list.split_whitespace().any(|k| k.eq_ignore_ascii_case(key))
}

/// True if every item of a comma separated value is one of `allowed`.
fn keeps(value: &str, allowed: &str) -> bool {
    value
        .split(',')
        .all(|v| v.trim().is_empty() || named(allowed, v.trim()))
}

/// A setting of slurm.conf; `None` if it asks for what happens anyway.
pub(crate) fn unused(key: &str, value: &str) -> Option<Verdict> {
    if key.eq_ignore_ascii_case("AuthType") {
        return Some(if keeps(value, "auth/munge auth/slurm") {
            (
                false,
                "the kernel says who local users are; munge is not used",
            )
        } else {
            (true, "this authentication is not provided")
        });
    }
    if let Some(e) = EXPECTED.iter().find(|e| e.0.eq_ignore_ascii_case(key)) {
        return (!keeps(value, e.1)).then_some((e.2, e.3));
    }
    if let Some((_, why)) = MISSED.iter().find(|m| m.0.eq_ignore_ascii_case(key)) {
        return Some((true, why));
    }
    Some(if named(IRRELEVANT, key) {
        NO_EFFECT
    } else {
        TYPO
    })
}

/// An item of `SchedulerParameters` other than those that are read.
pub(crate) fn scheduler_parameter(name: &str) -> Verdict {
    const TIMING: &str = "
        batch_sched_delay bf_busy_nodes bf_continue bf_interval bf_max_job_assoc
        bf_max_job_part bf_max_job_start bf_max_job_user bf_max_job_user_part bf_max_time
        bf_min_age_reserve bf_min_prio_reserve bf_node_space_size bf_resolution
        bf_running_job_reserve bf_window bf_yield_interval bf_yield_sleep build_queue_timeout
        default_queue_depth defer defer_batch max_rpc_cnt max_sched_time partition_job_depth
        sched_interval sched_max_job_start sched_min_interval";
    const OTHER: &str = "
        allow_zero_lic bf_hetjob_immediate bf_hetjob_prio bf_job_part_count_reserve
        enable_user_top extra_constraints max_switch_wait no_env_cache nohold_on_prolog_fail
        pack_serial_at_end preempt_strict_order preempt_youngest_first reduce_completing_frag
        requeue_delay salloc_wait_nodes sbatch_wait_nodes spec_cores_first step_retry_count
        step_retry_time";
    if name == "max_array_tasks" {
        (true, "arrays are limited by MaxArraySize only")
    } else if named(TIMING, name) {
        POLLING
    } else if named(OTHER, name) {
        NO_EFFECT
    } else {
        (false, "unknown scheduler parameter; is it a typo?")
    }
}

/// A setting of a node other than those that are read.
pub(crate) fn node(key: &str) -> Verdict {
    if named("BcastAddr CpuBind Parameters Topology", key) {
        NO_EFFECT
    } else if named("CoreSpecCount CpuSpecList", key) {
        (true, "no cores are set aside; jobs may use all of them")
    } else if named("RestrictedCoresPerGPU", key) {
        (true, "no cores are reserved for GPU jobs")
    } else {
        TYPO
    }
}

/// A setting of a partition other than those that are read.
pub(crate) fn partition(key: &str, value: &str) -> Option<Verdict> {
    #[rustfmt::skip]
    const KEPT: &[(&str, &str, &str)] = &[
        ("AllocNodes", "all", "any host may submit to the partition"),
        ("AllowAccounts", "all", "there are no accounts; everyone may use the partition"),
        ("AllowQos", "all", "there is no QOS; everyone may use the partition"),
        ("DisableRootJobs", "no", "root may run jobs"),
        ("ExclusiveTopo", "no", "nodes are shared"),
        ("ExclusiveUser", "no", "users share nodes"),
        ("MaxCPUsPerNode", "unlimited", "jobs may use all CPUs of a node"),
        ("MaxCPUsPerSocket", "unlimited", "jobs may use all CPUs of a socket"),
        ("PreemptMode", "off", "no job is preempted"),

    ];
    const LOST: &str = "DefCpuPerGPU DenyAccounts DenyQos OverTimeLimit QOS SelectTypeParameters";
    const MINOR: &str = "Alternate CpuBind GraceTime JobDefaults LLN PowerDownOnIdle
        ResumeTimeout SuspendTime SuspendTimeout TRESBillingWeights Topology";
    if let Some((_, allowed, why)) = KEPT.iter().find(|k| k.0.eq_ignore_ascii_case(key)) {
        return (!keeps(value, allowed)).then_some((true, why));
    }
    Some(if named(LOST, key) {
        (true, "not supported for a partition")
    } else if named(MINOR, key) {
        NO_EFFECT
    } else {
        TYPO
    })
}

/// A setting of cgroup.conf other than those that are read.
pub(crate) fn cgroup(key: &str, value: &str) -> Option<Verdict> {
    const MINOR: &str = "
        AllowedDevicesFile AllowedKmemSpace CgroupAutomount CgroupMountpoint
        CgroupReleaseAgentDir CgroupSlice ConstrainKmemSpace EnableControllers
        EnableExtraControllers IgnoreSystemd IgnoreSystemdOnFailure MaxRAMPercent
        MaxSwapPercent MemorySwappiness MinRAMSpace SignalChildrenProcesses SystemdTimeout
        TaskAffinity";
    if key.eq_ignore_ascii_case("CgroupPlugin") {
        let v2 = keeps(value, "autodetect cgroup/v2");
        return (!v2).then_some((true, "only cgroup v2 is used"));
    }
    if key.eq_ignore_ascii_case("CgroupMountpoint") && value == "/sys/fs/cgroup" {
        return None;
    }
    Some(if named(MINOR, key) { NO_EFFECT } else { TYPO })
}
