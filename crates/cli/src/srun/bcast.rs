//! `srun --bcast`: the program is sent to the nodes of its tasks before they start, runs from
//! there, and is removed when the job ends.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use purr_core::ids::JobId;
use purr_core::step::{FileSpec, Program};
use purr_net::bcast_tree::Treewidth;

use crate::ctl::Target;
use crate::launch::{Cmd, Halt, Settings};
use crate::send::{self, Sender};

/// How long a node may take to answer.
const PATIENCE: Duration = Duration::from_mins(1);

/// What is to be sent, and where to.
pub(super) struct Bcast {
    source: PathBuf,
    libraries: Vec<PathBuf>,
    /// The file on each node, or the directory of the files of each node.
    destination: String,
    /// The destination is a directory, and each step and node has a file of its own there.
    per_node: bool,
    /// Enable LZ4 block compression when chunks shrink.
    compress: bool,
}

fn parse_compress_env(raw: &str) -> Option<bool> {
    if raw.is_empty()
        || raw.eq_ignore_ascii_case("lz4")
        || raw == "1"
        || raw.eq_ignore_ascii_case("yes")
    {
        Some(true)
    } else if raw.eq_ignore_ascii_case("none")
        || raw.eq_ignore_ascii_case("off")
        || raw == "0"
        || raw.eq_ignore_ascii_case("no")
    {
        Some(false)
    } else {
        None
    }
}

fn validate_treewidth_env(raw: &str) -> Option<Treewidth> {
    if raw.eq_ignore_ascii_case("off") {
        return Some(Treewidth::Off);
    }
    raw.parse::<usize>()
        .ok()
        .filter(|&w| w >= 1)
        .map(Treewidth::Width)
}

/// The file that `command` names, as this host finds it.
fn found(command: &str, directory: &str) -> Option<PathBuf> {
    if command.contains('/') {
        return Some(PathBuf::from(command));
    }
    let search = std::env::var_os("PATH").unwrap_or_default();
    let on_path = std::env::split_paths(&search).map(|d| d.join(command));
    let here = [PathBuf::from(command), Path::new(directory).join(command)];
    on_path.chain(here).find(|p| p.is_file())
}

impl Bcast {
    /// What `--bcast` asks for, if it was given. `directory` is where the tasks start.
    pub(super) fn asked(
        cmd: Cmd,
        set: &Settings,
        command: &[String],
        directory: &str,
    ) -> Result<Option<Self>, Halt> {
        let Some(given) = set.bcast.as_deref() else {
            return Ok(None);
        };
        // Sending a program can replace an existing file at its destination.
        if !set.broadcast_glob
            && set
                .nodelist
                .iter()
                .chain(&set.exclude)
                .chain(&set.partitions)
                .chain(&set.clusters)
                .any(|s| crate::glob::magic(s))
        {
            return Err(cmd.fail("wildcard targets with --bcast require explicit --glob"));
        }
        if set.multi_prog {
            return Err(cmd.fail("--bcast cannot be used with --multi-prog"));
        }
        let name = command.first().map(String::as_str).unwrap_or_default();
        let source = found(name, directory);
        let source = source
            .filter(|s| s.is_file())
            .ok_or_else(|| cmd.fail(&format!("Can't open `{name}`: No such file or directory")))?;
        let absolute = |path: &str| {
            if path.starts_with('/') {
                path.to_owned()
            } else {
                format!("{}/{path}", directory.trim_end_matches('/'))
            }
        };
        let (destination, per_node) = match given {
            "" => (absolute("").trim_end_matches('/').to_owned(), true),
            path if path.ends_with('/') => (absolute(path).trim_end_matches('/').to_owned(), true),
            path => (absolute(path), false),
        };
        let env_exclude = std::env::var("SBCAST_EXCLUDE")
            .ok()
            .or_else(|| std::env::var("SLURM_BCAST_EXCLUDE").ok())
            .or_else(|| std::env::var("BCAST_EXCLUDE").ok());
        let libraries = if set.send_libs == Some(true) {
            let exclude = set
                .bcast_exclude
                .as_deref()
                .or(env_exclude.as_deref())
                .unwrap_or(send::EXCLUDE);
            send::libraries(&source, exclude).map_err(|why| cmd.fail(&why))?
        } else {
            Vec::new()
        };
        let compress = match std::env::var("SLURM_COMPRESS")
            .ok()
            .or_else(|| std::env::var("SBCAST_COMPRESS").ok())
        {
            Some(raw) => parse_compress_env(&raw)
                .ok_or_else(|| cmd.fail(&format!("Invalid compress value: {raw}")))?,
            None => false,
        };
        if let Some(raw) = std::env::var("SLURM_TREEWIDTH")
            .ok()
            .or_else(|| std::env::var("SBCAST_FANOUT").ok())
            && validate_treewidth_env(&raw).is_none()
        {
            return Err(cmd.fail(&format!("Invalid treewidth value: {raw}")));
        }
        Ok(Some(Self {
            source,
            libraries,
            destination,
            per_node,
            compress,
        }))
    }

    /// What the nodes are told of the program, in a job of this number.
    pub(super) fn program(&self, job: JobId) -> Program {
        let path = if self.per_node {
            format!("{}/slurm_bcast_{job}", self.destination)
        } else {
            self.destination.clone()
        };
        Program {
            path,
            per_node: self.per_node,
            libraries: !self.libraries.is_empty(),
        }
    }

    /// Sends the program and its libraries to a node, for a step of a job.
    pub(super) fn send(
        &self,
        home: &Target,
        job: JobId,
        step: u32,
        node: &str,
    ) -> Result<(), String> {
        let program = self.program(job);
        // As the node names it, see the shepherd.
        let path = if program.per_node {
            format!("{}.{step}_{node}", program.path)
        } else {
            program.path
        };
        let sender = Sender {
            home,
            block: send::BLOCK,
            patience: PATIENCE,
            compress: self.compress,
        };
        let one = |source: &Path, path: String, make_dir: bool| {
            let meta = std::fs::metadata(source).map_err(|e| send::words(&e))?;
            let spec = FileSpec {
                job,
                path,
                mode: (meta.permissions().mode() & 0o777) | 0o500,
                size: meta.len(),
                times: None,
                force: true,
                make_dir,
                remove: true,
            };
            sender.send(node, &spec, source)
        };
        for library in &self.libraries {
            let name = library.file_name().unwrap_or_default().to_string_lossy();
            one(library, format!("{path}_libs/{name}"), true)?;
        }
        one(&self.source, path, false)
    }
}
