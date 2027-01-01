//! Offline importer transferring historical Slurm `sacct -P` accounting dumps into
//! Purr's native Format-7 controller [`purr_store::Store`].

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use purr_core::bits::BitSet;
use purr_core::event::{Event, NameKind};
use purr_core::ids::{BlobId, GresIdx, JobId, NodeIdx, PartIdx};
use purr_core::job::{
    Alloc, ArrayTask, DeviceAlloc, Energy, Exit, Job, JobState, Measurements, NodeAlloc, NodeEnd,
    Reason, Step, StepId, Usage,
};
use purr_core::spec::{Cred, GresReq, JobKind, JobSpec, MemReq, Per, Resources, Stdio};
use purr_core::time::{Span, Time};
use purr_core::view::{HistoryFilter, Names};
use purr_store::{Options as StoreOptions, Store, StoreError};

/// CLI help text for `purr import-slurm`.
pub const HELP: &str = "\
usage: purr import-slurm --state-dir=DIR --sacct=FILE
Imports historical Slurm job and step accounting records (`sacct -P` with a header line)
into the Format-7 controller store in DIR while the controller daemon is stopped.

Options:
  --state-dir=DIR   Purr controller state directory (for example /var/lib/purr or
                    <StateSaveLocation>/purr)
  --sacct=FILE      Pipe-delimited `sacct -P` export with State and JobIDRaw or JobID
  -h, --help        Show this help text

Each new job needs a numeric UID or a User that resolves on this host.
Idempotent: job IDs already recorded in DIR's history are skipped without duplication.
";

/// Summary counts returned by [`import_sacct_file`].
#[non_exhaustive]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ImportReport {
    /// Finished jobs newly written to the Format-7 history store.
    pub imported_jobs: u64,
    /// Step rows folded into their parent job records.
    pub imported_steps: u64,
    /// Jobs skipped because their ID was already present in the store.
    pub skipped_existing: u64,
    /// Rows skipped because they were non-final (for example `PENDING` or `RUNNING`) or malformed.
    pub skipped_nonfinal: u64,
    /// Highest Slurm job ID observed across the input.
    pub max_job_id: u32,
}

/// Errors returned when importing a Slurm `sacct -P` dump into a Purr store.
#[non_exhaustive]
#[derive(Debug)]
pub enum ImportSlurmError {
    /// Command-line usage or argument error.
    Usage(Box<str>),
    /// Reading the `sacct` dump file failed.
    ReadSacct {
        /// Path that could not be read.
        path: Box<Path>,
        /// Underlying OS error.
        source: io::Error,
    },
    /// Opening or querying the target Format-7 controller store failed.
    Store(Box<StoreError>),
    /// Querying existing history records failed.
    HistoryQuery(io::Error),
    /// Applying a name-registration event to recovered state failed.
    StateApply(Box<str>),
    /// The `sacct -P` header lacked a required column.
    MissingColumn(&'static str),
    /// A new terminal job has neither a numeric UID nor a known local user.
    UnresolvedOwner(u32),
    /// A record has a different number of fields from the header.
    RowWidth {
        /// One-based physical line number in the export.
        line: usize,
        /// Number of columns in the header.
        expected: usize,
        /// Number of fields in the record.
        actual: usize,
    },
}

const _: () = assert!(std::mem::size_of::<ImportSlurmError>() <= 48);

impl fmt::Display for ImportSlurmError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Usage(msg) => f.write_str(msg),
            Self::ReadSacct { path, source } => write!(f, "{}: {source}", path.display()),
            Self::Store(err) => fmt::Display::fmt(err, f),
            Self::HistoryQuery(err) => write!(f, "failed to scan existing store history: {err}"),
            Self::StateApply(why) => write!(f, "failed to apply name event to state: {why}"),
            Self::MissingColumn(col) => {
                write!(f, "sacct dump header is missing required column `{col}`")
            }
            Self::UnresolvedOwner(id) => write!(
                f,
                "sacct job {id} needs a numeric UID or a User that resolves on this host"
            ),
            Self::RowWidth {
                line,
                expected,
                actual,
            } => write!(
                f,
                "sacct line {line} has {actual} fields, expected {expected}. Check for embedded pipes or newlines."
            ),
        }
    }
}

impl std::error::Error for ImportSlurmError {}

/// CLI entry point for `purr import-slurm`.
///
/// # Errors
///
/// Returns [`ImportSlurmError`] if required flags are missing, the store is locked by a running
/// controller, or reading/parsing the `sacct` export fails.
pub fn run_cli(args: &[String]) -> Result<ImportReport, ImportSlurmError> {
    let mut state_dir: Option<PathBuf> = None;
    let mut sacct_path: Option<PathBuf> = None;
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        let (flag, inline_val) = match arg.split_once('=') {
            Some((k, v)) => (k, Some(v)),
            None => (arg.as_str(), None),
        };
        let slot = match flag {
            "--state-dir" => &mut state_dir,
            "--sacct" => &mut sacct_path,
            _ => {
                return Err(ImportSlurmError::Usage(
                    format!("unknown option `{arg}`\n{HELP}").into_boxed_str(),
                ));
            }
        };
        let val = inline_val
            .map(str::to_owned)
            .or_else(|| iter.next().cloned())
            .filter(|v| !v.is_empty())
            .ok_or_else(|| {
                ImportSlurmError::Usage(format!("{flag} requires a path\n{HELP}").into_boxed_str())
            })?;
        *slot = Some(PathBuf::from(val));
    }
    let state_dir = state_dir.ok_or_else(|| {
        ImportSlurmError::Usage(format!("--state-dir=DIR is required\n{HELP}").into_boxed_str())
    })?;
    let sacct_path = sacct_path.ok_or_else(|| {
        ImportSlurmError::Usage(format!("--sacct=FILE is required\n{HELP}").into_boxed_str())
    })?;
    import_sacct_file(&state_dir, &sacct_path)
}

/// Import a pipe-delimited Slurm `sacct -P` file into the Purr controller store at `state_dir`.
///
/// # Errors
///
/// Returns [`ImportSlurmError`] if the export cannot be read, lacks `State` or a job ID
/// column, has inconsistent row widths or unresolved job owners, or if `state_dir`
/// is locked or damaged.
pub fn import_sacct_file(
    state_dir: &Path,
    sacct_path: &Path,
) -> Result<ImportReport, ImportSlurmError> {
    let text = fs::read_to_string(sacct_path).map_err(|source| ImportSlurmError::ReadSacct {
        path: sacct_path.into(),
        source,
    })?;
    let parsed = parse_sacct_psv(&text)?;
    let (mut store, mut state) = Store::open(state_dir, StoreOptions::default(), || {})
        .map_err(|e| ImportSlurmError::Store(Box::new(e)))?;

    let names = Names {
        cluster: String::new(),
        nodes: Arc::new(state.node_names.clone()),
        partitions: Arc::new(state.part_names.clone()),
        gres: Arc::new(state.gres_names.clone()),
    };
    let mut existing_ids = HashSet::new();
    store
        .history()
        .visit(&HistoryFilter::default(), &names, |job| {
            existing_ids.insert(job.id.0);
        })
        .map_err(ImportSlurmError::HistoryQuery)?;

    let mut report = ImportReport {
        skipped_nonfinal: parsed.skipped_nonfinal,
        max_job_id: parsed.max_job_id,
        ..ImportReport::default()
    };

    let mut part_idx_map: HashMap<String, PartIdx> = state
        .part_names
        .iter()
        .enumerate()
        .filter_map(|(i, n)| u16::try_from(i).ok().map(|idx| (n.clone(), PartIdx(idx))))
        .collect();
    let mut node_idx_map: HashMap<String, NodeIdx> = state
        .node_names
        .iter()
        .enumerate()
        .filter_map(|(i, n)| u32::try_from(i).ok().map(|idx| (n.clone(), NodeIdx(idx))))
        .collect();
    let mut gres_idx_map: HashMap<String, GresIdx> = state
        .gres_names
        .iter()
        .enumerate()
        .filter_map(|(i, n)| u8::try_from(i).ok().map(|idx| (n.clone(), GresIdx(idx))))
        .collect();

    let mut new_parts = Vec::new();
    let mut new_nodes = Vec::new();
    let mut new_gres = Vec::new();

    // Only allocate store names for jobs that will actually enter history.
    let mut jobs = Vec::new();
    for (&jid, draft) in &parsed.jobs {
        if existing_ids.contains(&jid) || state.jobs.get(JobId(jid)).is_some() {
            report.skipped_existing += 1;
            continue;
        }
        let Some(final_state) = draft.state.filter(|state| state.is_final()) else {
            report.skipped_nonfinal += 1;
            continue;
        };
        let owner = draft.owner.ok_or(ImportSlurmError::UnresolvedOwner(jid))?;
        jobs.push((jid, draft, final_state, owner));
        if !draft.partition.is_empty()
            && !part_idx_map.contains_key(&draft.partition)
            && let Ok(idx) = u16::try_from(part_idx_map.len())
        {
            part_idx_map.insert(draft.partition.clone(), PartIdx(idx));
            new_parts.push(draft.partition.clone());
        }
        if !draft.first_node.is_empty()
            && !node_idx_map.contains_key(&draft.first_node)
            && let Ok(idx) = u32::try_from(node_idx_map.len())
        {
            node_idx_map.insert(draft.first_node.clone(), NodeIdx(idx));
            new_nodes.push(draft.first_node.clone());
        }
        for kind in [("gpu", draft.gpus > 0), ("shard", draft.shards > 0)] {
            if kind.1
                && !gres_idx_map.contains_key(kind.0)
                && let Ok(idx) = u8::try_from(gres_idx_map.len())
            {
                gres_idx_map.insert(kind.0.to_owned(), GresIdx(idx));
                new_gres.push(kind.0.to_owned());
            }
        }
    }

    for (kind, added) in [
        (NameKind::Partition, new_parts),
        (NameKind::Node, new_nodes),
        (NameKind::Gres, new_gres),
    ] {
        if !added.is_empty() {
            let ev = Event::Named(kind, added);
            state
                .apply(&ev)
                .map_err(|e| ImportSlurmError::StateApply(e.to_string().into_boxed_str()))?;
            store.append(&ev);
        }
    }

    let mut pending_in_batch = 0_u32;
    for (jid, draft, final_state, owner) in jobs {
        let job = build_job(
            jid,
            draft,
            final_state,
            owner,
            &part_idx_map,
            &node_idx_map,
            &gres_idx_map,
        );
        report.imported_steps += draft.steps.len() as u64;
        store.append_history(&job);
        report.imported_jobs += 1;
        pending_in_batch += 1;
        if pending_in_batch >= 256 {
            store.commit();
            store.maybe_snapshot(&state);
            pending_in_batch = 0;
        }
    }
    store.commit_urgent();
    drop(store);
    Ok(report)
}

#[derive(Default)]
struct ParsedSacct {
    jobs: BTreeMap<u32, JobDraft>,
    skipped_nonfinal: u64,
    max_job_id: u32,
}

#[derive(Default)]
struct JobDraft {
    array: Option<ArrayTask>,
    name: String,
    owner: Option<(u32, u32)>,
    account: Option<String>,
    qos: Option<String>,
    wckey: Option<String>,
    partition: String,
    cwd: String,
    stdout: Option<String>,
    stderr: Option<String>,
    submit_line: String,
    first_node: String,
    nodes: u32,
    cpus: u32,
    mem_mb: u64,
    gpus: u32,
    shards: u32,
    submit: Option<Time>,
    eligible: Option<Time>,
    start: Option<Time>,
    end: Option<Time>,
    elapsed_secs: i64,
    limit: Span,
    state: Option<JobState>,
    cancelled_by: Option<u32>,
    exit: Exit,
    usage: Usage,
    parent_cpu: Option<(u64, u64)>,
    energy_joules: Option<u64>,
    steps: Vec<Step>,
}

fn parse_sacct_psv(text: &str) -> Result<ParsedSacct, ImportSlurmError> {
    let mut lines = text
        .lines()
        .enumerate()
        .filter(|(_, line)| !line.trim().is_empty());
    let (_, header) = lines
        .next()
        .ok_or(ImportSlurmError::MissingColumn("JobIDRaw"))?;
    let header = header.trim_end();
    let header = header.strip_suffix('|').unwrap_or(header);
    let cols: Vec<&str> = header.split('|').map(str::trim).collect();
    let col = |wanted: &str| cols.iter().position(|c| c.eq_ignore_ascii_case(wanted));
    let id_raw_col = col("JobIDRaw");
    let id_disp_col = col("JobID");
    if id_raw_col.is_none() && id_disp_col.is_none() {
        return Err(ImportSlurmError::MissingColumn("JobIDRaw"));
    }

    let c_name = col("JobName");
    let c_user = col("User");
    let c_uid = col("UID");
    let c_gid = col("GID");
    let c_account = col("Account");
    let c_qos = col("QOS");
    let c_wckey = col("WCKey");
    let c_part = col("Partition");
    let c_workdir = col("WorkDir");
    let c_stdout = col("StdOut");
    let c_stderr = col("StdErr");
    let c_submit_line = col("SubmitLine");
    let c_nodelist = col("NodeList");
    let c_nnodes = col("NNodes").or_else(|| col("ReqNodes"));
    let c_ncpus = col("NCPUS").or_else(|| col("ReqCPUS"));
    let c_req_mem = col("ReqMem");
    let c_req_tres = col("ReqTRES");
    let c_alloc_tres = col("AllocTRES");
    let c_submit = col("Submit");
    let c_eligible = col("Eligible");
    let c_start = col("Start");
    let c_end = col("End");
    let c_elapsed = col("ElapsedRaw");
    let c_limit = col("TimelimitRaw");
    let c_user_cpu = col("UserCPU");
    let c_sys_cpu = col("SystemCPU");
    let c_tot_cpu = col("TotalCPU");
    let c_max_rss = col("MaxRSS");
    let c_energy = col("ConsumedEnergyRaw");
    let c_state = col("State").ok_or(ImportSlurmError::MissingColumn("State"))?;
    let c_exit = col("ExitCode");

    let mut user_uid_cache: HashMap<String, (u32, u32)> = HashMap::new();
    let mut out = ParsedSacct::default();

    for (index, line) in lines {
        let fields: Vec<&str> = line.split('|').collect();
        // Some exports terminate every record with a pipe. Preserve empty fields,
        // including a blank last column, and accept just one extra terminator.
        let terminated =
            fields.len() == cols.len() + 1 && fields.last().is_some_and(|s| s.trim().is_empty());
        if fields.len() != cols.len() && !terminated {
            return Err(ImportSlurmError::RowWidth {
                line: index + 1,
                expected: cols.len(),
                actual: fields.len(),
            });
        }
        let get = |idx: Option<usize>| idx.and_then(|i| fields.get(i)).map_or("", |s| s.trim());

        let raw_tok = get(id_raw_col);
        let disp_tok = get(id_disp_col);
        let primary_tok = if raw_tok.is_empty() {
            disp_tok
        } else {
            raw_tok
        };
        let Some((jid, step_kind)) = parse_job_and_step(primary_tok, disp_tok) else {
            out.skipped_nonfinal += 1;
            continue;
        };
        if jid == 0 {
            out.skipped_nonfinal += 1;
            continue;
        }
        out.max_job_id = out.max_job_id.max(jid);

        let (row_state, row_cancelled_by) = parse_state(get(Some(c_state)));
        let row_exit = parse_exit(get(c_exit));
        let row_start = parse_timestamp(get(c_start));
        let row_end = parse_timestamp(get(c_end));
        let row_elapsed = get(c_elapsed)
            .parse::<i64>()
            .ok()
            .filter(|s| (0..Span::UNLIMITED.secs()).contains(s))
            .unwrap_or(0);
        let row_usage = parse_usage(
            get(c_user_cpu),
            get(c_sys_cpu),
            get(c_tot_cpu),
            get(c_max_rss),
        );
        let row_energy = parse_optional_u64(get(c_energy));
        let row_cpus = get(c_ncpus).parse::<u32>().unwrap_or(1).max(1);
        let row_nodes = get(c_nnodes).parse::<u32>().unwrap_or(1).max(1);

        let draft = out.jobs.entry(jid).or_default();
        // Parent CPU totals already include the steps. Retain step CPU as a
        // fallback for blank or zero totals, regardless of the order of rows.
        if matches!(step_kind, StepRow::Parent(_)) {
            if row_usage.user_us != 0 || row_usage.sys_us != 0 {
                draft.parent_cpu = Some((row_usage.user_us, row_usage.sys_us));
            }
            draft.usage.max_rss_kb = draft.usage.max_rss_kb.max(row_usage.max_rss_kb);
            draft.usage.mem_peak_kb = draft.usage.max_rss_kb;
        } else {
            draft.usage = draft.usage.plus(row_usage);
        }
        if let Some(ej) = row_energy {
            draft.energy_joules = Some(draft.energy_joules.map_or(ej, |prev| prev.max(ej)));
        }

        match step_kind {
            StepRow::Parent(array_task) => {
                if array_task.is_some() {
                    draft.array = array_task;
                }
                if !get(c_name).is_empty() {
                    get(c_name).clone_into(&mut draft.name);
                }
                draft.owner =
                    resolve_cred(get(c_uid), get(c_gid), get(c_user), &mut user_uid_cache);
                draft.account = non_empty(get(c_account));
                draft.qos = non_empty(get(c_qos));
                draft.wckey = non_empty(get(c_wckey));
                if let Some(first_part) = get(c_part).split(',').next().filter(|p| !p.is_empty()) {
                    first_part.clone_into(&mut draft.partition);
                }
                if !get(c_workdir).is_empty() {
                    get(c_workdir).clone_into(&mut draft.cwd);
                }
                draft.stdout = non_empty(get(c_stdout));
                draft.stderr = non_empty(get(c_stderr));
                if !get(c_submit_line).is_empty() {
                    get(c_submit_line).clone_into(&mut draft.submit_line);
                }
                draft.first_node = first_node_of(get(c_nodelist));
                let tres_src = if get(c_alloc_tres).is_empty() {
                    get(c_req_tres)
                } else {
                    get(c_alloc_tres)
                };
                let (t_nodes, t_cpus, t_mem, t_gpus, t_shards) = parse_tres(tres_src);
                draft.nodes = if t_nodes > 0 { t_nodes } else { row_nodes };
                draft.cpus = if t_cpus > 0 { t_cpus } else { row_cpus };
                draft.mem_mb = if t_mem > 0 {
                    t_mem
                } else {
                    parse_mem_mb(get(c_req_mem), draft.cpus, draft.nodes)
                };
                draft.gpus = t_gpus;
                draft.shards = t_shards;
                draft.submit = parse_timestamp(get(c_submit));
                draft.eligible = parse_timestamp(get(c_eligible));
                draft.start = row_start;
                draft.end = row_end;
                draft.elapsed_secs = row_elapsed;
                draft.limit = parse_limit_mins(get(c_limit));
                draft.state = row_state;
                draft.cancelled_by = row_cancelled_by;
                draft.exit = row_exit;
            }
            StepRow::Step(Some(step_id)) => {
                let s_start = row_start.or(draft.start).unwrap_or(Time(0));
                let s_end = row_end
                    .or(draft.end)
                    .unwrap_or_else(|| s_start + Span::from_secs(row_elapsed));
                draft.steps.push(Step {
                    id: step_id,
                    name: if get(c_name).is_empty() {
                        match step_id {
                            StepId::Batch => "batch".to_owned(),
                            StepId::Num(n) => n.to_string(),
                        }
                    } else {
                        get(c_name).to_owned()
                    },
                    start: s_start,
                    end: s_end,
                    exit: row_exit,
                    state: row_state.unwrap_or(JobState::Completed),
                    tasks: 1,
                    cpus: row_cpus,
                    nodes: row_nodes,
                    usage: row_usage,
                });
            }
            StepRow::Step(None) => {
                // `.extern` or auxiliary step: usage already folded into parent job.
            }
        }
    }
    Ok(out)
}

fn build_job(
    jid: u32,
    draft: &JobDraft,
    state: JobState,
    (uid, gid): (u32, u32),
    parts: &HashMap<String, PartIdx>,
    nodes: &HashMap<String, NodeIdx>,
    gres_map: &HashMap<String, GresIdx>,
) -> Job {
    let submit = draft
        .submit
        .or(draft.eligible)
        .or(draft.start)
        .or(draft.end)
        .unwrap_or(Time(0));
    let eligible = draft.eligible.unwrap_or(submit);
    let end_time = draft
        .end
        .or_else(|| draft.start.map(|s| s + Span::from_secs(draft.elapsed_secs)))
        .unwrap_or(eligible);
    let start_time = draft.start.or_else(|| {
        (draft.elapsed_secs > 0).then(|| Time((end_time.0 - draft.elapsed_secs * 1000).max(0)))
    });

    let per_node_cpus = draft.cpus.div_ceil(draft.nodes.max(1)).max(1);
    let per_node_mem = draft.mem_mb.div_ceil(u64::from(draft.nodes.max(1)));
    let mut gres_reqs = Vec::new();
    if draft.gpus > 0 {
        gres_reqs.push(GresReq {
            kind: "gpu".to_owned(),
            model: None,
            count: draft.gpus.div_ceil(draft.nodes.max(1)),
            per: Per::Node,
        });
    }
    if draft.shards > 0 {
        gres_reqs.push(GresReq {
            kind: "shard".to_owned(),
            model: None,
            count: draft.shards.div_ceil(draft.nodes.max(1)),
            per: Per::Node,
        });
    }

    let spec = JobSpec {
        kind: JobKind::Batch,
        name: if draft.name.is_empty() {
            format!("slurm-{jid}")
        } else {
            draft.name.clone()
        },
        cred: Cred {
            uid,
            gid,
            groups: Vec::new(),
        },
        partitions: if draft.partition.is_empty() {
            Vec::new()
        } else {
            vec![draft.partition.clone()]
        },
        res: Resources {
            min_nodes: draft.nodes.max(1),
            max_nodes: Some(draft.nodes.max(1)),
            ntasks: Some(draft.nodes.max(1)),
            cpus_per_task: Some(per_node_cpus),
            mem: (per_node_mem > 0).then_some(MemReq::PerNode(per_node_mem)),
            gres: gres_reqs,
            ..Resources::default()
        },
        limit: (draft.limit != Span::UNLIMITED).then_some(draft.limit),
        script: None,
        env: BlobId::default(),
        argv: Vec::new(),
        script_path: String::new(),
        cwd: if draft.cwd.is_empty() {
            "/tmp".to_owned()
        } else {
            draft.cwd.clone()
        },
        stdio: Stdio {
            stdin: None,
            stdout: draft.stdout.clone(),
            stderr: draft.stderr.clone(),
            append: None,
        },
        account: draft.account.clone(),
        qos: draft.qos.clone(),
        wckey: draft.wckey.clone(),
        submit_line: draft.submit_line.clone(),
        labels: vec![("purr.imported_from".to_owned(), "slurm".to_owned())],
        ..JobSpec::default()
    };

    let mut usage = draft.usage;
    if let Some((user_us, sys_us)) = draft.parent_cpu {
        usage.user_us = user_us;
        usage.sys_us = sys_us;
    }
    if let Some(joules) = draft.energy_joules.filter(|&j| j > 0) {
        let elapsed_us = u64::try_from(draft.elapsed_secs.max(1))
            .unwrap_or(1)
            .saturating_mul(1_000_000);
        usage.measurements = Some(Measurements {
            energy: Some(Energy {
                mj: joules.saturating_mul(1000),
                observed_us: elapsed_us,
            }),
            ..Measurements::default()
        });
    }

    let alloc = start_time.and_then(|_| {
        let node_idx = nodes.get(&draft.first_node).copied()?;
        let mut dev_allocs = Vec::new();
        if draft.gpus > 0
            && let Some(&gidx) = gres_map.get("gpu")
        {
            dev_allocs.push(DeviceAlloc {
                kind: gidx,
                device: 0,
                units: draft.gpus,
            });
        }
        if draft.shards > 0
            && let Some(&sidx) = gres_map.get("shard")
        {
            dev_allocs.push(DeviceAlloc {
                kind: sidx,
                device: 0,
                units: draft.shards,
            });
        }
        Some(Arc::new(Alloc {
            nodes: vec![NodeAlloc {
                node: node_idx,
                cores: BitSet::default(),
                cpus: draft.cpus,
                mem_mb: draft.mem_mb,
                tasks: 1,
                devices: dev_allocs,
                counts: Vec::new(),
                application: None,
            }],
            guest: false,
            grace: Span(0),
            billing: u64::from(draft.cpus),
            assoc: 0,
            licenses: Vec::new(),
        }))
    });

    let (reason, node_end) = match state {
        JobState::Failed => {
            let why = if draft.exit.signal != 0 {
                Reason::RaisedSignal
            } else {
                Reason::NonZeroExitCode
            };
            (why, NodeEnd::Ended)
        }
        JobState::Timeout => (Reason::TimeLimit, NodeEnd::TimeLimit),
        JobState::OutOfMemory => (Reason::OutOfMemory, NodeEnd::OutOfMemory),
        JobState::NodeFail | JobState::BootFail => (Reason::NodeDown, NodeEnd::BadNode),
        JobState::Deadline => (Reason::Deadline, NodeEnd::TimeLimit),
        JobState::Completed
        | JobState::Cancelled
        | JobState::Preempted
        | JobState::Pending
        | JobState::Running
        | JobState::Suspended => (Reason::None, NodeEnd::Ended),
    };

    let job_parts = parts
        .get(&draft.partition)
        .copied()
        .into_iter()
        .collect::<Vec<_>>();

    Job {
        id: JobId(jid),
        array: draft.array,
        spec: Arc::new(spec),
        parts: job_parts,
        state,
        ending: None,
        reason,
        note: None,
        hold: None,
        priority: 1_000_000,
        priority_fixed: false,
        submit,
        eligible,
        start: start_time,
        end: Some(end_time),
        limit: draft.limit,
        uncut: None,
        attempt: 0,
        launch_failures: 0,
        alloc,
        active: BitSet::default(),
        exit: draft.exit,
        cancelled_by: draft.cancelled_by,
        usage,
        steps: draft.steps.clone(),
        tail: None,
        machines: Vec::new(),
        node_end,
        suspended: None,
        suspended_for: Span(0),
        work: None,
        trace: None,
        accrual: None,
        suspend_cause: None,
        resumed_at: None,
    }
}

enum StepRow {
    Parent(Option<ArrayTask>),
    Step(Option<StepId>),
}

fn parse_job_and_step(primary: &str, display: &str) -> Option<(u32, StepRow)> {
    let (job_part, step_part) = match primary.split_once('.') {
        Some((j, s)) => (j, Some(s)),
        None => (primary, display.split_once('.').map(|(_, s)| s)),
    };
    let jid = if let Some((base_s, _)) = job_part.split_once('_') {
        base_s.parse::<u32>().ok()?
    } else {
        job_part.parse::<u32>().ok()?
    };
    if let Some(step_name) = step_part {
        let step_id = if step_name.eq_ignore_ascii_case("batch") {
            Some(StepId::Batch)
        } else if step_name.eq_ignore_ascii_case("extern") {
            None
        } else {
            step_name.parse::<u32>().ok().map(StepId::Num)
        };
        return Some((jid, StepRow::Step(step_id)));
    }
    let disp_base = display.split('.').next().unwrap_or("");
    let array = disp_base.split_once('_').and_then(|(b, t)| {
        let base = b.parse::<u32>().ok()?;
        let task = t
            .trim_matches(|c| c == '[' || c == ']')
            .parse::<u32>()
            .ok()?;
        Some(ArrayTask {
            base: JobId(base),
            task,
        })
    });
    Some((jid, StepRow::Parent(array)))
}

fn parse_state(raw: &str) -> (Option<JobState>, Option<u32>) {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return (None, None);
    }
    let mut words = trimmed.split_whitespace();
    let head = words.next().unwrap_or("").trim_end_matches('+');
    let state = match head.to_ascii_uppercase().as_str() {
        "COMPLETED" => Some(JobState::Completed),
        "FAILED" => Some(JobState::Failed),
        "CANCELLED" => Some(JobState::Cancelled),
        "TIMEOUT" => Some(JobState::Timeout),
        "OUT_OF_MEMORY" | "OOM" => Some(JobState::OutOfMemory),
        "NODE_FAIL" => Some(JobState::NodeFail),
        "PREEMPTED" => Some(JobState::Preempted),
        "BOOT_FAIL" => Some(JobState::BootFail),
        "DEADLINE" => Some(JobState::Deadline),
        "PENDING" => Some(JobState::Pending),
        "RUNNING" | "COMPLETING" => Some(JobState::Running),
        "SUSPENDED" => Some(JobState::Suspended),
        _ => None,
    };
    let cancelled_by = if state == Some(JobState::Cancelled) {
        words
            .skip_while(|w| !w.eq_ignore_ascii_case("by"))
            .nth(1)
            .and_then(|u| u.parse::<u32>().ok())
    } else {
        None
    };
    (state, cancelled_by)
}

fn parse_exit(raw: &str) -> Exit {
    let Some((c, s)) = raw.trim().split_once(':') else {
        return Exit::default();
    };
    Exit {
        code: c.parse::<u8>().unwrap_or(0),
        signal: s.parse::<u8>().unwrap_or(0),
    }
}

fn resolve_cred(
    uid_s: &str,
    gid_s: &str,
    user_s: &str,
    cache: &mut HashMap<String, (u32, u32)>,
) -> Option<(u32, u32)> {
    if let Ok(uid) = uid_s.parse::<u32>() {
        let gid = gid_s.parse::<u32>().unwrap_or(uid);
        return Some((uid, gid));
    }
    if user_s.is_empty() {
        return None;
    }
    if let Some(&pair) = cache.get(user_s) {
        return Some(pair);
    }
    let user = purr_sys::user::by_name(user_s)?;
    let pair = (user.uid, user.gid);
    cache.insert(user_s.to_owned(), pair);
    Some(pair)
}

fn non_empty(s: &str) -> Option<String> {
    let t = s.trim();
    (!t.is_empty() && !t.eq_ignore_ascii_case("None") && !t.eq_ignore_ascii_case("Unknown"))
        .then(|| t.to_owned())
}

fn first_node_of(nodelist: &str) -> String {
    let t = nodelist.trim();
    if t.is_empty() || t.eq_ignore_ascii_case("None assigned") || t.eq_ignore_ascii_case("None") {
        return String::new();
    }
    if let Some((prefix, rest)) = t.split_once('[') {
        let first_idx = rest.split(&[',', '-', ']'][..]).next().unwrap_or("");
        return format!("{prefix}{first_idx}");
    }
    t.split(',').next().unwrap_or("").trim().to_owned()
}

fn parse_tres(tres: &str) -> (u32, u32, u64, u32, u32) {
    let mut nodes = 0_u32;
    let mut cpus = 0_u32;
    let mut mem_mb = 0_u64;
    let mut gpus = 0_u32;
    let mut shards = 0_u32;
    for item in tres.split(',') {
        let Some((k, v)) = item.trim().split_once('=') else {
            continue;
        };
        match k {
            "node" => nodes = v.parse().unwrap_or(0),
            "cpu" => cpus = v.parse().unwrap_or(0),
            "mem" => mem_mb = parse_size_mb(v),
            "gres/gpu" => gpus = v.parse().unwrap_or(0),
            "gres/shard" => shards = v.parse().unwrap_or(0),
            _ => {}
        }
    }
    (nodes, cpus, mem_mb, gpus, shards)
}

fn parse_mem_mb(raw: &str, cpus: u32, nodes: u32) -> u64 {
    let t = raw.trim();
    if t.is_empty() {
        return 0;
    }
    let per_cpu = t.ends_with('c') || t.ends_with('C');
    let per_node = t.ends_with('n') || t.ends_with('N');
    let core = t.trim_end_matches(&['c', 'C', 'n', 'N'][..]);
    let base = parse_size_mb(core);
    if per_cpu {
        base.saturating_mul(u64::from(cpus.max(1)))
    } else if per_node {
        base.saturating_mul(u64::from(nodes.max(1)))
    } else {
        base
    }
}

fn parse_size_mb(raw: &str) -> u64 {
    let t = raw.trim();
    if t.is_empty() {
        return 0;
    }
    let (num_s, unit_s) = match t.find(|c: char| c.is_ascii_alphabetic()) {
        Some(idx) => t.split_at(idx),
        None => (t, "M"),
    };
    let Ok(val) = num_s.parse::<f64>() else {
        return 0;
    };
    let mb = match unit_s.chars().next().map(|c| c.to_ascii_uppercase()) {
        Some('K') => val / 1024.0,
        Some('G') => val * 1024.0,
        Some('T') => val * 1024.0 * 1024.0,
        Some('P') => val * 1024.0 * 1024.0 * 1024.0,
        _ => val,
    };
    if mb.is_finite() && mb > 0.0 {
        mb.ceil() as u64
    } else {
        0
    }
}

fn parse_rss_kb(raw: &str) -> u64 {
    let t = raw.trim();
    if t.is_empty() {
        return 0;
    }
    let (num_s, unit_s) = match t.find(|c: char| c.is_ascii_alphabetic()) {
        Some(idx) => t.split_at(idx),
        None => (t, "B"),
    };
    let Ok(val) = num_s.parse::<f64>() else {
        return 0;
    };
    let kb = match unit_s.chars().next().map(|c| c.to_ascii_uppercase()) {
        Some('B') => val / 1024.0,
        Some('M') => val * 1024.0,
        Some('G') => val * 1024.0 * 1024.0,
        Some('T') => val * 1024.0 * 1024.0 * 1024.0,
        _ => val,
    };
    if kb.is_finite() && kb > 0.0 {
        kb.ceil() as u64
    } else {
        0
    }
}

fn parse_cpu_time_us(raw: &str) -> u64 {
    let t = raw.trim();
    if t.is_empty() {
        return 0;
    }
    let (days, hms) = match t.split_once('-') {
        Some((d, rest)) => (d.parse::<u64>().unwrap_or(0), rest),
        None => (0, t),
    };
    let parts: Vec<&str> = hms.split(':').collect();
    let (hours, mins, secs_s) = match parts.as_slice() {
        [h, m, s] => (
            h.parse::<u64>().unwrap_or(0),
            m.parse::<u64>().unwrap_or(0),
            *s,
        ),
        [m, s] => (0, m.parse::<u64>().unwrap_or(0), *s),
        [s] => (0, 0, *s),
        _ => return 0,
    };
    let secs_f = secs_s.parse::<f64>().unwrap_or(0.0);
    let base_secs = days
        .saturating_mul(86_400)
        .saturating_add(hours.saturating_mul(3600))
        .saturating_add(mins.saturating_mul(60));
    base_secs
        .saturating_mul(1_000_000)
        .saturating_add((secs_f.max(0.0) * 1_000_000.0) as u64)
}

fn parse_usage(user_s: &str, sys_s: &str, total_s: &str, max_rss_s: &str) -> Usage {
    let mut user_us = parse_cpu_time_us(user_s);
    let sys_us = parse_cpu_time_us(sys_s);
    if user_us == 0 && sys_us == 0 {
        user_us = parse_cpu_time_us(total_s);
    }
    let rss_kb = parse_rss_kb(max_rss_s);
    Usage {
        user_us,
        sys_us,
        max_rss_kb: rss_kb,
        mem_peak_kb: rss_kb,
        ..Usage::default()
    }
}

fn parse_optional_u64(raw: &str) -> Option<u64> {
    let t = raw.trim();
    if t.is_empty() || t.eq_ignore_ascii_case("Unknown") {
        None
    } else {
        t.parse::<u64>().ok()
    }
}

fn parse_limit_mins(raw: &str) -> Span {
    let t = raw.trim();
    if t.is_empty()
        || t.eq_ignore_ascii_case("UNLIMITED")
        || t.eq_ignore_ascii_case("Partition_Limit")
    {
        return Span::UNLIMITED;
    }
    t.parse::<i64>()
        .ok()
        .filter(|m| (1..=Span::UNLIMITED.secs() / 60).contains(m))
        .map_or(Span::UNLIMITED, Span::from_mins)
}

fn parse_timestamp(raw: &str) -> Option<Time> {
    let t = raw.trim();
    if t.is_empty()
        || t == "0"
        || t.eq_ignore_ascii_case("Unknown")
        || t.eq_ignore_ascii_case("None")
        || t.eq_ignore_ascii_case("N/A")
    {
        return None;
    }
    if let Ok(secs) = t.parse::<i64>() {
        return (1..Time::FAR.secs())
            .contains(&secs)
            .then(|| Time::from_secs(secs));
    }
    // Fallback for ISO-8601 `YYYY-MM-DDTHH:MM:SS` timestamps when exported without SLURM_TIME_FORMAT=%s.
    let (date_s, time_s) = t.split_once('T').or_else(|| t.split_once(' '))?;
    let mut d_parts = date_s.split('-');
    let year = d_parts.next()?.parse::<i64>().ok()?;
    let month = d_parts.next()?.parse::<u32>().ok()?;
    let day = d_parts.next()?.parse::<u32>().ok()?;
    if !(1970..=9999).contains(&year) || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let clean_time = time_s.trim_end_matches('Z').split('+').next()?;
    let mut t_parts = clean_time.split(':');
    let hour = t_parts.next()?.parse::<i64>().ok()?;
    let min = t_parts.next()?.parse::<i64>().ok()?;
    let sec = t_parts
        .next()
        .unwrap_or("0")
        .split('.')
        .next()?
        .parse::<i64>()
        .ok()?;
    if !(0..24).contains(&hour) || !(0..60).contains(&min) || !(0..=60).contains(&sec) {
        return None;
    }
    let days = days_from_civil(year, month, day);
    let secs = days * 86_400 + hour * 3600 + min * 60 + sec;
    (secs > 0).then(|| Time::from_secs(secs))
}

/// Howard Hinnant's civil-date to Unix-day algorithm.
const fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = year - if month <= 2 { 1 } else { 0 };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let m = month as u64;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + (day as u64) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + (doe as i64) - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_incomplete_headers_and_shifted_records_before_opening_store() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = dir.path().join("store");
        let export = dir.path().join("sacct.psv");
        for (input, missing) in [
            ("\n", "JobIDRaw"),
            ("JobName|State\n", "JobIDRaw"),
            ("JobID|JobName\n1|train\n", "State"),
        ] {
            fs::write(&export, input).expect("write sample");
            assert!(matches!(
                import_sacct_file(&store, &export),
                Err(ImportSlurmError::MissingColumn(col)) if col == missing
            ));
        }
        for (row, count) in [("2|short", 2), ("2|split|name|COMPLETED", 4)] {
            let input = format!("JobIDRaw|JobName|State\n1|ok|COMPLETED\n\n{row}\n");
            fs::write(&export, input).expect("write sample");
            assert!(matches!(
                import_sacct_file(&store, &export),
                Err(ImportSlurmError::RowWidth {
                    line: 4,
                    expected: 3,
                    actual,
                }) if actual == count
            ));
        }
        assert!(!store.exists());
    }

    #[test]
    fn accepts_empty_columns_with_or_without_a_record_terminator() {
        for terminator in ["", "|"] {
            let input = format!(
                "JobID|JobName|State|ExitCode{terminator}\r\n7||FAILED|2:0{terminator}\r\n8|demo|COMPLETED|{terminator}\r\n"
            );
            let parsed = parse_sacct_psv(&input).expect("valid export");
            assert_eq!(parsed.jobs[&7].state, Some(JobState::Failed));
            assert_eq!(parsed.jobs[&7].exit.code, 2);
            assert_eq!(parsed.jobs[&8].state, Some(JobState::Completed));
            assert_eq!(parsed.jobs[&8].exit, Exit::default());
        }
    }

    #[test]
    fn rejects_unresolved_owners_before_writing_any_history() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = dir.path().join("store");
        let export = dir.path().join("sacct.psv");
        fs::write(
            &export,
            "JobID|State|UID|User\n1|COMPLETED|1000|\n2|FAILED||\n",
        )
        .expect("write sample");
        assert!(matches!(
            import_sacct_file(&store, &export),
            Err(ImportSlurmError::UnresolvedOwner(2))
        ));
        fs::write(&export, "JobID|State|UID\n1|COMPLETED|1000\n2|FAILED|0\n")
            .expect("write sample");
        let report = import_sacct_file(&store, &export).expect("corrected input");
        assert_eq!(report.imported_jobs, 2);
        let mut cache = HashMap::new();
        assert_eq!(resolve_cred("unknown", "", "bad\0name", &mut cache), None);
        assert_eq!(resolve_cred("0", "0", "", &mut cache), Some((0, 0)));
    }

    #[test]
    fn out_of_range_times_cannot_wrap_during_unit_conversion() {
        let input = format!(
            "JobID|State|Start|ElapsedRaw|TimelimitRaw\n7|COMPLETED|{0}|{0}|{0}\n",
            i64::MAX
        );
        let parsed = parse_sacct_psv(&input).expect("valid columns");
        let draft = &parsed.jobs[&7];
        assert_eq!(draft.start, None);
        assert_eq!(draft.limit, Span::UNLIMITED);
        assert_eq!(draft.elapsed_secs, 0);
        assert_eq!(parse_timestamp("9223372036854775807-01-02T03:04:05"), None);
        assert_eq!(
            parse_timestamp("2026-01-02T9223372036854775807:04:05"),
            None
        );
    }

    #[test]
    fn parent_cpu_supersedes_step_totals_in_either_order_but_preserves_step_usage() {
        let export = "\
JobIDRaw|State|UserCPU|SystemCPU|TotalCPU|MaxRSS
7|COMPLETED|10|3|13|16M
7.batch|COMPLETED|8|2|10|64M
7.0|COMPLETED|2|1|3|8M
8.0|COMPLETED|2|1|3|8M
8|COMPLETED|||4|16M
9.batch|COMPLETED|3|1|4|2M
9|COMPLETED||||
9.extern|COMPLETED|1|1|2|4M
";
        let parsed = parse_sacct_psv(export).expect("valid export");
        let job = |id| {
            build_job(
                id,
                &parsed.jobs[&id],
                JobState::Completed,
                (1000, 1000),
                &HashMap::new(),
                &HashMap::new(),
                &HashMap::new(),
            )
        };
        let first = job(7);
        assert_eq!(first.usage.user_us, 10_000_000);
        assert_eq!(first.usage.sys_us, 3_000_000);
        assert_eq!(first.usage.max_rss_kb, 64 * 1024);
        assert_eq!(first.steps[0].usage.user_us, 8_000_000);
        let second = job(8);
        assert_eq!(second.usage.user_us, 4_000_000);
        assert_eq!(second.usage.sys_us, 0);
        assert_eq!(second.usage.max_rss_kb, 16 * 1024);
        let fallback = job(9);
        assert_eq!(fallback.usage.user_us, 4_000_000);
        assert_eq!(fallback.usage.sys_us, 2_000_000);
        assert_eq!(fallback.steps.len(), 1);
    }

    #[test]
    fn imports_slurm_sacct_jobs_and_steps_idempotently() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store_dir = dir.path().join("store");
        let sacct_file = dir.path().join("sacct.psv");

        let sample = "\
JobIDRaw|JobID|JobName|User|UID|GID|Account|QOS|WCKey|Partition|WorkDir|StdOut|StdErr|SubmitLine|NodeList|NNodes|NCPUS|ReqMem|ReqTRES|AllocTRES|Submit|Eligible|Start|End|ElapsedRaw|TimelimitRaw|UserCPU|SystemCPU|TotalCPU|MaxRSS|ConsumedEnergyRaw|State|ExitCode
42|42|train_llm|alice|1000|1000|ml|high|proj-a|main|/work/llm|/work/llm/slurm-42.out|/work/llm/slurm-42.err|sbatch train.sh|node[01-02]|2|16|64G|billing=16,cpu=16,gres/gpu=2,mem=64G,node=2|billing=16,cpu=16,gres/gpu=2,mem=64G,node=2|1700000000|1700000010|1700000020|1700003620|3600|120|00:00.000|00:00.000|00:00.000|||COMPLETED|0:0
42.batch|42.batch|batch||||||||||||node01|1|8||||||1700000020|1700003620|3600||01:10:00|00:05:00|01:15:00|16384M|7200|COMPLETED|0:0
43|43_2|sweep_arr|alice|1000|1000|ml|normal||main|/work/llm|/work/llm/slurm-43_2.out||sbatch --array=1-4 sweep.sh|node01|1|4|8G|cpu=4,mem=8G,node=1|cpu=4,mem=8G,node=1|2026-11-15T10:00:00|2026-11-15T10:00:00|2026-11-15T10:01:00|2026-11-15T10:02:00|60|30|00:40.500|00:02.000|00:42.500|512M||CANCELLED by 1000|0:15
44|44|still_waiting|alice|1000|1000|ml|normal||main|/work/llm||||None assigned|1|2|4G|cpu=2,mem=4G,node=1||1700004000|1700004000|Unknown|Unknown|0|60||||||PENDING|0:0
";
        fs::write(&sacct_file, sample).expect("write sample");

        let first = import_sacct_file(&store_dir, &sacct_file).expect("first import");
        assert_eq!(first.imported_jobs, 2);
        assert_eq!(first.imported_steps, 1);
        assert_eq!(first.skipped_existing, 0);
        assert_eq!(first.skipped_nonfinal, 1);
        assert_eq!(first.max_job_id, 44);

        // Second run must be 100% idempotent.
        let second = import_sacct_file(&store_dir, &sacct_file).expect("second import");
        assert_eq!(second.imported_jobs, 0);
        assert_eq!(second.skipped_existing, 2);

        // Reopen store and verify native Purr history query returns exact fields.
        let (reopened, state) =
            Store::open(&store_dir, StoreOptions::default(), || {}).expect("reopen");
        let names = Names {
            cluster: "manifold".to_owned(),
            nodes: Arc::new(state.node_names),
            partitions: Arc::new(state.part_names),
            gres: Arc::new(state.gres_names),
        };
        let mut records = reopened
            .history()
            .query(&HistoryFilter::default(), &names)
            .expect("query history");
        records.sort_by_key(|j| j.id.0);
        assert_eq!(records.len(), 2);

        let j42 = &records[0];
        assert_eq!(j42.id, JobId(42));
        assert_eq!(j42.spec.name, "train_llm");
        assert_eq!(j42.spec.account.as_deref(), Some("ml"));
        assert_eq!(j42.spec.qos.as_deref(), Some("high"));
        assert_eq!(j42.spec.wckey.as_deref(), Some("proj-a"));
        assert_eq!(
            j42.spec.stdio.stdout.as_deref(),
            Some("/work/llm/slurm-42.out")
        );
        assert_eq!(j42.state, JobState::Completed);
        assert_eq!(j42.usage.max_rss_kb, 16_384 * 1024);
        assert_eq!(j42.usage.user_us, 4200 * 1_000_000);
        assert_eq!(j42.steps.len(), 1);
        assert_eq!(j42.steps[0].id, StepId::Batch);
        assert_eq!(
            j42.usage.measurements.and_then(|m| m.energy).map(|e| e.mj),
            Some(7_200_000)
        );

        let j43 = &records[1];
        assert_eq!(j43.id, JobId(43));
        assert_eq!(
            j43.array,
            Some(ArrayTask {
                base: JobId(43),
                task: 2,
            })
        );
        assert_eq!(j43.state, JobState::Cancelled);
        assert_eq!(j43.cancelled_by, Some(1000));
        assert_eq!(
            j43.exit,
            Exit {
                code: 0,
                signal: 15
            }
        );
    }
}
