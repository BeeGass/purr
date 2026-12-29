//! Explicit, content-addressed runs of pure checks. The submitter hashes the inputs,
//! and a helper in the allocation verifies the copy that the command actually reads.

mod source;
#[cfg(test)]
mod tests;

use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::Command;

use purr_core::spec::{CONTENT_LABEL, JobSpec};
use sha2::{Digest, Sha256};

use crate::launch::Settings;

const SOURCE: &str = "purr.cache.source";
const CONTEXT: &str = "purr.cache.context";

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// Encode boundaries even where arguments, paths and values contain whitespace.
fn add(hash: &mut Sha256, chunk: &[u8]) {
    hash.update((chunk.len() as u64).to_le_bytes());
    hash.update(chunk);
}

fn canonical_environment(env: &mut Vec<u8>) -> Result<(), String> {
    let mut entries: Vec<_> = env.split(|b| *b == 0).filter(|s| !s.is_empty()).collect();
    entries.sort_unstable();
    let mut names = std::collections::HashSet::new();
    for entry in &entries {
        let mut pair = entry.splitn(2, |b| *b == b'=');
        let name = pair.next().unwrap_or_default();
        if name.is_empty() || pair.next().is_none() || !names.insert(name) {
            return Err("a cached command needs an unambiguous environment".into());
        }
    }
    let mut sorted = Vec::with_capacity(env.len());
    for entry in entries {
        sorted.extend_from_slice(entry);
        sorted.push(0);
    }
    *env = sorted;
    Ok(())
}

/// No user-provided source name is interpreted as shell syntax.
fn quoted(word: &str) -> String {
    format!("'{}'", word.replace('\'', "'\\''"))
}

pub(crate) fn prepare(
    set: &Settings,
    spec: &mut JobSpec,
    script: &mut Vec<u8>,
    env: &mut Vec<u8>,
) -> Result<(), String> {
    if spec.key.is_none()
        && spec
            .labels
            .iter()
            .any(|(k, _)| k.starts_with("purr.cache."))
    {
        return Err("labels beginning with purr.cache. are reserved".into());
    }
    let Some(input) = &set.cache else {
        if set.cache_context.is_some() {
            return Err("--cache-context needs --cache".into());
        }
        return Ok(());
    };
    let context = set
        .cache_context
        .as_deref()
        .filter(|s| !s.trim().is_empty() && s.len() <= 4096)
        .ok_or("--cache needs --cache-context naming the toolchain and all external inputs")?;
    if spec.key.is_some() {
        return Err("--cache and --key cannot be combined".into());
    }
    if set.test_only
        || set.bundle
        || set.throwaway
        || spec.array.is_some()
        || spec.begin.is_some()
        || spec.dependency.is_some()
        || spec.hold
        || spec.requeue == Some(true)
        || set.get_user_env
        || env
            .split(|b| *b == 0)
            .any(|s| s.starts_with(b"SLURM_GET_USER_ENV="))
        || set.stdin.is_some()
        || set.stdout.is_some()
        || set.stderr.is_some()
        || spec.labels.iter().any(|(k, _)| k == "commit")
    {
        return Err("--cache requires a single command with default streams, no dependencies, deferred start, requeue, login environment or other snapshot options".into());
    }
    let args = script
        .strip_prefix(b"#!/bin/sh\nexec ")
        .ok_or("--cache requires a command after --")?;
    if spec.stdio.stdout.as_deref() != Some(".purr/slurm-%j.out") {
        return Err("--cache needs a writable .purr directory for the result".into());
    }
    let meta = Path::new(&spec.cwd)
        .join(".purr")
        .symlink_metadata()
        .map_err(|e| e.to_string())?;
    if !meta.is_dir() {
        return Err("--cache needs a real .purr output directory".into());
    }
    spec.umask |= 0o077;
    let snapshot = source::snapshot(Path::new(&spec.cwd), input, None)
        .map_err(|e| format!("cannot index --cache input: {e}"))?;
    if let Some(commit) = snapshot.commit {
        spec.labels.push(("commit".into(), commit));
    }
    spec.requeue = Some(false);
    // The wait deadline is local to this caller. Do not record input values such as
    // --export arguments or the context string in the command shown by scontrol.
    spec.submit_line = "purr agent run --cache".into();
    spec.labels.push((SOURCE.into(), snapshot.digest.clone()));
    spec.labels
        .push((CONTEXT.into(), hex(&Sha256::digest(context.as_bytes()))));
    spec.labels.sort_unstable();
    canonical_environment(env)?;
    let request = postcard::to_stdvec(spec).map_err(|e| e.to_string())?;
    let mut hash = Sha256::new();
    for bytes in [
        &b"purr content v1"[..],
        input.as_bytes(),
        &request,
        &*script,
        &*env,
    ] {
        add(&mut hash, bytes);
    }
    let digest = hex(&hash.finalize());
    spec.labels.push((CONTENT_LABEL.into(), digest));
    let prefix = format!(
        "#!/bin/sh\nexec purr agent cache-exec {} {} ",
        quoted(input),
        snapshot.digest
    );
    *script = [prefix.as_bytes(), args].concat();
    Ok(())
}

/// Runs as the job user on the batch host. A changed or absent input must fail the
/// attempt, rather than publishing results for different bytes under the old key.
pub(super) fn execute(args: &[String]) -> i32 {
    match run(args) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("purr: cannot run content check: {e}");
            1
        }
    }
}

fn run(args: &[String]) -> std::io::Result<i32> {
    let [input, expected, program, args @ ..] = args else {
        return Err(std::io::Error::other("missing content check arguments"));
    };
    let root = std::env::current_dir()?;
    let work = tempfile::Builder::new()
        .prefix("purr-check-")
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir()?;
    let found = source::snapshot(&root, input, Some(work.path()))?;
    if found.digest != *expected {
        return Err(std::io::Error::other(
            "inputs changed while waiting for the allocation",
        ));
    }
    let status = Command::new(program)
        .args(args)
        .current_dir(work.path())
        .env("PWD", work.path())
        .status()?;
    work.close()?;
    Ok(status
        .code()
        .unwrap_or_else(|| 128 + status.signal().unwrap_or(0)))
}
