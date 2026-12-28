//! The environment of a job: what is passed on of the submitter's, and what says how the job
//! was asked for.

use std::ffi::OsString;
use std::io::Read as _;
use std::os::unix::ffi::{OsStrExt, OsStringExt};

use super::{Cmd, Halt, Settings, hostname, mpi, plugins};

/// An environment as it is put together.
pub(crate) type Environment = Vec<(OsString, OsString)>;

/// What MPI launchers pass to the steps that start their helpers.
const LAUNCHER: &str = "--external-launcher";

/// The environment as jobs carry it: NUL-terminated `NAME=value` strings.
pub(crate) fn blob(env: &Environment) -> Vec<u8> {
    let mut out = Vec::new();
    for (name, value) in env {
        out.extend_from_slice(name.as_bytes());
        out.push(b'=');
        out.extend_from_slice(value.as_bytes());
        out.push(0);
    }
    out
}

pub(crate) fn lookup<'e>(env: &'e Environment, name: &str) -> Option<&'e OsString> {
    env.iter().find(|e| e.0 == name).map(|e| &e.1)
}

pub(crate) fn put(env: &mut Environment, name: impl Into<OsString>, value: impl Into<OsString>) {
    let (name, value) = (name.into(), value.into());
    match env.iter_mut().find(|e| e.0 == name) {
        Some(e) => e.1 = value,
        None => env.push((name, value)),
    }
}

/// Variables that describe the enclosing job. Left in the environment of a new one, they
/// would be taken for its own, and for defaults of its steps.
pub(crate) fn drop_outer_job(env: &mut Environment) {
    const PREFIXES: [&str; 5] = [
        "SLURM_STEP_",
        "SLURM_ARRAY_",
        "SLURM_MEM_PER_",
        "SLURM_CPU_BIND",
        "SLURM_MEM_BIND",
    ];
    const NAMES: [&str; 17] = [
        "SLURM_CORE_SPEC",
        "SLURM_THREAD_SPEC",
        "SLURM_STEPID",
        "SLURM_RESTART_COUNT",
        "SLURM_NTASKS",
        "SLURM_NPROCS",
        "SLURM_CPUS_PER_TASK",
        "SLURM_CPUS_PER_GPU",
        "SLURM_NTASKS_PER_GPU",
        "SLURM_NTASKS_PER_SOCKET",
        "SLURM_GPUS_PER_SOCKET",
        "SLURM_GPU_BIND",
        "SLURM_TRES_BIND",
        "SLURM_TRES_PER_TASK",
        "SLURM_GPUS",
        "SLURM_GPUS_PER_NODE",
        "SLURM_GPUS_PER_TASK",
    ];
    env.retain(|(name, _)| {
        let stale = PREFIXES
            .iter()
            .any(|p| name.as_bytes().starts_with(p.as_bytes()))
            || NAMES.iter().any(|n| name == n);
        !stale
    });
}

/// Splits `--export` at commas outside quotes, which are removed.
pub(crate) fn export_items(list: &str) -> Vec<(String, Option<String>)> {
    let mut items = Vec::new();
    let (mut item, mut quote) = (String::new(), None);
    for c in list.chars() {
        match quote {
            Some(q) if c == q => quote = None,
            None if c == '"' || c == '\'' => quote = Some(c),
            None if c == ',' => items.push(std::mem::take(&mut item)),
            _ => item.push(c),
        }
    }
    items.push(item);
    items
        .into_iter()
        .filter(|i| !i.is_empty())
        .map(|i| match i.split_once('=') {
            Some((name, value)) => (name.to_owned(), Some(value.to_owned())),
            None => (i, None),
        })
        .collect()
}

/// The environment of a job: what `--export` passes on of the caller's, without the cluster
/// variables.
pub(crate) fn exported(mut caller: Environment, export: Option<&str>) -> Environment {
    drop_agent(&mut caller);
    let mut env = match export {
        None => caller,
        Some(export) => chosen(&caller, export),
    };
    drop_cluster_vars(&mut env);
    env
}

/// All `SLURM_*` variables and what is named, from left to right.
fn chosen(caller: &Environment, export: &str) -> Environment {
    let items = export_items(export);
    let mut env: Environment = caller
        .iter()
        .filter(|(name, _)| name.as_bytes().starts_with(b"SLURM_"))
        .cloned()
        .collect();
    for (name, value) in items {
        match (name.as_str(), value) {
            ("ALL", None) => {
                for (n, v) in caller {
                    put(&mut env, n.clone(), v.clone());
                }
            }
            ("NONE" | "NIL", None) => {}
            (_, Some(value)) => put(&mut env, name, value),
            (_, None) => {
                if let Some(value) = lookup(caller, &name) {
                    put(&mut env, name, value.clone());
                }
            }
        }
    }
    env
}

/// True if `--export` asks the node to start from the user's login environment.
fn wants_login_env(export: Option<&str>) -> bool {
    let items = export.map(export_items).unwrap_or_default();
    !items.is_empty()
        && items.iter().all(|(name, _)| name != "ALL")
        && items.iter().all(|(name, _)| name != "NIL")
}

impl Settings {
    /// Adds to `env` what tells a new job about the request: where it was made and the
    /// `SLURM_*` variables of the options.
    pub(crate) fn describe(&self, cmd: Cmd, env: &mut Environment) -> Result<(), Halt> {
        let (here, _) = self.directories(cmd)?;
        put(env, "SLURM_SUBMIT_DIR", here);
        put(env, "SLURM_SUBMIT_HOST", hostname());
        // Without `-n` the count follows from the nodes, which only a granted job knows.
        if let (None, Some(per), None) = (
            self.ntasks,
            self.ntasks_per_node,
            lookup(env, "SLURM_NTASKS"),
        ) {
            let total = per
                .saturating_mul(self.nodes.map_or(1, |n| n.0))
                .to_string();
            put(env, "SLURM_NTASKS", total.clone());
            put(env, "SLURM_NPROCS", total);
        }
        for (name, value) in &self.vars {
            put(env, *name, value.clone());
        }
        if let Some(n) = self.cpus_per_task {
            let mut tres = format!("cpu={n}");
            let given = self.vars.get("SLURM_TRES_PER_TASK");
            for item in given.iter().flat_map(|v| v.split(',')) {
                if !item.starts_with("cpu") {
                    tres = format!("{tres},{item}");
                }
            }
            put(env, "SLURM_TRES_PER_TASK", tres);
        }
        if self.get_user_env || wants_login_env(self.export.as_deref()) {
            put(env, "SLURM_GET_USER_ENV", "1");
        }
        // MPI launchers are told to start their helpers as steps that take no resources.
        for name in ["OMPI_MCA_plm_slurm_args", "PRTE_MCA_plm_slurm_args"] {
            if lookup(env, name).is_none() {
                put(env, name, LAUNCHER);
            }
        }
        let hydra = mpi::bootstraps_hydra();
        for (bootstrap, extra) in [
            ("HYDRA_BOOTSTRAP", "HYDRA_LAUNCHER_EXTRA_ARGS"),
            (
                "I_MPI_HYDRA_BOOTSTRAP",
                "I_MPI_HYDRA_BOOTSTRAP_EXEC_EXTRA_ARGS",
            ),
        ] {
            if hydra && lookup(env, bootstrap).is_none_or(|v| v == "slurm") {
                put(env, bootstrap, "slurm");
                put(env, extra, LAUNCHER);
            }
        }
        plugins::describe(&self.plugin_options, env);
        Ok(())
    }

    /// Adds the variables of `--export-file`, a file or an open descriptor.
    pub(crate) fn add_export_file(&self, cmd: Cmd, env: &mut Environment) -> Result<(), Halt> {
        const MAX: u64 = 4 << 20;
        let Some(file) = &self.export_file else {
            return Ok(());
        };
        let path = match file.parse::<u32>() {
            Ok(fd) if fd > 2 => purr_sys::os::descriptor_path(fd),
            _ => file.clone(),
        };
        let mut data = Vec::new();
        std::fs::File::open(path)
            .and_then(|reader| reader.take(MAX + 1).read_to_end(&mut data))
            .map_err(|_| cmd.fail(&format!("Could not open user environment file {file}")))?;
        if data.len() as u64 > MAX {
            return Err(cmd.fail("the export file exceeds 4 MiB"));
        }
        for entry in data.split(|b| *b == 0).filter(|e| !e.is_empty()) {
            let Some(at) = entry.iter().position(|b| *b == b'=').filter(|i| *i > 0) else {
                return Err(cmd.fail("the export file needs NUL-separated NAME=value entries"));
            };
            let (name, value) = (entry[..at].to_vec(), entry[at + 1..].to_vec());
            put(env, OsString::from_vec(name), OsString::from_vec(value));
        }
        Ok(())
    }
}

/// Commands in a job act on the cluster it runs on; what the submitter had set about clusters
/// would point them elsewhere.
pub(crate) fn drop_cluster_vars(env: &mut Environment) {
    const NAMES: [&str; 3] = ["SLURM_CLUSTERS", "SBATCH_CLUSTERS", "SALLOC_CLUSTERS"];
    env.retain(|(name, _)| !NAMES.iter().any(|n| name == n));
}

/// A job script reads what Slurm prints: agent mode is for whoever submits, not for their jobs.
pub(crate) fn drop_agent(env: &mut Environment) {
    env.retain(|(name, _)| name != "PURR_AGENT");
}

/// The job, and whatever runs in it, belongs to its scope.
pub(crate) fn put_scope(env: &mut Environment, scope: Option<&str>) {
    if let Some(scope) = scope {
        put(env, "PURR_SCOPE", scope);
    }
}
