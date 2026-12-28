//! Pin a deliberately selected subset of a working tree. Read each component
//! through its parent descriptor. Neither Git's index nor an archive command
//! decides which bytes will be used.

#[cfg(target_os = "linux")]
mod materialize;
#[cfg(target_os = "linux")]
pub use materialize::run;

use std::fs::{File, Metadata};
use std::io::{self, Read as _};
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path};

use purr_core::spec::JobSpec;
use purr_net::bundle::{self, Entry, Kind};
use rustix::fs::{self, AtFlags, Dir, FileType, Mode, OFlags};

/// Deny names commonly used for credentials before putting them in a
/// persistent snapshot, including credentials of the enclosing job.
pub(crate) fn sensitive(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    [
        "SECRET",
        "TOKEN",
        "PASSWORD",
        "PASSWD",
        "API_KEY",
        "PRIVATE_KEY",
        "ACCESS_KEY",
        "AUTH_SOCK",
        "CREDENTIAL",
        "JWT",
        "BEARER",
    ]
    .iter()
    .any(|part| upper.contains(part))
}

fn private_key(bytes: &[u8]) -> bool {
    let end = b"PRIVATE KEY-----";
    bytes.windows(end.len()).any(|w| w == end)
}

fn read_at(parent: &File, name: &str, directory: bool) -> io::Result<File> {
    let mut flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK;
    if directory {
        flags |= OFlags::DIRECTORY;
    }
    Ok(fs::openat(parent, name, flags, Mode::empty())?.into())
}

fn root(path: &Path) -> io::Result<File> {
    if !path.is_absolute() {
        return Err(io::Error::other(
            "a bundle requires an absolute working directory",
        ));
    }
    let mut here = File::open("/")?;
    for component in path.components() {
        match component {
            Component::RootDir => {}
            Component::Normal(name) => {
                here = read_at(
                    &here,
                    name.to_str()
                        .ok_or_else(|| io::Error::other("invalid directory"))?,
                    true,
                )?;
            }
            Component::Prefix(_) | Component::CurDir | Component::ParentDir => {
                return Err(io::Error::other("invalid bundle working directory"));
            }
        }
    }
    Ok(here)
}

fn stable(a: &Metadata, b: &Metadata) -> bool {
    a.len() == b.len()
        && a.ctime() == b.ctime()
        && a.ctime_nsec() == b.ctime_nsec()
        && a.mtime() == b.mtime()
        && a.mtime_nsec() == b.mtime_nsec()
}

#[derive(Default)]
struct Capture {
    entries: Vec<Entry>,
    bytes: usize,
}

impl Capture {
    fn visit(
        &mut self,
        parent: &File,
        name: &str,
        path: &str,
        kind: Kind,
        selected: bool,
    ) -> io::Result<()> {
        if !bundle::safe(path) || self.entries.len() >= bundle::MAX_ENTRIES {
            return Err(io::Error::other(
                "unsafe bundle input path or too many files",
            ));
        }
        let stat = fs::statat(parent, name, AtFlags::SYMLINK_NOFOLLOW)?;
        let directory = match FileType::from_raw_mode(stat.st_mode) {
            FileType::RegularFile => false,
            FileType::Directory if kind != Kind::Image => true,
            _ => {
                // exhaustive-ok: external rustix::fs::FileType rejects links, devices, and non-regular files
                return Err(io::Error::other(
                    "expected a regular file or directory, never a link or device",
                ));
            }
        };
        let file = read_at(parent, name, directory)?;
        let meta = file.metadata()?;
        let mut bytes = Vec::new();
        if !directory {
            if !meta.is_file() || meta.nlink() != 1 {
                return Err(io::Error::other(
                    "expected a regular file with no other links",
                ));
            }
            let room = bundle::MAX_BYTES.saturating_sub(self.bytes);
            if meta.len() > room as u64 {
                return Err(io::Error::other("bundle inputs exceed 4 MiB"));
            }
            (&file).take(room as u64 + 1).read_to_end(&mut bytes)?;
            if bytes.len() > room || bytes.len() as u64 != meta.len() || private_key(&bytes) {
                return Err(io::Error::other(
                    "changing, oversized or sensitive bundle input",
                ));
            }
            self.bytes += bytes.len();
        }
        self.entries.push(Entry {
            path: path.into(),
            kind,
            selected,
            directory,
            executable: !directory && meta.mode() & 0o111 != 0,
            bytes,
        });
        if directory {
            for child in Dir::read_from(&file)? {
                let child = child?;
                let next = child
                    .file_name()
                    .to_str()
                    .map_err(|_| io::Error::other("bundle paths must be UTF-8"))?;
                if !matches!(next, "." | "..") {
                    self.visit(&file, next, &format!("{path}/{next}"), kind, false)?;
                }
            }
        }
        if !stable(&meta, &file.metadata()?) {
            return Err(io::Error::other("an input changed during capture"));
        }
        Ok(())
    }
}

pub(crate) fn capture(cwd: &str, inputs: &[(Kind, String)]) -> Result<Vec<Entry>, String> {
    let start =
        root(Path::new(cwd)).map_err(|e| format!("cannot open bundle working directory: {e}"))?;
    let mut tree = Capture::default();
    for (kind, path) in inputs {
        if !bundle::safe(path) {
            return Err("use a non-hidden relative input path without links or traversal".into());
        }
        let lookup = || -> io::Result<File> {
            let mut parent = start.try_clone()?;
            if let Some((prefix, _)) = path.rsplit_once('/') {
                for name in prefix.split('/') {
                    parent = read_at(&parent, name, true)?;
                }
            }
            Ok(parent)
        };
        let leaf = path.rsplit('/').next().unwrap_or_default();
        lookup()
            .and_then(|p| tree.visit(&p, leaf, path, *kind, true))
            .map_err(|e| format!("cannot pin {path}: {e}"))?;
    }
    tree.entries.sort_unstable_by(|a, b| a.path.cmp(&b.path));
    Ok(tree.entries)
}

pub(crate) fn prepare(
    spec: &mut JobSpec,
    script: &[u8],
    env: &[u8],
    inputs: &[(Kind, String)],
) -> Result<Vec<u8>, String> {
    if spec.labels.iter().any(|l| l.0 == bundle::LABEL) {
        return Err("the bundle input label is reserved".into());
    }
    for item in env.split(|b| *b == 0) {
        let name = item.split(|b| *b == b'=').next().unwrap_or_default();
        if sensitive(&String::from_utf8_lossy(name)) || private_key(item) {
            return Err("pinned bundles cannot export credentials".into());
        }
    }
    if private_key(script) {
        return Err("pinned bundles cannot contain a private key".into());
    }
    let tree = capture(&spec.cwd, inputs)?;
    let package = bundle::pack(script, &tree)?;
    spec.labels
        .push((bundle::LABEL.into(), bundle::digest(&package)));
    Ok(package)
}
