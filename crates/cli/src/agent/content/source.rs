//! A clean checkout contributes its commit and the bytes of tracked regular files.
//! An explicit input directory contributes every regular file and directory in it.

use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};

use rustix::fs::OFlags;
use sha2::{Digest, Sha256};

use super::add;

pub(super) struct Snapshot {
    pub(super) commit: Option<String>,
    pub(super) digest: String,
}

fn git(root: &Path, args: &[&str]) -> io::Result<Vec<u8>> {
    let mut cmd = Command::new("git");
    // Repository overrides from another checkout must never select the inputs.
    for (name, _) in std::env::vars_os() {
        if name.as_bytes().starts_with(b"GIT_") {
            cmd.env_remove(name);
        }
    }
    let out = cmd
        .current_dir(root)
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .args([
            "--no-optional-locks",
            "--no-replace-objects",
            "-c",
            "core.fsmonitor=false",
        ])
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()?;
    if !out.status.success() {
        return Err(io::Error::other(
            "a readable Git checkout with a commit is required",
        ));
    }
    Ok(out.stdout)
}

fn revision(root: &Path) -> io::Result<String> {
    if git(root, &["rev-parse", "--show-prefix"])?.trim_ascii() != b"" {
        return Err(io::Error::other(
            "run --cache git from the root of the checkout",
        ));
    }
    let status = git(
        root,
        &[
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=all",
            "--ignore-submodules=none",
        ],
    )?;
    if !status.is_empty() {
        return Err(io::Error::other(
            "the Git checkout is dirty or has untracked inputs",
        ));
    }
    let bytes = git(root, &["rev-parse", "--verify", "HEAD^{commit}"])?;
    let id = bytes.trim_ascii();
    if !matches!(id.len(), 40 | 64) || !id.iter().all(u8::is_ascii_hexdigit) {
        return Err(io::Error::other("invalid Git commit id"));
    }
    Ok(String::from_utf8_lossy(id).into_owned())
}

fn checked(path: &Path) -> io::Result<&Path> {
    if path.as_os_str().is_empty() || !path.components().all(|c| matches!(c, Component::Normal(_)))
    {
        return Err(io::Error::other("expected a nonempty relative input path"));
    }
    Ok(path)
}

fn tracked(root: &Path) -> io::Result<Vec<PathBuf>> {
    let list = git(root, &["ls-files", "--cached", "-v", "-z"])?;
    let mut files = Vec::new();
    for line in list.split(|b| *b == 0).filter(|s| !s.is_empty()) {
        let name = line
            .strip_prefix(b"H ")
            .ok_or_else(|| io::Error::other("sparse or unchecked Git inputs are not supported"))?;
        let path = checked(Path::new(OsStr::from_bytes(name)))?;
        files.push(path.to_owned());
    }
    Ok(files)
}

fn directory(root: &Path) -> io::Result<Vec<PathBuf>> {
    let mut queue = vec![PathBuf::new()];
    let mut all = Vec::new();
    while let Some(dir) = queue.pop() {
        for entry in fs::read_dir(root.join(&dir))? {
            let entry = entry?;
            let name = entry.file_name();
            if name == ".git" || name == ".purr" {
                return Err(io::Error::other(
                    "use a separate input directory without .git or .purr",
                ));
            }
            let path = dir.join(name);
            if entry.file_type()?.is_dir() {
                queue.push(path.clone());
            }
            all.push(path);
        }
    }
    Ok(all)
}

fn copy_file(source: &Path, dest: Option<&Path>, hash: &mut Sha256) -> io::Result<()> {
    let flags = OFlags::NOFOLLOW | OFlags::NONBLOCK;
    let mut file = File::options()
        .read(true)
        .custom_flags(flags.bits() as i32)
        .open(source)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(io::Error::other("expected a regular file"));
    }
    let mode = if meta.mode() & 0o111 == 0 {
        0o600
    } else {
        0o700
    };
    hash.update([u8::from(mode == 0o700)]);
    hash.update(meta.len().to_le_bytes());
    let mut target = dest
        .map(|path| {
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)?;
            }
            let out = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(mode)
                .open(path)?;
            out.set_permissions(fs::Permissions::from_mode(mode))?;
            Ok::<_, io::Error>(out)
        })
        .transpose()?;
    let mut chunk = [0; 16 << 10];
    let mut left = meta.len();
    while left > 0 {
        let count = usize::try_from(left).unwrap_or(usize::MAX).min(chunk.len());
        file.read_exact(&mut chunk[..count])?;
        hash.update(&chunk[..count]);
        if let Some(out) = &mut target {
            out.write_all(&chunk[..count])?;
        }
        left -= count as u64;
    }
    let after = file.metadata()?;
    if after.len() != meta.len() || after.modified()? != meta.modified()? {
        return Err(io::Error::other("an input changed while it was read"));
    }
    Ok(())
}

pub(super) fn snapshot(here: &Path, input: &str, dest: Option<&Path>) -> io::Result<Snapshot> {
    let (root, commit, mut paths) = if input == "git" {
        let id = revision(here)?;
        (here.to_owned(), Some(id), tracked(here)?)
    } else if let Some(dir) = input.strip_prefix("dir:") {
        let mut root = here.to_owned();
        for part in checked(Path::new(dir))?.components() {
            if part.as_os_str() == ".git" || part.as_os_str() == ".purr" {
                return Err(io::Error::other(
                    "use an input directory outside .git and .purr",
                ));
            }
            root.push(part);
            if !root.symlink_metadata()?.is_dir() {
                return Err(io::Error::other("a real input directory is required"));
            }
        }
        let entries = directory(&root)?;
        (root, None, entries)
    } else {
        return Err(io::Error::other("--cache takes git or dir:PATH"));
    };
    paths.sort_unstable();
    let mut hash = Sha256::new();
    add(&mut hash, b"purr source v1");
    add(&mut hash, commit.as_deref().unwrap_or_default().as_bytes());
    let mut files = 0;
    for path in paths {
        let source = root.join(&path);
        let target = dest.map(|dir| dir.join(&path));
        let meta = source.symlink_metadata()?;
        add(&mut hash, path.as_os_str().as_bytes());
        if meta.is_dir() && commit.is_none() {
            hash.update([0]);
            if let Some(target) = &target {
                fs::create_dir_all(target)?;
            }
        } else if meta.is_file() {
            files += 1;
            hash.update([1]);
            copy_file(&source, target.as_deref(), &mut hash)?;
        } else {
            return Err(io::Error::other(
                "cache inputs cannot contain links, submodules or special files",
            ));
        }
    }
    if files == 0 {
        return Err(io::Error::other("the input contains no regular files"));
    }
    if let Some(id) = &commit
        && &revision(here)? != id
    {
        return Err(io::Error::other(
            "the Git revision changed while it was read",
        ));
    }
    Ok(Snapshot {
        commit,
        digest: super::hex(&hash.finalize()),
    })
}
