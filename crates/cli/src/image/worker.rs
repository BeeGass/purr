//! One small relay task per node. A cache miss is repaired using an
//! attempt-bound call to that node's ordinary file receiver.

use std::fs::{DirBuilder, File, OpenOptions};
use std::io;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use purr_core::fanout;
use purr_net::layer;
use rustix::fs::OFlags;

use super::Blob;

pub(super) fn directory(pattern: &str, node: &str) -> Result<PathBuf, String> {
    if node.is_empty()
        || matches!(node, "." | "..")
        || node.contains('/')
        || node.chars().any(char::is_whitespace)
    {
        return Err("invalid node name in layer path".into());
    }
    let dir = PathBuf::from(pattern.replace("%N", node));
    if !dir.is_absolute()
        || dir.file_name().is_none()
        || dir
            .components()
            .any(|c| c == std::path::Component::ParentDir)
    {
        return Err("choose an absolute, private cache directory".into());
    }
    Ok(dir)
}

fn private(dir: &Path) -> io::Result<()> {
    DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    let info = dir.symlink_metadata()?;
    if !info.is_dir()
        || info.uid() != rustix::process::geteuid().as_raw()
        || info.mode() & 0o077 != 0
    {
        return Err(io::Error::other(
            "layer cache must be a private, owned directory",
        ));
    }
    Ok(())
}

fn cached(path: &Path, blob: Blob) -> io::Result<bool> {
    let file: File = match OpenOptions::new()
        .read(true)
        .custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32)
        .open(path)
    {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    };
    let info = file.metadata()?;
    if !info.is_file() || info.uid() != rustix::process::geteuid().as_raw() {
        return Err(io::Error::other("unexpected cache object"));
    }
    if info.len() != blob.size || info.mode() & 0o777 != 0o400 {
        return Ok(false);
    }
    match io::copy(
        &mut layer::Checking::new(file, blob.digest),
        &mut io::sink(),
    ) {
        Ok(n) => Ok(n == blob.size),
        Err(e) if e.kind() == io::ErrorKind::InvalidData => Ok(false),
        Err(e) => Err(e),
    }
}

pub(super) fn run(op: &str, args: &[String]) -> Result<(), String> {
    let [cache, expected, rest @ ..] = args else {
        return Err("missing cache or allocation".into());
    };
    let run = crate::work::own()?;
    if *expected != run.to_string() {
        return Err("stale relay attempt".into());
    }
    let node = std::env::var("SLURMD_NODENAME").map_err(|_| "missing node identity")?;
    let dir = directory(cache, &node)?;
    private(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    if op == "probe" {
        if !(1..=256).contains(&rest.len()) {
            return Err("invalid probe".into());
        }
        for arg in rest {
            let blob = Blob::parse(arg).ok_or("invalid digest or size")?;
            if !cached(&dir.join(layer::hex(&blob.digest)), blob).map_err(|e| e.to_string())? {
                crate::emit(&format!("purr-layer {node} miss\n"));
                return Ok(());
            }
        }
        crate::emit(&format!("purr-layer {node} hit\n"));
        return Ok(());
    }
    let [arg, width, mask, names, skip] = rest else {
        return Err("invalid relay task".into());
    };
    let blob = Blob::parse(arg).ok_or("invalid layer")?;
    let width = width
        .parse()
        .ok()
        .filter(|n| (1..=fanout::MAX).contains(n))
        .ok_or("invalid fanout")?;
    let nodes = purr_core::hostlist::expand(names).ok_or("invalid host list")?;
    let rank = nodes
        .iter()
        .position(|n| n == &node)
        .ok_or("worker outside tree")?;
    if mask.len() != nodes.len() || !mask.bytes().all(|b| b == b'1' || b == b'0') {
        return Err("invalid cache map".into());
    }
    let hits = mask.bytes().map(|b| b == b'1').collect::<Vec<_>>();
    let mut targets = fanout::targets(width, rank, &hits).peekable();
    if targets.peek().is_none() {
        return Ok(());
    }
    if node == *skip {
        return Err(format!("{node} unavailable for relay"));
    }
    let path = dir.join(layer::hex(&blob.digest));
    let until = Instant::now() + Duration::from_secs(30);
    while !cached(&path, blob).map_err(|e| e.to_string())? {
        if Instant::now() >= until {
            return Err(format!("no valid copy reached {node}"));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    for i in targets {
        blob.send(run, cache, &nodes[i], &path)?;
    }
    Ok(())
}
