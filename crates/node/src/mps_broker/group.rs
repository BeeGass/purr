//! Bind requests to a root shepherd outside the job and a new, empty
//! cgroup under the configured delegation. Pin the directory across cleanup.

use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use rustix::fs::{Mode, OFlags, openat};

use super::{Open, err};

pub(super) struct Group {
    dir: File,
    path: PathBuf,
    inode: u64,
}

pub(super) fn trusted_dir(path: &Path) -> io::Result<()> {
    for part in path.ancestors() {
        let m = fs::symlink_metadata(part)?;
        if !m.is_dir()
            || m.uid() != 0
            || m.mode() & 0o022 != 0 && (part == path || m.mode() & 0o1000 == 0)
        {
            return Err(err("expected a protected, root-owned directory"));
        }
    }
    Ok(())
}

fn group_of(pid: u32) -> io::Result<PathBuf> {
    let cgroup = fs::read_to_string(format!("/proc/{pid}/cgroup"))?;
    crate::cgroup::group_of(Path::new(crate::cgroup::MOUNT), &cgroup)
        .ok_or_else(|| err("cgroup v2 required"))
}

pub(super) fn verify_socket(path: &Path) -> io::Result<()> {
    let meta = fs::symlink_metadata(path)?;
    if !meta.file_type().is_socket() || meta.uid() != 0 {
        return Err(err("expected the root MPS v3 control socket"));
    }
    Ok(())
}

pub(super) fn client_of(pid: u32, group: &Path) -> bool {
    group_of(pid).is_ok_and(|path| path.starts_with(group))
}

pub(super) fn identifies(stream: &UnixStream, req: &Open) -> io::Result<()> {
    let pid = rustix::net::sockopt::socket_peercred(stream)?
        .pid
        .as_raw_pid();
    let bytes = fs::read(format!("/proc/{pid}/cmdline"))?;
    let mut args = bytes.split(|b| *b == 0);
    if args.next() != Some(b"purr".as_slice())
        || args.next() != Some(b"shepherd".as_slice())
        || !args
            .next()
            .and_then(|a| std::str::from_utf8(a).ok())
            .is_some_and(|p| Path::new(p).ends_with(format!("job{}.{}", req.job, req.attempt)))
    {
        return Err(err("run identity does not match the shepherd"));
    }
    Ok(())
}

pub(super) fn authenticate(stream: &UnixStream, root: &Path) -> io::Result<()> {
    let peer = rustix::net::sockopt::socket_peercred(stream)?;
    if !peer.uid.is_root() {
        return Err(err("broker requires a privileged shepherd"));
    }
    let pid = peer.pid.as_raw_pid() as u32;
    let exe = fs::metadata(format!("/proc/{pid}/exe"))?;
    let own = fs::metadata("/proc/self/exe")?;
    if (exe.dev(), exe.ino()) != (own.dev(), own.ino()) || group_of(pid)? != root.join("shepherds")
    {
        return Err(err("the peer is not a shepherd for this delegation"));
    }
    Ok(())
}

impl Group {
    pub(super) fn open(root: &Path, req: &Open) -> io::Result<Self> {
        for name in [
            format!("job_{}", req.job),
            format!("job_{}.{}", req.job, req.attempt),
        ] {
            let path = root.join(name);
            let Ok(dir) = File::options()
                .read(true)
                .custom_flags((OFlags::DIRECTORY | OFlags::NOFOLLOW).bits().cast_signed())
                .open(&path)
            else {
                continue;
            };
            let meta = dir.metadata()?;
            if meta.ino() != req.inode || meta.uid() != 0 || meta.mode() & 0o022 != 0 {
                continue;
            }
            let group = Self {
                dir,
                path,
                inode: req.inode,
            };
            if !group.current()? || group.populated()? || group.delegates_memory()? {
                return Err(err(
                    "job cgroup must be empty and retain its own GPU memory domain",
                ));
            }
            return Ok(group);
        }
        Err(err("no matching cgroup for this job and attempt"))
    }

    pub(super) fn text(&self) -> io::Result<&str> {
        self.path.to_str().ok_or_else(|| err("invalid cgroup name"))
    }

    pub(super) fn current(&self) -> io::Result<bool> {
        match fs::symlink_metadata(&self.path) {
            Ok(m) => {
                Ok(m.is_dir() && m.ino() == self.inode && m.dev() == self.dir.metadata()?.dev())
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e),
        }
    }

    fn read(&self, name: &str) -> io::Result<String> {
        let fd = openat(
            &self.dir,
            name,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )?;
        let mut value = String::new();
        File::from(fd).take(4096).read_to_string(&mut value)?;
        Ok(value)
    }

    pub(super) fn delegates_memory(&self) -> io::Result<bool> {
        Ok(self
            .read("cgroup.subtree_control")?
            .split_whitespace()
            .any(|s| s == "dmem"))
    }

    fn populated(&self) -> io::Result<bool> {
        let text = self.read("cgroup.events")?;
        match text
            .lines()
            .find_map(|line| line.strip_prefix("populated "))
        {
            Some("0") => Ok(false),
            Some("1") => Ok(true),
            _ => Err(err("missing cgroup population state")),
        }
    }

    fn disconnected(&self, e: &io::Error) -> io::Result<bool> {
        // A shepherd that reaped the last process can remove the cgroup
        // between two reads. Kernfs may return ENOENT even for fstat on the
        // retired directory. A rename does not remove its cgroup.events.
        let gone =
            |why: &io::Error| matches!(why.raw_os_error(), Some(libc::ENOENT | libc::ENODEV));
        Ok(gone(e)
            && !self.current()?
            && self.read("cgroup.events").is_err_and(|cause| gone(&cause)))
    }

    fn kill(&self) -> io::Result<()> {
        let fd = openat(
            &self.dir,
            "cgroup.kill",
            OFlags::WRONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )?;
        File::from(fd).write_all(b"1")
    }

    pub(super) fn fence(&self) -> io::Result<()> {
        let end = Instant::now() + Duration::from_secs(1);
        loop {
            // Never follow a replacement at the same path.
            match self.populated() {
                Ok(false) => return Ok(()),
                Err(e) if self.disconnected(&e)? => return Ok(()),
                Err(e) => return Err(e),
                Ok(true) => {}
            }
            if let Err(e) = self.kill() {
                if self.disconnected(&e)? {
                    return Ok(());
                }
                return Err(e);
            }
            if Instant::now() >= end {
                return Err(err("job still has live processes"));
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}
