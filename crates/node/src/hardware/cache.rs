//! Per-boot UID-scoped cache for CPU topology and RDMA ports.
//!
//! GPU inventory and MIG slice transitions are always probed live whenever GPU device files
//! exist on the host; this cache stores only the slower static CPU/RDMA discovery result.

use std::collections::BTreeSet;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use purr_core::affinity::Hca;
use serde::{Deserialize, Serialize};

use super::{Topology, rdma, topology};

/// Format version for the per-boot CPU/RDMA topology cache file.
const HARDWARE_CACHE_VERSION: u32 = 2;
/// Upper bound on bytes read from the per-boot hardware cache file.
const MAX_CACHE_BYTES: u64 = 16 * 1024 * 1024;
/// Directory holding the per-boot UID-scoped hardware cache and lock files.
const CACHE_DIR: &str = "/tmp";

/// Spool directories whose configured node has zero GPU/shard GRES devices.
static NO_GPU_PROBE: Mutex<BTreeSet<PathBuf>> = Mutex::new(BTreeSet::new());

/// Marks `spool_dir` as belonging to a configured node with zero GPU/shard GRES
/// devices so the next node daemon startup skips spawning `purr meter --describe`.
pub fn set_no_gpu_probe(spool_dir: &Path) {
    let mut guard = NO_GPU_PROBE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    guard.insert(spool_dir.to_owned());
}

/// Consumes the zero-GPU probe hint for `spool_dir`, returning `true` if set.
pub(crate) fn take_no_gpu_probe(spool_dir: &Path) -> bool {
    let mut guard = NO_GPU_PROBE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    guard.remove(spool_dir)
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct HardwareCache {
    version: u32,
    boot_id: String,
    affinity: Vec<usize>,
    topology: Topology,
    ports: Vec<Hca>,
}

impl HardwareCache {
    fn matches_topology(&self, boot_id: &str, affinity: &[usize]) -> bool {
        self.version == HARDWARE_CACHE_VERSION
            && !boot_id.is_empty()
            && self.boot_id == boot_id
            && self.affinity == affinity
    }
}

/// Returns the kernel boot ID string, or empty if unreadable.
pub(super) fn current_boot_id() -> String {
    std::fs::read_to_string("/proc/sys/kernel/random/boot_id")
        .unwrap_or_default()
        .trim()
        .to_owned()
}

fn cache_path(dir: &Path, uid: u32) -> PathBuf {
    dir.join(format!("purr-hw-v2-{uid}.cache"))
}

fn cache_lock_path(dir: &Path, uid: u32) -> PathBuf {
    dir.join(format!("purr-hw-v2-{uid}.lock"))
}

fn is_safe_private_file(meta: &std::fs::Metadata, uid: u32) -> bool {
    meta.file_type().is_file()
        && meta.uid() == uid
        && meta.nlink() == 1
        && meta.mode().trailing_zeros() >= 6
}

fn read_cache_in(dir: &Path, uid: u32) -> Option<HardwareCache> {
    let path = cache_path(dir, uid);
    let lmeta = std::fs::symlink_metadata(&path).ok()?;
    if !is_safe_private_file(&lmeta, uid) {
        return None;
    }
    let file = File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(&path)
        .ok()?;
    let fmeta = file.metadata().ok()?;
    if !is_safe_private_file(&fmeta, uid)
        || fmeta.ino() != lmeta.ino()
        || fmeta.dev() != lmeta.dev()
    {
        return None;
    }
    let mut buf = Vec::new();
    file.take(MAX_CACHE_BYTES + 1).read_to_end(&mut buf).ok()?;
    if buf.len() as u64 > MAX_CACHE_BYTES {
        return None;
    }
    let cache: HardwareCache = postcard::from_bytes(&buf).ok()?;
    (cache.version == HARDWARE_CACHE_VERSION).then_some(cache)
}

fn open_cache_lock_in(dir: &Path, uid: u32) -> Option<File> {
    let path = cache_lock_path(dir, uid);
    let file = File::options()
        .read(true)
        .write(true)
        .create(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(&path)
        .ok()?;
    let meta = file.metadata().ok()?;
    if !is_safe_private_file(&meta, uid) {
        return None;
    }
    rustix::fs::flock(&file, rustix::fs::FlockOperation::LockExclusive).ok()?;
    Some(file)
}

fn write_cache_in(dir: &Path, uid: u32, cache: &HardwareCache) -> io::Result<()> {
    let path = cache_path(dir, uid);
    if let Ok(existing) = std::fs::symlink_metadata(&path)
        && !is_safe_private_file(&existing, uid)
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "hardware cache path is not a private regular file owned by current user",
        ));
    }
    let mut nonce = [0_u8; 8];
    purr_sys::os::random(&mut nonce)?;
    let hex = format!("{:016x}", u64::from_ne_bytes(nonce));
    let tmp = dir.join(format!(
        ".purr-hw-v2-{uid}.{}.{hex}.tmp",
        std::process::id()
    ));
    let bytes = purr_net::to_vec(cache).map_err(io::Error::from)?;
    let mut file = File::options()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&tmp)?;
    let write_res = (|| -> io::Result<()> {
        let meta = file.metadata()?;
        if !is_safe_private_file(&meta, uid) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "hardware cache temp file permissions check failed",
            ));
        }
        file.write_all(&bytes)?;
        file.flush()
    })();
    drop(file);
    if let Err(err) = write_res {
        // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort cleanup of temp cache file on write failure
        let _ = std::fs::remove_file(&tmp);
        return Err(err);
    }
    if let Err(err) = std::fs::rename(&tmp, &path) {
        // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort cleanup of temp cache file on rename failure
        let _ = std::fs::remove_file(&tmp);
        return Err(err);
    }
    Ok(())
}

/// Reads this machine's CPU topology and RDMA ports, sharing one per-boot cache lookup and
/// exclusive lock across concurrent node daemons and CLI inspections.
pub(super) fn cached_topology_and_ports() -> (Topology, Vec<Hca>) {
    let boot_id = current_boot_id();
    let affinity = purr_sys::process::affinity();
    let uid = rustix::process::geteuid().as_raw();
    let dir = Path::new(CACHE_DIR);
    if !boot_id.is_empty()
        && let Some(cached) = read_cache_in(dir, uid)
        && cached.matches_topology(&boot_id, &affinity)
    {
        return (cached.topology, cached.ports);
    }
    let lock = (!boot_id.is_empty())
        .then(|| open_cache_lock_in(dir, uid))
        .flatten();
    if !boot_id.is_empty()
        && let Some(cached) = read_cache_in(dir, uid)
        && cached.matches_topology(&boot_id, &affinity)
    {
        return (cached.topology, cached.ports);
    }
    let topo = topology(Path::new("/sys"), &affinity);
    let ports = rdma::ports(Path::new("/sys"), &topo);
    if !boot_id.is_empty() && lock.is_some() {
        let entry = HardwareCache {
            version: HARDWARE_CACHE_VERSION,
            boot_id,
            affinity,
            topology: topo.clone(),
            ports: ports.clone(),
        };
        // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort per-boot hardware cache write; next startup falls back to live probe
        let _ = write_cache_in(dir, uid, &entry);
    }
    (topo, ports)
}

#[cfg(test)]
mod cache_tests {
    use std::os::unix::fs::PermissionsExt;

    use super::super::{Described, found_in_with_ports};
    use super::*;
    use crate::meter::SliceOf;

    fn sample_cache(boot_id: &str) -> HardwareCache {
        HardwareCache {
            version: HARDWARE_CACHE_VERSION,
            boot_id: boot_id.to_owned(),
            affinity: vec![0, 1],
            topology: Topology {
                sockets: 1,
                cores_per_socket: 2,
                threads: 1,
                cores: vec![vec![0], vec![1]],
                verified_packages: true,
                ..Topology::default()
            },
            ports: Vec::new(),
        }
    }

    #[test]
    fn no_gpu_probe_hint_is_per_spool_and_consumed_once() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("node-a");
        let b = dir.path().join("node-b");
        assert!(!take_no_gpu_probe(&a));
        set_no_gpu_probe(&a);
        assert!(!take_no_gpu_probe(&b));
        assert!(take_no_gpu_probe(&a));
        assert!(!take_no_gpu_probe(&a));
    }

    #[test]
    fn cache_round_trips_with_0600_and_validates_key_fields() {
        let dir = tempfile::tempdir().unwrap();
        let uid = rustix::process::geteuid().as_raw();
        let entry = sample_cache("boot-1");
        write_cache_in(dir.path(), uid, &entry).unwrap();
        let path = cache_path(dir.path(), uid);
        let meta = std::fs::symlink_metadata(&path).unwrap();
        assert!(meta.file_type().is_file());
        assert_eq!(meta.mode() & 0o077, 0);
        let loaded = read_cache_in(dir.path(), uid).unwrap();
        assert_eq!(loaded, entry);
        assert!(loaded.matches_topology("boot-1", &[0, 1]));
        assert!(!loaded.matches_topology("boot-2", &[0, 1]));
        assert!(!loaded.matches_topology("boot-1", &[0]));
        assert!(!loaded.matches_topology("", &[0, 1]));

        let mut stale_ver = entry;
        stale_ver.version = 1;
        assert!(!stale_ver.matches_topology("boot-1", &[0, 1]));
    }

    #[test]
    fn cache_rejects_symlink_and_group_or_world_readable_files() {
        let dir = tempfile::tempdir().unwrap();
        let uid = rustix::process::geteuid().as_raw();
        let entry = sample_cache("boot-1");
        let real = dir.path().join("real.cache");
        write_cache_in(dir.path(), uid, &entry).unwrap();
        let path = cache_path(dir.path(), uid);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(read_cache_in(dir.path(), uid).is_none());
        assert!(write_cache_in(dir.path(), uid, &entry).is_err());

        std::fs::rename(&path, &real).unwrap();
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::os::unix::fs::symlink(&real, &path).unwrap();
        assert!(read_cache_in(dir.path(), uid).is_none());
        assert!(write_cache_in(dir.path(), uid, &entry).is_err());
    }

    #[test]
    fn dynamic_mig_slice_transitions_are_live_over_cached_topology() {
        let dir = tempfile::tempdir().unwrap();
        let uid = rustix::process::geteuid().as_raw();
        let cached = sample_cache("boot-live-mig");
        write_cache_in(dir.path(), uid, &cached).unwrap();
        let loaded = read_cache_in(dir.path(), uid).unwrap();

        let files = vec![PathBuf::from("/dev/nvidia0")];
        let whole_card = vec![Described {
            file: PathBuf::from("/dev/nvidia0"),
            mem_mb: 16_384,
            ..Described::default()
        }];
        let (found_before, slices_before, _) = found_in_with_ports(
            dir.path(),
            &files,
            &whole_card,
            &loaded.topology,
            loaded.ports.clone(),
        );
        assert_eq!(found_before.len(), 1);
        assert_eq!(slices_before, []);

        let mig_divided = vec![
            Described {
                file: PathBuf::from("/dev/nvidia0"),
                mem_mb: 16_384,
                ..Described::default()
            },
            Described {
                file: PathBuf::from("/dev/full"),
                mem_mb: 8_192,
                slice: Some(SliceOf {
                    card: PathBuf::from("/dev/nvidia0"),
                    instance: PathBuf::from("/dev/zero"),
                    uuid: "MIG-test-1".to_owned(),
                }),
                ..Described::default()
            },
            Described {
                file: PathBuf::from("/dev/random"),
                mem_mb: 8_192,
                slice: Some(SliceOf {
                    card: PathBuf::from("/dev/nvidia0"),
                    instance: PathBuf::from("/dev/urandom"),
                    uuid: "MIG-test-2".to_owned(),
                }),
                ..Described::default()
            },
        ];
        let (found_after, slices_after, _) = found_in_with_ports(
            dir.path(),
            &files,
            &mig_divided,
            &loaded.topology,
            loaded.ports,
        );
        assert_eq!(found_after.len(), 2);
        assert_eq!(slices_after.len(), 2);
        assert_eq!(slices_after[0].uuid, "MIG-test-1");
        assert_eq!(slices_after[1].uuid, "MIG-test-2");
    }
}
