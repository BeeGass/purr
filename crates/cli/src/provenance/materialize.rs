//! Invoked after the shepherd has changed to the job's identity. There is
//! no archive tool, absolute member name or link type. A directory is reused
//! only if this invocation created it and still holds its open descriptor.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, Read as _, Write as _};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::os::unix::process::CommandExt as _;
use std::process::Command;

use purr_net::bundle::{self, Entry, Kind};
use rustix::fs::{self, Mode, OFlags};

fn create(dir: &File, name: &str, bytes: &[u8], executable: bool) -> io::Result<()> {
    let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC | OFlags::NOFOLLOW;
    let mut out: File = fs::openat(dir, name, flags, Mode::RUSR | Mode::WUSR)?.into();
    out.write_all(bytes)?;
    let mode = if executable {
        Mode::RWXU
    } else {
        Mode::RUSR | Mode::WUSR
    };
    fs::fchmod(&out, mode)?;
    Ok(())
}

fn materialize(root: &File, entries: &[Entry], script: &[u8]) -> io::Result<()> {
    let mut dirs = BTreeMap::new();
    for item in entries {
        if !bundle::safe(&item.path) {
            return Err(io::Error::other("unsafe bundle path"));
        }
        let mut parent = root.try_clone()?;
        let mut prefix = String::new();
        let mut components = item.path.split('/').peekable();
        while let Some(name) = components.next() {
            if components.peek().is_none() && !item.directory {
                create(&parent, name, &item.bytes, item.executable)?;
                break;
            }
            prefix.push_str(name);
            prefix.push('/');
            if !dirs.contains_key(&prefix) {
                fs::mkdirat(&parent, name, Mode::RWXU)?;
                let child = super::read_at(&parent, name, true)?;
                fs::fchmod(&child, Mode::RWXU)?;
                dirs.insert(prefix.clone(), child);
            }
            parent = dirs[&prefix].try_clone()?;
        }
    }
    create(root, ".purr-script", script, true)
}

fn execute(args: &[String]) -> io::Result<()> {
    let [expected, destination, archive, argv @ ..] = args else {
        return Err(io::Error::other("invalid launch arguments"));
    };
    let mut bytes = Vec::new();
    File::options()
        .read(true)
        .custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32)
        .open(archive)?
        .take(bundle::MAX_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    let entries = bundle::unpack(&bytes, expected).map_err(io::Error::other)?;
    let root = File::options()
        .read(true)
        .custom_flags((OFlags::DIRECTORY | OFlags::NOFOLLOW).bits() as i32)
        .open(destination)?;
    let meta = root.metadata()?;
    if meta.uid() != rustix::process::geteuid().as_raw() || meta.mode() & 0o077 != 0 {
        return Err(io::Error::other(
            "a private directory owned by the job user is required",
        ));
    }
    let mut command = Command::new("./.purr-script");
    command
        .args(argv)
        .env("PURR_BUNDLE_ORIGIN", std::env::current_dir()?)
        .env("PURR_BUNDLE_SHA256", expected)
        .env("PWD", destination)
        .env_remove("PURR_BUNDLE_MANIFEST");
    if let Some(image) = entries.iter().find(|i| i.kind == Kind::Image) {
        let hash = bundle::digest(&image.bytes);
        if let Some(other) = std::env::var_os("PURR_IMAGE_MANIFEST")
            && other != hash.as_str()
        {
            return Err(io::Error::other(
                "the runtime image manifest differs from the pinned manifest",
            ));
        }
        command.env("PURR_BUNDLE_MANIFEST", hash);
    }
    materialize(&root, &entries, bundle::script(&bytes))?;
    rustix::process::fchdir(&root)?;
    Err(command.exec())
}

/// Runs the stored script as this process, retaining the job's PID and signals.
#[must_use]
pub fn run(args: &[String]) -> i32 {
    if let Err(why) = execute(args) {
        eprintln!("purr: cannot launch pinned bundle: {why}");
    }
    1
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn no_use_of_preexisting_links_directories_or_files() {
        let outside = tempfile::tempdir().unwrap();
        for name in [
            "link/file",
            "existing/file",
            "present",
            "../escape",
            "/absolute",
        ] {
            let dir = tempfile::tempdir().unwrap();
            symlink(outside.path(), dir.path().join("link")).unwrap();
            std::fs::create_dir(dir.path().join("existing")).unwrap();
            std::fs::write(dir.path().join("present"), b"original").unwrap();
            let input = Entry {
                path: name.into(),
                selected: true,
                kind: Kind::Input,
                directory: false,
                executable: false,
                bytes: b"changed".to_vec(),
            };
            let root = File::open(dir.path()).unwrap();
            assert!(materialize(&root, &[input], b"#!/bin/sh\n").is_err());
            assert!(!outside.path().join("file").exists());
            assert_eq!(
                std::fs::read(dir.path().join("present")).unwrap(),
                b"original"
            );
        }
    }
}
