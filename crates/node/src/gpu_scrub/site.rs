//! Challenge-bound, separate erasure and independent whole-device readback.
//! The trusted site programs implement the physical operations.
//!
//! Executable SHA-256 digests and open-fd metadata are pinned before spawning
//! each invocation. Note that `crate::equipment::program` currently executes by
//! path rather than `execveat` on the pinned descriptor; closing that residual
//! exec-path window requires extending `equipment::driver::program`.
use std::collections::BTreeSet;
use std::fs::{self, OpenOptions};
use std::io::{self, Read};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;
use std::time::Instant;

use purr_core::gpu_scrub::{Policy, cleared};
use sha2::{Digest, Sha256};

use super::{
    Device, Order, ScrubContext, error, lock, nonce, record_dirty_readback, record_malformed_reply,
    record_timeout, trusted_uid,
};

const MAX_EXECUTABLE_BYTES: u64 = 256 << 20;

/// Metadata and SHA-256 digest captured from an open file descriptor of a
/// trusted cleanup executable.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct PinnedExecutable {
    pub(super) dev: u64,
    pub(super) ino: u64,
    pub(super) len: u64,
    pub(super) mtime: i64,
    pub(super) mtime_nsec: i64,
    pub(super) sha256: [u8; 32],
}

/// Aggregated verifier proof and timing collected across a clear pass.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct ClearProof {
    pub(super) devices_cleared: u32,
    pub(super) examined_bytes: u64,
    pub(super) dirty_bytes: u64,
    pub(super) clients: u64,
    pub(super) host_mappings: u64,
    pub(super) erase_elapsed_us: u64,
    pub(super) verify_elapsed_us: u64,
    pub(super) program_sha256: [u8; 32],
    pub(super) verify_sha256: [u8; 32],
}

impl ClearProof {
    pub(super) fn absorb(&mut self, other: Self) {
        self.devices_cleared = self.devices_cleared.saturating_add(other.devices_cleared);
        self.examined_bytes = self.examined_bytes.saturating_add(other.examined_bytes);
        self.dirty_bytes = self.dirty_bytes.saturating_add(other.dirty_bytes);
        self.clients = self.clients.saturating_add(other.clients);
        self.host_mappings = self.host_mappings.saturating_add(other.host_mappings);
        self.erase_elapsed_us = self.erase_elapsed_us.saturating_add(other.erase_elapsed_us);
        self.verify_elapsed_us = self
            .verify_elapsed_us
            .saturating_add(other.verify_elapsed_us);
        self.program_sha256 = other.program_sha256;
        self.verify_sha256 = other.verify_sha256;
    }
}

/// Verify path trust, open without following a final symlink, pin open-fd
/// metadata, compute the SHA-256 digest, and reject mismatches against
/// `expected_sha256` when supplied.
pub(super) fn pin_executable(
    path: &str,
    expected_sha256: Option<[u8; 32]>,
) -> io::Result<PinnedExecutable> {
    let owner = trusted_uid();
    let owners = if owner == 0 {
        &[][..]
    } else {
        std::slice::from_ref(&owner)
    };
    let groups = if owner == 0 {
        Vec::new()
    } else {
        vec![rustix::process::getegid().as_raw()]
    };
    pin_executable_for(path, expected_sha256, owners, &groups, owner)
}

fn pin_executable_for(
    path: &str,
    expected_sha256: Option<[u8; 32]>,
    owners: &[u32],
    groups: &[u32],
    expected_uid: u32,
) -> io::Result<PinnedExecutable> {
    purr_plugin::trust::check(Path::new(path), owners, groups).map_err(io::Error::other)?;
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)?;
    let before = file.metadata()?;
    if !before.is_file()
        || (before.uid() != 0 && before.uid() != expected_uid)
        || before.mode() & 0o111 == 0
        || before.len() > MAX_EXECUTABLE_BYTES
    {
        return Err(error("cleanup commands must be root-owned executables"));
    }
    let mut hasher = Sha256::new();
    let mut buf = [0_u8; 8192];
    let mut total = 0_u64;
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        total = total.saturating_add(n as u64);
        if total > MAX_EXECUTABLE_BYTES {
            return Err(error("cleanup executable exceeds maximum allowed size"));
        }
        hasher.update(&buf[..n]);
    }
    let after = file.metadata()?;
    if (
        before.dev(),
        before.ino(),
        before.len(),
        before.mtime(),
        before.mtime_nsec(),
    ) != (
        after.dev(),
        after.ino(),
        after.len(),
        after.mtime(),
        after.mtime_nsec(),
    ) || total != before.len()
    {
        return Err(error("cleanup executable changed while hashing"));
    }
    let sha256: [u8; 32] = hasher.finalize().into();
    if let Some(expected) = expected_sha256
        && sha256 != expected
    {
        return Err(error("cleanup executable digest mismatch"));
    }
    Ok(PinnedExecutable {
        dev: before.dev(),
        ino: before.ino(),
        len: before.len(),
        mtime: before.mtime(),
        mtime_nsec: before.mtime_nsec(),
        sha256,
    })
}

pub(super) fn trusted(policy: &Policy) -> io::Result<(PinnedExecutable, PinnedExecutable)> {
    let prog = pin_executable(&policy.program, None)?;
    let verify = pin_executable(&policy.verify, None)?;
    if (prog.dev, prog.ino) == (verify.dev, verify.ino) {
        return Err(error("readback must use an independent executable"));
    }
    Ok((prog, verify))
}

pub(super) fn device(path: &str) -> io::Result<(u32, u32)> {
    #[cfg(test)]
    if let Some(num) = test_hooks::device(path) {
        return num;
    }
    let path = Path::new(path);
    let resolved = path.canonicalize()?;
    if !resolved.starts_with("/dev") {
        return Err(error("device resolves outside /dev"));
    }
    for item in [path, &resolved] {
        for dir in item.ancestors().skip(1) {
            let meta = fs::symlink_metadata(dir)?;
            if !meta.is_dir() || meta.uid() != 0 || meta.mode() & 0o022 != 0 {
                return Err(error("untrusted device path"));
            }
        }
        if fs::symlink_metadata(item)?.uid() != 0 {
            return Err(error("untrusted device owner"));
        }
    }
    crate::gpu::numbers(path).ok_or_else(|| error("missing GPU character device"))
}

pub(super) fn inventory(policy: &Policy, order: &Order) -> io::Result<Vec<Device>> {
    let _ = trusted(policy)?;
    let rank = order.launch.rank as usize;
    let info = &order.launch.info;
    let configured = &info.peers[rank].devices;
    if policy.files.len() != configured.len() {
        return Err(error("incomplete device inventory"));
    }
    let mut devices = Vec::new();
    let mut numbers = BTreeSet::new();
    for (file, config) in policy.files.iter().zip(configured) {
        let number = device(file)?;
        if !numbers.insert(number)
            || config.kind != "gpu"
            || config.shared_as.is_some()
            || config.units != 1
            || config.file.as_ref() != Some(file)
        {
            return Err(error("shared, aliased or replaced device"));
        }
        devices.push(Device {
            file: file.clone(),
            number,
            uuid: String::new(),
            capacity: 0,
        });
    }
    let mut seen = BTreeSet::new();
    for held in &info.alloc.nodes[rank].devices {
        if !seen.insert(held.device)
            || held.units != 1
            || usize::from(held.device) >= configured.len()
            || info
                .gres_names
                .get(held.kind.idx())
                .is_none_or(|kind| kind != "gpu")
        {
            return Err(error("invalid or shared allocation"));
        }
    }
    for found in &order.gpus {
        if !crate::gpu::numbers(found).is_some_and(|number| numbers.contains(&number)) {
            return Err(error("uncovered GPU on this node"));
        }
    }
    Ok(devices)
}

fn ask(
    dir: &Path,
    ctx: &ScrubContext<'_>,
    d: &Device,
    action: &str,
    phase: &str,
    expected_sha256: Option<[u8; 32]>,
) -> io::Result<(Vec<String>, PinnedExecutable)> {
    let policy = ctx.policy;
    let (prog, verify) = trusted(policy)?;
    let path = if action == "erase" {
        &policy.program
    } else {
        &policy.verify
    };
    let pinned = if action == "erase" { prog } else { verify };
    if let Some(expected) = expected_sha256
        && pinned.sha256 != expected
    {
        return Err(error("cleanup executable digest mismatch"));
    }
    if device(&d.file)? != d.number {
        return Err(error("GPU number changed"));
    }
    let args = [
        action.to_owned(),
        phase.to_owned(),
        ctx.node.to_owned(),
        ctx.machine.to_owned(),
        ctx.run.job.0.to_string(),
        ctx.run.attempt.to_string(),
        ctx.uid.to_string(),
        format!("{:032x}", ctx.generation),
        format!("{:032x}", nonce()?),
        d.file.clone(),
        format!("{}:{}", d.number.0, d.number.1),
        if d.uuid.is_empty() {
            "-".into()
        } else {
            d.uuid.clone()
        },
        d.capacity.to_string(),
    ];
    #[cfg(test)]
    {
        let label = format!("{action}:{phase}:{}", d.file);
        super::fault::check(super::fault::Point::BeforeExec, &label)?;
        if let Some(reply) = test_hooks::exec(action, phase, d, &args) {
            let reply = reply.inspect_err(|e| {
                if e.to_string().contains("timed out") {
                    record_timeout();
                }
            })?;
            let fields = echoed(&reply, &args)?;
            return Ok((fields, pinned));
        }
    }
    // Re-pin the path immediately before spawn when a digest expectation is active.
    let pinned = pin_executable(path, Some(pinned.sha256))?;
    // The driver's stdin is an additional flock. A child that survived a
    // killed supervisor blocks replay, even if the main transaction lock
    // was released. A background writer also prevents a valid response.
    let action_lock = "gpu-scrub-action-lock";
    let reply =
        match crate::equipment::program(path, &lock(dir, action_lock)?, policy.seconds, &args) {
            Ok(reply) => reply,
            Err(e) => {
                if e.to_string().contains("timed out") {
                    record_timeout();
                }
                return Err(e);
            }
        };
    drop(lock(dir, action_lock)?);
    let fields = echoed(&reply, &args)?;
    Ok((fields, pinned))
}

fn echoed(reply: &str, args: &[String]) -> io::Result<Vec<String>> {
    let text = reply.strip_suffix('\n').unwrap_or(reply);
    let words = text.split(' ').map(str::to_owned).collect::<Vec<_>>();
    if !words.starts_with(args) || text.chars().any(char::is_control) {
        record_malformed_reply();
        return Err(error("stale or mismatched device acknowledgment"));
    }
    Ok(words[args.len()..].to_vec())
}

fn number(word: &str) -> io::Result<u64> {
    if word.is_empty() || !word.bytes().all(|b| b.is_ascii_digit()) {
        record_malformed_reply();
        return Err(error("unsigned decimal device count required"));
    }
    word.parse().map_err(|_| {
        record_malformed_reply();
        error("invalid readback count")
    })
}

fn inspect(
    dir: &Path,
    ctx: &ScrubContext<'_>,
    d: &Device,
    phase: &str,
    expected_verify_sha256: Option<[u8; 32]>,
) -> io::Result<(String, u64)> {
    let (answer, _) = ask(dir, ctx, d, "identify", phase, expected_verify_sha256)?;
    let [uuid, size, whole, clients, mappings] = answer.as_slice() else {
        record_malformed_reply();
        return Err(error("missing inventory proof"));
    };
    if !purr_core::equipment::name(uuid)
        || uuid.starts_with("MIG-")
        || whole != "whole"
        || clients != "0"
        || mappings != "0"
    {
        return Err(error("active clients, mappings or non-whole GPU"));
    }
    let capacity = number(size)?;
    if capacity == 0 {
        record_malformed_reply();
        return Err(error("invalid device capacity"));
    }
    Ok((uuid.clone(), capacity))
}

pub(super) fn identify(
    dir: &Path,
    ctx: &ScrubContext<'_>,
    devices: &mut [Device],
) -> io::Result<()> {
    let (_, verify_pin) = trusted(ctx.policy)?;
    for device_entry in devices {
        let (uuid, capacity) = inspect(dir, ctx, device_entry, "enter", Some(verify_pin.sha256))?;
        device_entry.uuid = uuid;
        device_entry.capacity = capacity;
    }
    Ok(())
}

pub(super) fn clear(
    dir: &Path,
    ctx: &ScrubContext<'_>,
    d: &Device,
    phase: &str,
) -> io::Result<ClearProof> {
    let (prog_pin, verify_pin) = trusted(ctx.policy)?;
    let (uuid, bytes) = inspect(dir, ctx, d, phase, Some(verify_pin.sha256))?;
    if (uuid, bytes) != (d.uuid.clone(), d.capacity) {
        return Err(error("physical GPU identity or capacity changed"));
    }
    let erase_started = Instant::now();
    let (erase_answer, erase_pin) = ask(dir, ctx, d, "erase", phase, Some(prog_pin.sha256))?;
    let erase_elapsed_us = u64::try_from(erase_started.elapsed().as_micros()).unwrap_or(u64::MAX);
    if !erase_answer.is_empty() {
        record_malformed_reply();
        return Err(error("malformed erase reply"));
    }
    let verify_started = Instant::now();
    let (answer, final_verify_pin) = ask(dir, ctx, d, "verify", phase, Some(verify_pin.sha256))?;
    let verify_elapsed_us = u64::try_from(verify_started.elapsed().as_micros()).unwrap_or(u64::MAX);
    let [read, dirty, clients, mappings] = answer.as_slice() else {
        record_malformed_reply();
        return Err(error("missing independent readback"));
    };
    let examined_bytes = number(read)?;
    let dirty_bytes = number(dirty)?;
    let client_count = number(clients)?;
    let mapping_count = number(mappings)?;
    if !cleared(
        d.capacity,
        examined_bytes,
        dirty_bytes,
        client_count,
        mapping_count,
    ) {
        record_dirty_readback();
        return Err(error(
            "incomplete readback, remaining GPU data, clients or host mappings",
        ));
    }
    Ok(ClearProof {
        devices_cleared: 1,
        examined_bytes,
        dirty_bytes,
        clients: client_count,
        host_mappings: mapping_count,
        erase_elapsed_us,
        verify_elapsed_us,
        program_sha256: erase_pin.sha256,
        verify_sha256: final_verify_pin.sha256,
    })
}

#[cfg(test)]
pub(super) mod test_hooks {
    use std::cell::RefCell;
    use std::io;

    use super::Device;

    type DeviceHook = Box<dyn FnMut(&str) -> io::Result<(u32, u32)>>;
    type ExecHook = Box<dyn FnMut(&str, &str, &Device, &[String]) -> io::Result<String>>;

    thread_local! {
        static DEVICE: RefCell<Option<DeviceHook>> = const { RefCell::new(None) };
        static EXEC: RefCell<Option<ExecHook>> = const { RefCell::new(None) };
    }

    pub(in crate::gpu_scrub) struct Guard;

    impl Drop for Guard {
        fn drop(&mut self) {
            DEVICE.with(|slot| *slot.borrow_mut() = None);
            EXEC.with(|slot| *slot.borrow_mut() = None);
        }
    }

    pub(in crate::gpu_scrub) fn install(
        device_hook: impl FnMut(&str) -> io::Result<(u32, u32)> + 'static,
        exec_hook: impl FnMut(&str, &str, &Device, &[String]) -> io::Result<String> + 'static,
    ) -> Guard {
        DEVICE.with(|slot| *slot.borrow_mut() = Some(Box::new(device_hook)));
        EXEC.with(|slot| *slot.borrow_mut() = Some(Box::new(exec_hook)));
        Guard
    }

    pub(super) fn device(path: &str) -> Option<io::Result<(u32, u32)>> {
        DEVICE.with(|slot| slot.borrow_mut().as_mut().map(|hook| hook(path)))
    }

    pub(super) fn exec(
        action: &str,
        phase: &str,
        d: &Device,
        args: &[String],
    ) -> Option<io::Result<String>> {
        EXEC.with(|slot| {
            slot.borrow_mut()
                .as_mut()
                .map(|hook| hook(action, phase, d, args))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn an_acknowledgment_is_bound_to_every_field() {
        let header = "verify leave n5 host 31 4 1001 gen nonce /dev/nvidia0 195:0 GPU-a 4096";
        let args: Vec<_> = header.split(' ').map(str::to_owned).collect();
        let reply = format!("{header} 4096 0 0 0\n");
        assert_eq!(echoed(&reply, &args).unwrap(), ["4096", "0", "0", "0"]);
        for i in 0..args.len() {
            let mut other = args.clone();
            other[i].push('x');
            assert!(echoed(&reply, &other).is_err());
        }
        assert!(echoed(&format!("{reply}{reply}"), &args).is_err());
        for value in ["", "+0", "-0", "0x0", "18446744073709551616"] {
            assert!(number(value).is_err());
        }
    }

    #[test]
    fn executable_digest_pinning_matches_and_rejects_mismatch_and_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let prog = dir.path().join("erase");
        fs::write(&prog, b"#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(&prog, fs::Permissions::from_mode(0o700)).unwrap();
        let uid = rustix::process::geteuid().as_raw();
        let gid = rustix::process::getegid().as_raw();
        let pinned = pin_executable_for(prog.to_str().unwrap(), None, &[uid], &[gid], uid).unwrap();
        let recheck = pin_executable_for(
            prog.to_str().unwrap(),
            Some(pinned.sha256),
            &[uid],
            &[gid],
            uid,
        )
        .unwrap();
        assert_eq!(pinned, recheck);
        let mut wrong = pinned.sha256;
        wrong[0] ^= 1;
        let err = pin_executable_for(prog.to_str().unwrap(), Some(wrong), &[uid], &[gid], uid)
            .unwrap_err();
        assert!(err.to_string().contains("digest mismatch"), "{err}");
        let link = dir.path().join("erase-link");
        std::os::unix::fs::symlink(&prog, &link).unwrap();
        assert!(pin_executable_for(link.to_str().unwrap(), None, &[uid], &[gid], uid).is_err());
    }
}
