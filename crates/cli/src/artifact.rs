//! Publication and non-overwriting retrieval of a small verified output.

use std::io::{Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use purr_core::artifact::{self, Artifact};
use purr_core::ids::JobId;
use purr_core::msg::Reply;
use purr_net::{ClientMsg, layer};
use rustix::fs::OFlags;

const HELP: &str = "\
Usage: purr artifact put NAME FILE [--expect SHA256]
       purr artifact get JOBID NAME DEST [--expect SHA256]

Put runs inside a job. Names are immutable for the attempt. The controller
verifies up to 1 MiB per object, eight objects per job. Get requires a
retained, successful job in scope. It never overwrites an existing file.
Use --dependency=afterif:JOBID:artifact.NAME.rows.ge.1 or
artifact.NAME.sha256.eq.DIGEST to require a matching successful result.
";

fn check(expected: Option<&str>, sha: &str) -> Result<(), String> {
    if let Some(expected) = expected
        && layer::parse(expected) != layer::parse(sha)
    {
        return Err("the artifact differs from the expected SHA-256".into());
    }
    Ok(())
}

fn exchange(message: &ClientMsg) -> Result<(Box<Artifact>, Option<Vec<u8>>), String> {
    let answer = crate::ctl::Controller::connect()
        .and_then(|mut ctl| ctl.reply(message))
        .map_err(|e| e.to_string())?;
    match answer {
        Reply::Artifact(info, data) => Ok((info, data)),
        Reply::Refused(e) => Err(e.to_string()),
        Reply::Submitted { .. }
        | Reply::Estimate { .. }
        | Reply::Reserved(_)
        | Reply::Failed(_)
        | Reply::Event(_)
        | Reply::Accounted(_)
        | Reply::Undone { .. }
        | Reply::Service(_)
        | Reply::Sweep(_)
        | Reply::Dispatch(_)
        | Reply::Federation(_)
        | Reply::TriggerSet(_) => Err("unexpected artifact reply".into()),
    }
}

fn transfer(args: &[String]) -> Result<Box<Artifact>, String> {
    let (args, expected) = match args {
        [rest @ .., flag, value] if flag == "--expect" => (rest, Some(value.as_str())),
        _ => (args, None), // exhaustive-ok: slice pattern match
    };
    match args {
        [put, name, path] if put == "put" && artifact::valid(name) => {
            let run = crate::work::own()?;
            let file = std::fs::OpenOptions::new()
                .read(true)
                .custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32)
                .open(path)
                .map_err(|e| format!("{path}: {e}"))?;
            let info = file.metadata().map_err(|e| e.to_string())?;
            if !info.is_file() || info.len() > artifact::LIMIT as u64 {
                return Err("expected a regular file of at most 1 MiB".into());
            }
            let mut bytes = Vec::new();
            file.take(artifact::LIMIT as u64 + 1)
                .read_to_end(&mut bytes)
                .map_err(|e| e.to_string())?;
            if bytes.len() as u64 != info.len() {
                return Err("file size changed during upload".into());
            }
            let sha = layer::digest(&bytes);
            check(expected, &sha)?;
            let (receipt, data) = exchange(&ClientMsg::Publish(run, name.clone(), bytes))?;
            if data.is_some()
                || receipt.run != run
                || receipt.name != *name
                || receipt.sha256 != sha
            {
                return Err("receipt does not match the upload".into());
            }
            Ok(receipt)
        }
        [get, id, name, path] if get == "get" && artifact::valid(name) => {
            let job = JobId(id.parse().map_err(|_| "expected a numeric job ID")?);
            let (receipt, data) = exchange(&ClientMsg::Fetch(job, name.clone()))?;
            let bytes = data.ok_or("missing artifact bytes")?;
            if receipt.run.job != job
                || receipt.name != *name
                || receipt.bytes as usize != bytes.len()
                || receipt.rows != artifact::rows(&bytes)
                || layer::digest(&bytes) != receipt.sha256
            {
                return Err("artifact integrity check failed".into());
            }
            check(expected, &receipt.sha256)?;
            let dir = Path::new(path).parent().unwrap_or(Path::new("."));
            let dir = if dir.as_os_str().is_empty() {
                Path::new(".")
            } else {
                dir
            };
            let mut file = tempfile::NamedTempFile::new_in(dir).map_err(|e| e.to_string())?;
            file.write_all(&bytes)
                .and_then(|()| file.as_file().sync_all())
                .map_err(|e| e.to_string())?;
            file.persist_noclobber(path)
                .map_err(|e| format!("{path}: {e}"))?;
            Ok(receipt)
        }
        _ => Err(HELP.into()),
    }
}

/// Entry point for the artifact commands.
#[must_use]
pub fn run(args: &[String]) -> i32 {
    if matches!(args,[s] if s=="--help" || s=="-h") {
        crate::emit(HELP);
        return 0;
    }
    match transfer(args) {
        Ok(r) => {
            crate::emit(&crate::json::Json::compact(|j| {
                j.raw("job", r.run.job.0);
                j.raw("attempt", r.run.attempt);
                j.str("name", &r.name);
                j.raw("bytes", r.bytes);
                j.raw("rows", r.rows);
                j.str("sha256", &r.sha256);
            }));
            0
        }
        Err(why) => {
            crate::complain!("purr artifact", "{why}");
            1
        }
    }
}
