//! Physical interfaces. File caps are always in microwatts. A site program
//! must atomically compare the complete old state, claim the unique owner
//! before its first change and relinquish it only after complete restoration.

use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use purr_core::equipment::{Driver, Profile, name};
use serde::{Deserialize, Serialize};

use crate::gpu::Slice;

const MAX_ANSWER: usize = 32 * 1024;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Device {
    pub owner: String,
    pub cpu: u64,
    pub gpu: u64,
    pub layout: String,
    pub attached: u32,
}

impl Device {
    pub(super) fn read(text: &str) -> io::Result<Self> {
        let words: Vec<_> = text.split_ascii_whitespace().collect();
        let bad = || io::Error::other("malformed hardware state");
        let [owner, cpu, gpu, layout, attached] = words.as_slice() else {
            return Err(bad());
        };
        if ![*owner, *layout].into_iter().all(|s| s == "-" || name(s)) {
            return Err(bad());
        }
        Ok(Self {
            owner: (*owner).into(),
            cpu: cpu.parse().map_err(|_| bad())?,
            gpu: gpu.parse().map_err(|_| bad())?,
            layout: (*layout).into(),
            attached: attached.parse().map_err(|_| bad())?,
        })
    }

    pub(super) fn words(&self) -> [String; 5] {
        [
            self.owner.clone(),
            self.cpu.to_string(),
            self.gpu.to_string(),
            self.layout.clone(),
            self.attached.to_string(),
        ]
    }
}

/// The lock is inherited as stdin. A driver left behind by a killed shepherd
/// still holds the transaction until it exits. No job environment is inherited.
pub(crate) fn program(
    path: &str,
    lock: &File,
    seconds: u16,
    args: &[String],
) -> io::Result<String> {
    let uid = rustix::process::geteuid().as_raw();
    let groups = if uid == 0 {
        Vec::new()
    } else {
        vec![rustix::process::getegid().as_raw()]
    };
    purr_plugin::trust::check(Path::new(path), &[uid], &groups).map_err(io::Error::other)?;
    let mut child = Command::new(path)
        .args(args)
        .current_dir("/")
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .stdin(Stdio::from(lock.try_clone()?))
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()?;
    let start = Instant::now();
    let timeout = Duration::from_secs(seconds.into());
    let mut text = Vec::new();
    let mut wait = || -> io::Result<()> {
        let Some(mut pipe) = child.stdout.take() else {
            return Err(io::Error::other("no driver output pipe"));
        };
        rustix::fs::fcntl_setfl(&pipe, rustix::fs::OFlags::NONBLOCK)?;
        loop {
            let mut chunk = [0; 4096];
            match pipe.read(&mut chunk) {
                Ok(0) => {}
                Ok(n) => {
                    if text.len() + n > MAX_ANSWER {
                        return Err(io::Error::other("hardware driver answer too large"));
                    }
                    text.extend_from_slice(&chunk[..n]);
                    continue;
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                Err(e) => return Err(e),
            }
            if let Some(status) = child.try_wait()? {
                if !status.success() {
                    return Err(io::Error::other(format!(
                        "hardware driver returned {status}"
                    )));
                }
                // It can have exited between an empty read and try_wait.
                pipe.take((MAX_ANSWER + 1) as u64).read_to_end(&mut text)?;
                if text.len() > MAX_ANSWER {
                    return Err(io::Error::other("hardware driver answer too large"));
                }
                return Ok(());
            }
            if start.elapsed() >= timeout {
                return Err(io::Error::other("hardware driver timed out"));
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    };
    if let Err(e) = wait() {
        // Only an unreaped child owns its process id.
        if matches!(child.try_wait(), Ok(None)) {
            // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort kill of timed-out or failed driver process group
            let _ = purr_sys::process::kill(-(child.id() as i32), libc::SIGKILL);
            // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort reap of killed driver child
            let _ = child.wait();
        }
        return Err(e);
    }
    String::from_utf8(text).map_err(io::Error::other)
}

fn read_microwatts(path: &Path) -> io::Result<u64> {
    let mut s = String::new();
    File::open(path)?.take(64).read_to_string(&mut s)?;
    let value = s.trim().parse::<u64>().map_err(io::Error::other)?;
    if value == 0 {
        return Err(io::Error::other("zero hardware limit"));
    }
    Ok(value)
}

/// Resolve sysfs links once under the node lock. Tests supply a private
/// directory to exercise this adapter without accessing machine settings.
fn constraint(root: &Path, path: &str, cpu: bool) -> io::Result<PathBuf> {
    let path = path
        .strip_prefix("/sys/")
        .ok_or_else(|| io::Error::other("expected sysfs path"))?;
    let file = root.join(path).canonicalize()?;
    let label = file
        .file_name()
        .and_then(|f| f.to_str())
        .unwrap_or_default();
    if !file.starts_with(root) || !purr_core::equipment::constraint_name(label, cpu) {
        return Err(io::Error::other("unexpected power constraint file"));
    }
    Ok(file)
}

#[derive(Debug)]
pub(super) struct Interface {
    lock: File,
    // Also exclude another cooperating spool pointing at either physical file.
    controls: Vec<File>,
    cpu: Option<PathBuf>,
    gpu: Option<PathBuf>,
    program: Option<String>,
    timeout: u16,
}

impl Interface {
    pub(super) fn open(profile: &Profile, lock: File, root: &Path) -> io::Result<Self> {
        let mut io = Self {
            lock,
            controls: Vec::new(),
            cpu: None,
            gpu: None,
            program: None,
            timeout: profile.timeout,
        };
        match &profile.driver {
            Driver::Program(p) => io.program = Some(p.clone()),
            Driver::Sysfs { cpu, gpu } => {
                io.cpu = cpu
                    .as_deref()
                    .map(|p| constraint(root, p, true))
                    .transpose()?;
                io.gpu = gpu
                    .as_deref()
                    .map(|p| constraint(root, p, false))
                    .transpose()?;
                for path in [&io.cpu, &io.gpu].into_iter().flatten() {
                    let control = File::open(path)?;
                    control.try_lock().map_err(io::Error::other)?;
                    io.controls.push(control);
                }
            }
        }
        Ok(io)
    }

    pub(super) fn fenced(&self) -> bool {
        self.program.is_some()
    }

    pub(super) fn paths(&self) -> (Option<PathBuf>, Option<PathBuf>) {
        (self.cpu.clone(), self.gpu.clone())
    }

    pub(super) fn inspect(&self) -> io::Result<Device> {
        if let Some(p) = &self.program {
            return Device::read(&program(p, &self.lock, self.timeout, &["inspect".into()])?);
        }
        let read = |path: &Option<PathBuf>| path.as_deref().map_or(Ok(0), read_microwatts);
        Ok(Device {
            owner: "-".into(),
            cpu: read(&self.cpu)?,
            gpu: read(&self.gpu)?,
            layout: "-".into(),
            attached: 0,
        })
    }

    /// Return successfully only after a separate readback matches every field.
    pub(super) fn exchange(&self, before: &Device, after: &Device) -> io::Result<()> {
        if let Some(p) = &self.program {
            let mut args = vec!["cas".to_owned()];
            args.extend(before.words());
            args.extend(after.words());
            // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=errors propagated via ?; cas stdout is unused and verified via inspect
            let _ = program(p, &self.lock, self.timeout, &args)?;
        } else {
            for (path, was, next) in [
                (&self.cpu, before.cpu, after.cpu),
                (&self.gpu, before.gpu, after.gpu),
            ] {
                if let Some(path) = path {
                    if read_microwatts(path)? != was {
                        return Err(io::Error::other(
                            "power limit changed outside this allocation",
                        ));
                    }
                    if was != next {
                        let mut file = OpenOptions::new()
                            .write(true)
                            .truncate(true)
                            .custom_flags(libc::O_NOFOLLOW)
                            .open(path)?;
                        file.write_all(format!("{next}\n").as_bytes())?;
                    }
                }
            }
        }
        if self.inspect()? != *after {
            return Err(io::Error::other("hardware readback disagrees with request"));
        }
        Ok(())
    }

    /// Attach real instance identities to the predeclared logical GPU slots.
    pub(super) fn slices(&self, owner: &str, count: u16) -> io::Result<Vec<Slice>> {
        let path = self
            .program
            .as_ref()
            .ok_or_else(|| io::Error::other("no slice driver"))?;
        let text = program(
            path,
            &self.lock,
            self.timeout,
            &["slices".into(), owner.into()],
        )?;
        let mut mapped = Vec::new();
        let mut ids = BTreeSet::new();
        let mut files = BTreeSet::new();
        for line in text.lines() {
            let words: Vec<_> = line.split_ascii_whitespace().collect();
            let [uuid, file, card, instance] = words.as_slice() else {
                return Err(io::Error::other("invalid slice mapping"));
            };
            let paths = [file, card, instance].map(|f| Path::new(*f));
            if !uuid.starts_with("MIG-")
                || !name(uuid)
                || !ids.insert(*uuid)
                || !files.insert(*file)
                || paths
                    .iter()
                    .any(|p| !p.is_absolute() || fs::metadata(p).is_err())
            {
                return Err(io::Error::other(
                    "duplicate or unavailable device in slice mapping",
                ));
            }
            mapped.push(Slice {
                uuid: (*uuid).into(),
                file: (*file).into(),
                card: (*card).into(),
                instance: (*instance).into(),
            });
        }
        if mapped.len() != usize::from(count) {
            return Err(io::Error::other("wrong slice count from hardware driver"));
        }
        Ok(mapped)
    }
}
