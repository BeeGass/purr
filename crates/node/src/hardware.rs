//! What this machine looks like.
//!
//! The controller hands out cores by position. A position is one core of `Topology::cores`,
//! and nothing is assumed about how the kernel numbers CPUs: sockets, SMT, caches and which
//! CPUs may be used all come from the kernel.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use purr_core::affinity::{Endpoint, Hca, IoTopology};
use purr_core::bits::BitSet;
use purr_core::cluster::SelectBy;
use purr_core::msg::{FoundGpu, Hardware};
use purr_core::time::Time;
use serde::{Deserialize, Serialize};

use crate::gpu::Slice;
use crate::meter::{self, Described};

pub(crate) mod rdma;

/// How long the meter may take to say what the drivers know.
const DESCRIBE: Duration = Duration::from_secs(10);
/// Format version for the per-boot hardware cache file.
const HARDWARE_CACHE_VERSION: u32 = 1;
/// Upper bound on bytes read from the per-boot hardware cache file.
const MAX_CACHE_BYTES: u64 = 16 * 1024 * 1024;
/// Directory holding the per-boot UID-scoped hardware cache and lock files.
const CACHE_DIR: &str = "/tmp";
/// Directory holding NVIDIA MIG capability device nodes.
const NVIDIA_CAPS_DIR: &str = "/dev/nvidia-caps";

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
    gpu_files: Vec<PathBuf>,
    nvidia_caps: Vec<(String, u64, u64)>,
    topology: Topology,
    ports: Vec<Hca>,
    gpus_probed: bool,
    found_gpus: Vec<FoundGpu>,
    slices: Vec<Slice>,
    io_topology: IoTopology,
}

impl HardwareCache {
    fn matches_topology(&self, boot_id: &str, affinity: &[usize]) -> bool {
        self.version == HARDWARE_CACHE_VERSION
            && !boot_id.is_empty()
            && self.boot_id == boot_id
            && self.affinity == affinity
    }

    fn matches_gpus(
        &self,
        boot_id: &str,
        affinity: &[usize],
        gpu_files: &[PathBuf],
        nvidia_caps: &[(String, u64, u64)],
    ) -> bool {
        self.gpus_probed
            && self.matches_topology(boot_id, affinity)
            && self.gpu_files == gpu_files
            && self.nvidia_caps == nvidia_caps
    }
}

fn current_boot_id() -> String {
    std::fs::read_to_string("/proc/sys/kernel/random/boot_id")
        .unwrap_or_default()
        .trim()
        .to_owned()
}

fn nvidia_caps_in(caps_dir: &Path) -> Vec<(String, u64, u64)> {
    let Ok(entries) = std::fs::read_dir(caps_dir) else {
        return Vec::new();
    };
    let mut out: Vec<(String, u64, u64)> = entries
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            let meta = std::fs::symlink_metadata(e.path()).ok()?;
            Some((name, meta.ino(), meta.rdev()))
        })
        .collect();
    out.sort_unstable();
    out
}

fn cache_path(dir: &Path, uid: u32) -> PathBuf {
    dir.join(format!("purr-hw-v1-{uid}.cache"))
}

fn cache_lock_path(dir: &Path, uid: u32) -> PathBuf {
    dir.join(format!("purr-hw-v1-{uid}.lock"))
}

fn is_safe_private_file(meta: &std::fs::Metadata, uid: u32) -> bool {
    meta.file_type().is_file() && meta.uid() == uid && meta.mode().trailing_zeros() >= 6
}

fn read_cache_in(dir: &Path, uid: u32) -> Option<HardwareCache> {
    let path = cache_path(dir, uid);
    let lmeta = std::fs::symlink_metadata(&path).ok()?;
    if !is_safe_private_file(&lmeta, uid) {
        return None;
    }
    let file = File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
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
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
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
    let got = rustix::rand::getrandom(&mut nonce, rustix::rand::GetRandomFlags::empty())?;
    if got != nonce.len() {
        return Err(io::Error::other("short random nonce for hardware cache"));
    }
    let mut hex = String::with_capacity(16);
    for byte in nonce {
        hex.push(char::from(b"0123456789abcdef"[usize::from(byte >> 4)]));
        hex.push(char::from(b"0123456789abcdef"[usize::from(byte & 0xf)]));
    }
    let tmp = dir.join(format!(
        ".purr-hw-v1-{uid}.{}.{hex}.tmp",
        std::process::id()
    ));
    let bytes = postcard::to_stdvec(cache).map_err(|e| io::Error::other(e.to_string()))?;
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

/// Kernel CPU IDs grouped by a physical socket or NUMA node ID. IDs can be sparse.
pub(crate) type Domains = BTreeMap<usize, Vec<usize>>;

/// The cores of a node in the order of their positions.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Topology {
    pub(crate) sockets: u16,
    pub(crate) cores_per_socket: u16,
    pub(crate) threads: u16,
    /// The CPU numbers of each core.
    pub(crate) cores: Vec<Vec<usize>>,
    /// Groups of positions that share a last-level cache.
    pub(crate) caches: Vec<BitSet>,
    /// Real sockets, including those that the rectangular controller model combines.
    pub(crate) packages: Domains,
    /// NUMA nodes with usable CPUs. Without NUMA the sockets serve as CPU domains.
    pub(crate) domains: Domains,
    /// Usable CPUs local to a GPU device file, including each MIG compute instance.
    pub(crate) near_gpus: BTreeMap<PathBuf, Vec<usize>>,
    /// PCI locations by physical device file, and available RDMA ports.
    pub(crate) io: std::sync::Arc<IoTopology>,
    /// Every usable CPU had a measured package and sibling list and the
    /// layout did not need the compatibility fallback to a flat machine.
    pub(crate) verified_packages: bool,
}

/// Reads a small file of the kernel.
pub(crate) fn text(path: &Path) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    Some(text.trim().to_owned())
}

/// Parses a CPU list such as `0-3,8,10-11`.
pub(crate) fn cpu_list(list: &str) -> Vec<usize> {
    let mut out = Vec::new();
    for range in list.split(',') {
        let (first, last) = range.split_once('-').unwrap_or((range, range));
        if let (Ok(first), Ok(last)) = (first.trim().parse(), last.trim().parse::<usize>()) {
            // The kernel does not build for more, so a longer range is nonsense.
            out.extend((first..=last).take(1 << 16));
        }
    }
    out
}

/// The last-level cache of a CPU, as the list of CPUs that share it.
fn last_cache(cpu: &Path) -> Option<String> {
    let mut best: Option<(u32, String)> = None;
    for index in std::fs::read_dir(cpu.join("cache")).ok()?.flatten() {
        let dir = index.path();
        let Some(level) = text(&dir.join("level")).and_then(|l| l.parse().ok()) else {
            continue;
        };
        if text(&dir.join("type")).is_some_and(|t| t == "Instruction") {
            continue;
        }
        if best.as_ref().is_none_or(|(b, _)| level > *b)
            && let Some(shared) = text(&dir.join("shared_cpu_list"))
        {
            best = Some((level, shared));
        }
    }
    best.map(|(_, shared)| shared)
}

/// Reads the topology from a mounted sysfs, restricted to the CPUs in `allowed` (all online
/// ones if it is empty).
pub(crate) fn topology(sys: &Path, allowed: &[usize]) -> Topology {
    let cpus = sys.join("devices/system/cpu");
    let online = text(&cpus.join("online")).map_or_else(|| allowed.to_vec(), |l| cpu_list(&l));
    let usable = online
        .into_iter()
        .filter(|c| allowed.is_empty() || allowed.contains(c));
    // Cores by (socket, first CPU of the core).
    let mut cores: BTreeMap<(i64, usize), Vec<usize>> = BTreeMap::new();
    let mut evidenced = true;
    for cpu in usable {
        let dir = cpus.join(format!("cpu{cpu}")).join("topology");
        let socket = text(&dir.join("physical_package_id")).and_then(|t| t.parse().ok());
        evidenced &= socket.is_some_and(|id| id >= 0);
        // Some machines report -1 for "there is only one".
        let socket = socket.unwrap_or(0).max(0);
        let siblings = text(&dir.join("thread_siblings_list"))
            .or_else(|| text(&dir.join("core_cpus_list")))
            .map(|l| cpu_list(&l));
        evidenced &= siblings.as_ref().is_some_and(|s| s.contains(&cpu));
        let first = siblings.and_then(|s| s.into_iter().min()).unwrap_or(cpu);
        cores.entry((socket, first)).or_default().push(cpu);
    }

    let mut packages = Domains::new();
    for ((socket, _), cpus) in &cores {
        packages.entry(*socket as usize).or_default().extend(cpus);
    }
    let nodes = sys.join("devices/system/node");
    let mut domains = Domains::new();
    let usable: BitSet = packages.values().flatten().copied().collect();
    for entry in std::fs::read_dir(nodes).into_iter().flatten().flatten() {
        let name = entry.file_name();
        let Some(id) = name
            .to_str()
            .and_then(|n| n.strip_prefix("node"))
            .and_then(|n| n.parse().ok())
        else {
            continue;
        };
        if let Some(list) = text(&entry.path().join("cpulist")) {
            let cpus: Vec<_> = cpu_list(&list)
                .into_iter()
                .filter(|c| usable.contains(*c))
                .collect();
            if !cpus.is_empty() {
                domains.insert(id, cpus);
            }
        }
    }
    if domains.is_empty() {
        domains.clone_from(&packages);
    }

    let mut per_socket: BTreeMap<i64, (usize, usize)> = BTreeMap::new();
    for ((socket, _), threads) in &cores {
        let entry = per_socket.entry(*socket).or_default();
        entry.0 += 1;
        entry.1 += threads.len();
    }
    let threads = cores.values().map(Vec::len).max().unwrap_or(1);
    let even_threads = cores.values().all(|c| c.len() == threads);
    let (list, threads): (Vec<Vec<usize>>, usize) = if even_threads {
        (cores.into_values().collect(), threads)
    } else {
        // Cores of different sizes, or siblings that may not be used: there is no number of
        // threads per core to report, so every CPU is handed out by itself.
        (cores.into_values().flatten().map(|c| vec![c]).collect(), 1)
    };
    // Sockets are only reported if they are all alike; their product must be what there is.
    let sizes: Vec<usize> = per_socket
        .values()
        .map(|&(n, cpus)| if even_threads { n } else { cpus })
        .collect();
    let even = sizes.windows(2).all(|w| w[0] == w[1]);
    let sockets = if even { sizes.len().max(1) } else { 1 };
    let mut found = Topology {
        verified_packages: evidenced && even && even_threads && !list.is_empty(),
        sockets: sockets as u16,
        cores_per_socket: (list.len() / sockets) as u16,
        threads: threads as u16,
        caches: Vec::new(),
        cores: list,
        packages,
        domains,
        near_gpus: BTreeMap::new(),
        io: std::sync::Arc::default(),
    };

    let mut caches: BTreeMap<String, BitSet> = BTreeMap::new();
    for (position, core) in found.cores.iter().enumerate() {
        let shared = core
            .first()
            .and_then(|c| last_cache(&cpus.join(format!("cpu{c}"))));
        if let Some(shared) = shared {
            caches.entry(shared).or_default().insert(position);
        }
    }
    found.caches = caches.into_values().collect();
    // In the order of the cores they hold, not of their spelling.
    found.caches.sort_by_key(|group| group.iter().next());
    found
}

impl Topology {
    /// Re-derive the allowed positions against the daemon's own measured
    /// topology and policy. Controller-supplied masks alone are insufficient.
    pub(crate) fn application_cpus(
        &self,
        alloc: &purr_core::job::NodeAlloc,
        select: SelectBy,
        request: Option<purr_core::specialization::Request>,
        policy: Option<&purr_core::specialization::Policy>,
    ) -> std::io::Result<Vec<usize>> {
        let failed = || {
            std::io::Error::other(
                "specialization mask does not match the node's CPU topology and site policy",
            )
        };
        let active = request.is_some()
            || alloc.application.is_some()
            || policy.is_some_and(|p| !p.site.is_empty());
        if !active {
            return Ok(self.cpus_of(&alloc.cores, alloc.cpus, select));
        }
        let policy = policy.ok_or_else(failed)?;
        if !self.verified_packages
            || policy.geometry != [self.sockets, self.cores_per_socket, self.threads]
            || self.cores.len() != usize::from(self.sockets) * usize::from(self.cores_per_socket)
            || self
                .cores
                .iter()
                .any(|c| c.len() != usize::from(self.threads))
            || !policy.accepts(select, request, alloc)
        {
            return Err(failed());
        }
        let mut cpus = if let Some(mask) = &alloc.application {
            self.cores
                .iter()
                .flatten()
                .enumerate()
                .filter_map(|(i, &cpu)| mask.contains(i).then_some(cpu))
                .collect::<Vec<_>>()
        } else {
            self.cpus_of(&alloc.cores, alloc.cpus, select)
        };
        cpus.sort_unstable();
        cpus.dedup();
        if cpus.len() != alloc.usable_cpus() as usize || cpus.is_empty() {
            return Err(failed());
        }
        Ok(cpus)
    }

    /// Physical package containing every CPU, or none on absent,
    /// ambiguous or cross-package evidence. IDs need not be consecutive.
    pub(crate) fn package(&self, cpus: &[usize]) -> Option<usize> {
        if !self.verified_packages || cpus.is_empty() {
            return None;
        }
        let mut matching = self
            .packages
            .iter()
            .filter(|(_, members)| cpus.iter().any(|c| members.contains(c)));
        let (&id, members) = matching.next()?;
        (matching.next().is_none() && cpus.iter().all(|c| members.contains(c))).then_some(id)
    }

    /// Match by file, never by the order of the site's device configuration.
    pub(crate) fn note_gpus(&mut self, found: &[FoundGpu]) {
        self.near_gpus = found
            .iter()
            .map(|gpu| {
                let cpus = gpu
                    .cores
                    .iter()
                    .filter_map(|i| self.cores.get(i))
                    .flatten()
                    .copied()
                    .collect();
                (PathBuf::from(&gpu.file), cpus)
            })
            .collect();
    }

    /// The CPUs behind the positions an allocation holds, which stand for `cpus` CPUs.
    pub(crate) fn cpus_of(&self, held: &BitSet, cpus: u32, select: SelectBy) -> Vec<usize> {
        let per = (cpus as usize / held.len().max(1)).max(1);
        // The configuration may hand out fewer threads per core than there are: then one
        // position is one CPU, and they are taken from different cores first.
        let across = select == SelectBy::Core && per == 1;
        let order: Vec<usize> = if across {
            (0..usize::from(self.threads))
                .flat_map(|t| self.cores.iter().filter_map(move |c| c.get(t).copied()))
                .collect()
        } else {
            self.cores.iter().flatten().copied().collect()
        };
        let mut out: Vec<usize> = held
            .iter()
            .flat_map(|p| order.iter().skip(p.saturating_mul(per)).take(per))
            .copied()
            .collect();
        out.sort_unstable();
        out
    }
}

/// GPU device files found under `dev`, in the order of their numbers.
pub(crate) fn gpus_in(dev: &Path, sys: &Path) -> Vec<PathBuf> {
    let numbered = |dir: &Path, prefix: &str| {
        let mut found: Vec<(u32, String)> = std::fs::read_dir(dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| e.file_name().into_string().ok())
            .filter_map(|name| Some((name.strip_prefix(prefix)?.parse().ok()?, name)))
            .collect();
        found.sort_unstable();
        found
    };
    let nvidia = numbered(dev, "nvidia");
    let drm = sys.join("class/drm");
    let amd = numbered(&drm, "renderD")
        .into_iter()
        // AMD's vendor number; other render nodes are displays, not accelerators.
        .filter(|(_, n)| text(&drm.join(n).join("device/vendor")).is_some_and(|v| v == "0x1002"))
        .map(|(_, n)| dev.join("dri").join(n));
    nvidia
        .into_iter()
        .map(|(_, n)| dev.join(n))
        .chain(amd)
        .collect()
}

/// The device files of the GPUs, in the order in which the configuration numbers them.
#[must_use]
pub fn gpus() -> Vec<PathBuf> {
    gpus_in(Path::new("/dev"), Path::new("/sys"))
}

/// The PCI address that the kernel gives the device whose directory in sysfs this is.
pub(crate) fn pci_of(device: &Path) -> Option<String> {
    let uevent = std::fs::read_to_string(device.join("uevent")).ok()?;
    let line = uevent
        .lines()
        .find_map(|l| l.strip_prefix("PCI_SLOT_NAME="));
    line.map(ToOwned::to_owned)
}

/// `dddd:bb:dd.f` in hexadecimal digits, as the kernel names PCI devices.
fn is_pci_address(name: &str) -> bool {
    let Some((domain, name)) = name.split_once(':') else {
        return false;
    };
    let Some((bus, name)) = name.split_once(':') else {
        return false;
    };
    let Some((device, function)) = name.split_once('.') else {
        return false;
    };
    (4..=8).contains(&domain.len())
        && bus.len() == 2
        && device.len() == 2
        && function.len() == 1
        && [domain, bus, device, function]
            .iter()
            .all(|part| part.bytes().all(|b| b.is_ascii_hexdigit()))
        && u8::from_str_radix(device, 16).is_ok_and(|n| n < 32)
        && function.as_bytes()[0] <= b'7'
}

/// Where a PCI device sits, as sysfs has it.
#[derive(Debug, Default)]
struct Place {
    endpoint: Endpoint,
    /// The CPUs next to it.
    cpus: Vec<usize>,
}

fn place(sys: &Path, address: &str) -> Place {
    // It becomes part of a path, so it has to be an address and nothing else.
    if !is_pci_address(address) {
        return Place::default();
    }
    let device = sys.join("bus/pci/devices").join(address);
    // -1, which is no number here, says that there are no nodes.
    let numa = text(&device.join("numa_node")).and_then(|n| n.parse().ok());
    Place {
        endpoint: rdma::endpoint(sys, &device, address, numa),
        cpus: text(&device.join("local_cpulist")).map_or_else(Vec::new, |l| cpu_list(&l)),
    }
}

impl Place {
    fn cores(&self, topology: &Topology) -> BitSet {
        let domain = self
            .endpoint
            .numa
            .and_then(|n| topology.domains.get(&(n as usize)));
        let nearby = |cpu: &usize| {
            let local = self.cpus.is_empty() || self.cpus.contains(cpu);
            local && domain.map_or(!self.cpus.is_empty(), |ids| ids.contains(cpu))
        };
        topology
            .cores
            .iter()
            .enumerate()
            .filter(|(_, cpus)| cpus.iter().any(nearby))
            .map(|(i, _)| i)
            .collect()
    }
}

/// How close two GPUs are, as [`FoundGpu::links`] counts it.
fn closeness(a: &Place, b: &Place, nvlinks: u8) -> u8 {
    if nvlinks > 0 {
        nvlinks.saturating_add(2)
    } else if !a.endpoint.path.is_empty() && a.endpoint.path.first() == b.endpoint.path.first() {
        2
    } else {
        match (a.endpoint.numa, b.endpoint.numa) {
            (Some(a), Some(b)) => u8::from(a == b),
            // Without numbers for the nodes, the CPUs next to each say as much.
            _ => u8::from(!a.cpus.is_empty() && a.cpus == b.cpus),
        }
    }
}

/// The GPUs with these device files: what the drivers said about them, and where sysfs says
/// they are. A card that MIG has divided gives its place to its slices.
fn found_in(
    sys: &Path,
    files: &[PathBuf],
    described: &[Described],
    topology: &Topology,
) -> (Vec<FoundGpu>, Vec<Slice>, IoTopology) {
    let about = |file: &Path| described.iter().find(|d| d.file == file).cloned();
    // Each GPU as the node hands it out, with the file of its card and what that is.
    let mut all: Vec<(Described, &PathBuf, Described)> = Vec::new();
    let mut slices = Vec::new();
    for file in files {
        let card = about(file).unwrap_or_default();
        let before = all.len();
        for slice in described {
            let Some(of) = slice.slice.as_ref().filter(|of| of.card == *file) else {
                continue;
            };
            slices.push(Slice {
                file: slice.file.clone(),
                card: file.clone(),
                instance: of.instance.clone(),
                uuid: of.uuid.clone(),
            });
            all.push((slice.clone(), file, card.clone()));
        }
        if all.len() == before {
            let gpu = Described {
                file: file.clone(),
                ..card.clone()
            };
            all.push((gpu, file, card));
        }
    }
    let places: Vec<Place> = all
        .iter()
        .map(|(_, file, card)| {
            // A render node is found in sysfs even if nobody describes it.
            let address = Some(card.pci.clone()).filter(|a| !a.is_empty());
            let address = address
                .or_else(|| pci_of(&sys.join("class/drm").join(file.file_name()?).join("device")));
            place(sys, &address.unwrap_or_default())
        })
        .collect();
    let found = |(i, (gpu, _, card)): (usize, &(Described, &PathBuf, Described))| {
        // Slices of one card are as close as a card is to itself.
        let link = |(j, (_, other, _)): (usize, &(Described, &PathBuf, Described))| {
            let nvlinks = card.nvlinks.iter().find(|(peer, _)| peer == *other);
            if i == j {
                return 0;
            }
            closeness(&places[i], &places[j], nvlinks.map_or(0, |(_, n)| *n))
        };
        FoundGpu {
            file: gpu.file.to_string_lossy().into_owned(),
            model: gpu.model.clone(),
            mem_mb: gpu.mem_mb,
            cores: places[i].cores(topology),
            links: all.iter().enumerate().map(link).collect(),
        }
    };
    let detected: Vec<_> = all.iter().enumerate().map(found).collect();
    let gpus = detected
        .iter()
        .zip(places)
        .map(|(gpu, place)| (gpu.file.clone(), place.endpoint))
        .collect();
    (
        detected,
        slices,
        IoTopology {
            gpus,
            ports: rdma::ports(sys, topology),
        },
    )
}

/// The GPUs of this machine and where they sit, for a node whose cores are `topology`; in the
/// links of each, its own entry is 0. Slices of divided cards are among them and listed once
/// more with their files. What only the drivers know comes from one call of the meter,
/// `program` if the site has one of its own. Without GPU device files nothing is started.
pub(crate) fn found_gpus(
    topology: &Topology,
    program: Option<&str>,
) -> (Vec<FoundGpu>, Vec<Slice>, IoTopology) {
    let files = gpus();
    if program.is_some() {
        if files.is_empty() {
            return found_in(Path::new("/sys"), &files, &[], topology);
        }
        let described = meter::describe(program, DESCRIBE);
        return found_in(Path::new("/sys"), &files, &described, topology);
    }
    let boot_id = current_boot_id();
    let affinity = purr_sys::process::affinity();
    let caps = nvidia_caps_in(Path::new(NVIDIA_CAPS_DIR));
    let uid = rustix::process::geteuid().as_raw();
    let dir = Path::new(CACHE_DIR);
    if !boot_id.is_empty()
        && let Some(cached) = read_cache_in(dir, uid)
        && cached.matches_gpus(&boot_id, &affinity, &files, &caps)
        && cached.topology == *topology
    {
        return (cached.found_gpus, cached.slices, cached.io_topology);
    }
    let lock = (!boot_id.is_empty())
        .then(|| open_cache_lock_in(dir, uid))
        .flatten();
    if !boot_id.is_empty()
        && let Some(cached) = read_cache_in(dir, uid)
        && cached.matches_gpus(&boot_id, &affinity, &files, &caps)
        && cached.topology == *topology
    {
        return (cached.found_gpus, cached.slices, cached.io_topology);
    }
    let described = if files.is_empty() {
        Vec::new()
    } else {
        meter::describe(None, DESCRIBE)
    };
    let probe_ok = files.is_empty() || !described.is_empty();
    let (found, slices, io_topology) = found_in(Path::new("/sys"), &files, &described, topology);
    if !boot_id.is_empty() && lock.is_some() {
        let existing = read_cache_in(dir, uid);
        let preserve_gpu_entry = !probe_ok
            && existing
                .as_ref()
                .is_some_and(|c| c.matches_gpus(&boot_id, &affinity, &files, &caps));
        if !preserve_gpu_entry {
            let entry = HardwareCache {
                version: HARDWARE_CACHE_VERSION,
                boot_id,
                affinity,
                gpu_files: files,
                nvidia_caps: caps,
                topology: topology.clone(),
                ports: io_topology.ports.clone(),
                gpus_probed: probe_ok,
                found_gpus: found.clone(),
                slices: slices.clone(),
                io_topology: io_topology.clone(),
            };
            // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort per-boot hardware cache write; next startup falls back to live probe
            let _ = write_cache_in(dir, uid, &entry);
        }
    }
    (found, slices, io_topology)
}

/// Reads this machine's CPU topology and RDMA ports without probing GPU drivers.
pub(crate) fn own_hardware_without_gpus() -> (Topology, Vec<FoundGpu>, Vec<Slice>, IoTopology) {
    let boot_id = current_boot_id();
    let affinity = purr_sys::process::affinity();
    let uid = rustix::process::geteuid().as_raw();
    let dir = Path::new(CACHE_DIR);
    if !boot_id.is_empty()
        && let Some(cached) = read_cache_in(dir, uid)
        && cached.matches_topology(&boot_id, &affinity)
    {
        return (
            cached.topology,
            Vec::new(),
            Vec::new(),
            IoTopology {
                gpus: BTreeMap::new(),
                ports: cached.ports,
            },
        );
    }
    let lock = (!boot_id.is_empty())
        .then(|| open_cache_lock_in(dir, uid))
        .flatten();
    if !boot_id.is_empty()
        && let Some(cached) = read_cache_in(dir, uid)
        && cached.matches_topology(&boot_id, &affinity)
    {
        return (
            cached.topology,
            Vec::new(),
            Vec::new(),
            IoTopology {
                gpus: BTreeMap::new(),
                ports: cached.ports,
            },
        );
    }
    let topo = topology(Path::new("/sys"), &affinity);
    let ports = rdma::ports(Path::new("/sys"), &topo);
    if !boot_id.is_empty() && lock.is_some() {
        let files = gpus();
        let caps = nvidia_caps_in(Path::new(NVIDIA_CAPS_DIR));
        let keep_existing = read_cache_in(dir, uid)
            .is_some_and(|c| c.matches_gpus(&boot_id, &affinity, &files, &caps));
        if !keep_existing {
            let entry = HardwareCache {
                version: HARDWARE_CACHE_VERSION,
                boot_id,
                affinity,
                gpu_files: files,
                nvidia_caps: caps,
                topology: topo.clone(),
                ports: ports.clone(),
                gpus_probed: false,
                found_gpus: Vec::new(),
                slices: Vec::new(),
                io_topology: IoTopology {
                    gpus: BTreeMap::new(),
                    ports: ports.clone(),
                },
            };
            // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort per-boot hardware cache write; next startup falls back to live probe
            let _ = write_cache_in(dir, uid, &entry);
        }
    }
    (
        topo,
        Vec::new(),
        Vec::new(),
        IoTopology {
            gpus: BTreeMap::new(),
            ports,
        },
    )
}

/// Reads this machine's CPU topology, GPU descriptions, MIG slices, and I/O topology,
/// sharing one per-boot cache lookup and lock across concurrent node daemons.
pub(crate) fn own_hardware(
    program: Option<&str>,
) -> (Topology, Vec<FoundGpu>, Vec<Slice>, IoTopology) {
    if program.is_some() {
        let topo = own_topology();
        let (found, slices, io_topology) = found_gpus(&topo, program);
        return (topo, found, slices, io_topology);
    }
    let boot_id = current_boot_id();
    let affinity = purr_sys::process::affinity();
    let files = gpus();
    let caps = nvidia_caps_in(Path::new(NVIDIA_CAPS_DIR));
    let uid = rustix::process::geteuid().as_raw();
    let dir = Path::new(CACHE_DIR);
    if !boot_id.is_empty()
        && let Some(cached) = read_cache_in(dir, uid)
        && cached.matches_gpus(&boot_id, &affinity, &files, &caps)
    {
        return (
            cached.topology,
            cached.found_gpus,
            cached.slices,
            cached.io_topology,
        );
    }
    let lock = (!boot_id.is_empty())
        .then(|| open_cache_lock_in(dir, uid))
        .flatten();
    if !boot_id.is_empty()
        && let Some(cached) = read_cache_in(dir, uid)
        && cached.matches_gpus(&boot_id, &affinity, &files, &caps)
    {
        return (
            cached.topology,
            cached.found_gpus,
            cached.slices,
            cached.io_topology,
        );
    }
    let topo = if !boot_id.is_empty()
        && let Some(cached) = read_cache_in(dir, uid)
        && cached.matches_topology(&boot_id, &affinity)
    {
        cached.topology
    } else {
        topology(Path::new("/sys"), &affinity)
    };
    let described = if files.is_empty() {
        Vec::new()
    } else {
        meter::describe(None, DESCRIBE)
    };
    let probe_ok = files.is_empty() || !described.is_empty();
    let (found, slices, io_topology) = found_in(Path::new("/sys"), &files, &described, &topo);
    if !boot_id.is_empty() && lock.is_some() {
        let entry = HardwareCache {
            version: HARDWARE_CACHE_VERSION,
            boot_id,
            affinity,
            gpu_files: files,
            nvidia_caps: caps,
            topology: topo.clone(),
            ports: io_topology.ports.clone(),
            gpus_probed: probe_ok,
            found_gpus: found.clone(),
            slices: slices.clone(),
            io_topology: io_topology.clone(),
        };
        // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort per-boot hardware cache write; next startup falls back to live probe
        let _ = write_cache_in(dir, uid, &entry);
    }
    (topo, found, slices, io_topology)
}

/// The lines of `gres.conf` for these slices, as `slurmd -G` prints them.
fn gres_lines(gpus: &[FoundGpu], slices: &[Slice]) -> String {
    let line = |slice: &Slice| {
        let gpu = gpus.iter().find(|g| Path::new(&g.file) == slice.file)?;
        let files = [&slice.card, &slice.instance, &slice.file].map(|f| f.display().to_string());
        let files = files.join(",");
        let model = if gpu.model.is_empty() {
            String::new()
        } else {
            format!(" Type={}", gpu.model)
        };
        Some(format!("Name=gpu{model} MultipleFiles={files}\n"))
    };
    slices.iter().filter_map(line).collect()
}

/// The lines of `gres.conf` for the slices of this machine's divided GPUs; empty without any.
#[must_use]
pub fn slice_lines() -> String {
    let (gpus, slices, _) = found_gpus(&own_topology(), None);
    gres_lines(&gpus, &slices)
}

/// The name of the processors, from the text of `/proc/cpuinfo`. Where it has none, as on
/// most ARM machines, the numbers that identify their design.
fn cpu_model(cpuinfo: &str) -> Option<String> {
    let value = |key: &str| {
        let lines = cpuinfo.lines().filter_map(|l| l.split_once(':'));
        let mut found = lines.filter(|(k, v)| k.trim() == key && !v.trim().is_empty());
        found.next().map(|(_, v)| v.trim().to_owned())
    };
    // x86 and old ARM, MIPS, POWER and RISC-V.
    let named = ["model name", "cpu model", "cpu", "uarch"];
    named.into_iter().find_map(value).or_else(|| {
        let implementer = value("CPU implementer")?;
        let part = value("CPU part")?;
        Some(format!("ARM implementer {implementer} part {part}"))
    })
}

/// The version of the kernel module that drives a GPU, if it says: the first of `gpus` that
/// does. NVIDIA's is the version of the whole driver; the modules of the kernel itself have
/// none.
pub(crate) fn gpu_driver(sys: &Path, gpus: &[FoundGpu]) -> String {
    let version = |gpu: &FoundGpu| {
        let name = Path::new(&gpu.file).file_name()?.to_str()?;
        let module = if name.starts_with("nvidia") {
            sys.join("module/nvidia")
        } else {
            sys.join("class/drm")
                .join(name)
                .join("device/driver/module")
        };
        text(&module.join("version")).filter(|v| !v.is_empty())
    };
    gpus.iter().find_map(version).unwrap_or_default()
}

/// A number of kB from `/proc/meminfo`, in MB.
pub(crate) fn meminfo(key: &str) -> u64 {
    let text = std::fs::read_to_string("/proc/meminfo").unwrap_or_default();
    text.lines()
        .find_map(|l| l.strip_prefix(key)?.strip_prefix(':'))
        .and_then(|v| v.split_whitespace().next()?.parse::<u64>().ok())
        .map_or(0, |kb| kb / 1024)
}

/// The memory limit of the cgroups this process is in, which binds a container.
fn cgroup_limit(mount: &Path, own: &str) -> Option<u64> {
    let path = own.lines().find_map(|l| l.strip_prefix("0::/"))?;
    Path::new(path)
        .ancestors()
        .filter_map(|p| text(&mount.join(p).join("memory.max"))?.parse::<u64>().ok())
        .min()
        .map(|bytes| bytes >> 20)
}

fn boot_time() -> Time {
    let stat = std::fs::read_to_string("/proc/stat").unwrap_or_default();
    let secs = stat.lines().find_map(|l| l.strip_prefix("btime "));
    Time::from_secs(secs.and_then(|s| s.trim().parse().ok()).unwrap_or(0))
}

/// Describes the machine for a node whose cores are `topology`.
pub(crate) fn describe(topology: &Topology) -> Hardware {
    let system = rustix::system::uname();
    let own = std::fs::read_to_string("/proc/self/cgroup").unwrap_or_default();
    let limit = cgroup_limit(Path::new("/sys/fs/cgroup"), &own);
    let total = meminfo("MemTotal");
    let tmp = rustix::fs::statvfs("/tmp").map_or(0, |s| (s.f_blocks * s.f_frsize) >> 20);
    Hardware {
        sockets: topology.sockets,
        cores_per_socket: topology.cores_per_socket,
        threads_per_core: topology.threads,
        mem_mb: limit.map_or(total, |l| l.min(total)),
        tmp_mb: tmp,
        caches: topology.caches.clone(),
        // A daemon fills these with `found_gpus`; commands must not start the meter.
        gpus: Vec::new(),
        os: system.release().to_string_lossy().into_owned(),
        arch: system.machine().to_string_lossy().into_owned(),
        cpu: cpu_model(&std::fs::read_to_string("/proc/cpuinfo").unwrap_or_default())
            .unwrap_or_else(|| system.machine().to_string_lossy().into_owned()),
        gpu_driver: String::new(),
        booted: boot_time(),
        boot_id: std::fs::read_to_string("/proc/sys/kernel/random/boot_id")
            .unwrap_or_default()
            .trim()
            .to_owned(),
        enforcement: purr_core::msg::Enforcement::default(),
        io_topology: std::sync::Arc::clone(&topology.io),
        device_drivers: BTreeMap::new(),
        socket_topology: topology.verified_packages,
    }
}

/// The topology of the CPUs this process may use.
pub(crate) fn own_topology() -> Topology {
    let boot_id = current_boot_id();
    let affinity = purr_sys::process::affinity();
    if !boot_id.is_empty() {
        let uid = rustix::process::geteuid().as_raw();
        if let Some(cached) = read_cache_in(Path::new(CACHE_DIR), uid)
            && cached.matches_topology(&boot_id, &affinity)
        {
            return cached.topology;
        }
    }
    topology(Path::new("/sys"), &affinity)
}

/// What this machine looks like. What can be enforced is only known to a running daemon.
#[must_use]
pub fn detect() -> Hardware {
    describe(&own_topology())
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod cache_tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    fn sample_cache(boot_id: &str, gpus_probed: bool) -> HardwareCache {
        HardwareCache {
            version: HARDWARE_CACHE_VERSION,
            boot_id: boot_id.to_owned(),
            affinity: vec![0, 1],
            gpu_files: vec![PathBuf::from("/dev/nvidia0")],
            nvidia_caps: vec![("nvidia-cap1".to_owned(), 10, 20)],
            topology: Topology {
                sockets: 1,
                cores_per_socket: 2,
                threads: 1,
                cores: vec![vec![0], vec![1]],
                verified_packages: true,
                ..Topology::default()
            },
            ports: Vec::new(),
            gpus_probed,
            found_gpus: vec![FoundGpu {
                file: "/dev/nvidia0".to_owned(),
                model: "RTX".to_owned(),
                mem_mb: 24_576,
                ..FoundGpu::default()
            }],
            slices: Vec::new(),
            io_topology: IoTopology::default(),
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
        let entry = sample_cache("boot-1", true);
        write_cache_in(dir.path(), uid, &entry).unwrap();
        let path = cache_path(dir.path(), uid);
        let meta = std::fs::symlink_metadata(&path).unwrap();
        assert!(meta.file_type().is_file());
        assert_eq!(meta.mode() & 0o077, 0);
        let loaded = read_cache_in(dir.path(), uid).unwrap();
        assert_eq!(loaded, entry);
        assert!(loaded.matches_gpus(
            "boot-1",
            &[0, 1],
            &[PathBuf::from("/dev/nvidia0")],
            &[("nvidia-cap1".to_owned(), 10, 20)]
        ));
        assert!(!loaded.matches_gpus(
            "boot-2",
            &[0, 1],
            &[PathBuf::from("/dev/nvidia0")],
            &[("nvidia-cap1".to_owned(), 10, 20)]
        ));
        assert!(!loaded.matches_gpus(
            "boot-1",
            &[0],
            &[PathBuf::from("/dev/nvidia0")],
            &[("nvidia-cap1".to_owned(), 10, 20)]
        ));
        assert!(!loaded.matches_gpus(
            "boot-1",
            &[0, 1],
            &[PathBuf::from("/dev/nvidia0"), PathBuf::from("/dev/nvidia1")],
            &[("nvidia-cap1".to_owned(), 10, 20)]
        ));
        assert!(!loaded.matches_gpus(
            "boot-1",
            &[0, 1],
            &[PathBuf::from("/dev/nvidia0")],
            &[("nvidia-cap1".to_owned(), 10, 21)]
        ));
        let topo_only = sample_cache("boot-1", false);
        assert!(topo_only.matches_topology("boot-1", &[0, 1]));
        assert!(!topo_only.matches_gpus(
            "boot-1",
            &[0, 1],
            &[PathBuf::from("/dev/nvidia0")],
            &[("nvidia-cap1".to_owned(), 10, 20)]
        ));
    }

    #[test]
    fn cache_rejects_symlink_and_group_or_world_readable_files() {
        let dir = tempfile::tempdir().unwrap();
        let uid = rustix::process::geteuid().as_raw();
        let entry = sample_cache("boot-1", true);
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
    fn nvidia_caps_fingerprint_changes_when_files_change() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(nvidia_caps_in(dir.path()), []);
        let cap1 = dir.path().join("nvidia-cap1");
        let cap2 = dir.path().join("nvidia-cap2");
        std::fs::write(&cap1, b"").unwrap();
        let first = nvidia_caps_in(dir.path());
        assert_eq!(first.len(), 1);
        std::fs::write(&cap2, b"").unwrap();
        let second = nvidia_caps_in(dir.path());
        assert_eq!(second.len(), 2);
        assert_ne!(first, second);
    }
}
