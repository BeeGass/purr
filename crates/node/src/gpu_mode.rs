//! Site-managed GPU leases. Only an existing broker can authorize MPS.
//! This module never creates devices, starts a driver or changes clock policy.

use std::collections::BTreeSet;
use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::{Duration, Instant};

use purr_core::gpu_mode::{Backend, Mps, Pool, Rule};
use purr_core::ids::Run;
use rustix::net::{AddressFamily, SocketAddrUnix, SocketFlags, SocketType, socket_with};

use crate::env::Env;
use crate::gpu::numbers;
use crate::proto::Order;

const WAIT: Duration = Duration::from_millis(350);
const EVERY: Duration = Duration::from_millis(500);

fn bad(why: &str) -> io::Error {
    io::Error::other(why)
}

/// A local, administrator-owned endpoint. Do not block on a full listen queue.
fn channel(path: &Path) -> io::Result<UnixStream> {
    for part in path.ancestors() {
        let meta = fs::symlink_metadata(part)?;
        let socket = part == path;
        if meta.uid() != 0
            || (socket && !meta.file_type().is_socket())
            || (!socket && !meta.is_dir())
            || meta.mode() & 0o022 != 0 && (socket || meta.mode() & 0o1000 == 0)
        {
            return Err(bad("untrusted MPS broker endpoint"));
        }
    }
    let fd = socket_with(
        AddressFamily::UNIX,
        SocketType::STREAM,
        SocketFlags::NONBLOCK | SocketFlags::CLOEXEC,
        None,
    )?;
    rustix::net::connect(&fd, &SocketAddrUnix::new(path)?)?;
    let socket = UnixStream::from(fd);
    if !rustix::net::sockopt::socket_peercred(&socket)?
        .uid
        .is_root()
    {
        return Err(bad("MPS broker is not root"));
    }
    socket.set_nonblocking(false)?;
    socket.set_write_timeout(Some(WAIT))?;
    Ok(socket)
}

/// A new challenge for every attestation. Never accept buffered or late replies.
fn attest(socket: &mut UnixStream, request: &str) -> io::Result<[u64; 6]> {
    let mut bytes = [0; 16];
    purr_sys::os::random(&mut bytes)?;
    let challenge = format!("{:032x}", u128::from_le_bytes(bytes));
    let end = Instant::now() + WAIT;
    writeln!(socket, "purr-mps-v1 {challenge} {request}")?;
    let mut response = [0u8; 224];
    let mut n = 0;
    loop {
        let remaining = end.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(bad("MPS broker timed out"));
        }
        socket.set_read_timeout(Some(remaining))?;
        let count = socket.read(&mut response[n..])?;
        if count == 0 {
            return Err(bad("MPS lease connection lost"));
        }
        n += count;
        if response[..n].contains(&b'\n') {
            break;
        }
        if n == response.len() {
            return Err(bad("oversized MPS answer"));
        }
    }
    let line = std::str::from_utf8(&response[..n])
        .ok()
        .and_then(|s| s.strip_suffix('\n'))
        .filter(|s| !s.contains('\n'))
        .ok_or_else(|| bad("invalid MPS answer"))?;
    let mut words = line.split(' ');
    if Instant::now() >= end
        || words.next() != Some("enforced")
        || words.next() != Some(challenge.as_str())
    {
        return Err(bad("MPS admission or renewal was not attested"));
    }
    let mut values = [0; 6];
    for v in &mut values {
        *v = words
            .next()
            .and_then(|w| w.parse().ok())
            .ok_or_else(|| bad("invalid MPS counters"))?;
    }
    if words.next().is_some() {
        return Err(bad("extra MPS fields"));
    }
    Ok(values)
}

/// One descriptor per attempt. The broker must fence a disconnected or
/// expired session independently, including on loss of the shepherd itself.
pub(crate) struct Lease {
    stream: UnixStream,
    percent: u8,
    memory: u64,
    pipe: String,
    next: Instant,
}

impl Lease {
    fn acquire(m: &Mps, run: Run, device: (u32, u32), group: &Path) -> io::Result<Self> {
        let (major, minor) = device;
        let cgroup = fs::metadata(group)?.ino();
        let mut stream = channel(Path::new(&m.broker))?;
        let request = format!(
            "open {} {} {} {major} {minor} {} {} {} {cgroup}",
            run.job.0, run.attempt, m.uid, m.percent, m.memory_mb, m.max_busy
        );
        let [age, busy, free, reserved, percent, memory] = attest(&mut stream, &request)?;
        if !m.admits(age, busy, free, reserved)
            || percent != u64::from(m.percent)
            || memory != m.memory_mb
        {
            return Err(bad(
                "MPS headroom, ownership or provisioned limits do not match",
            ));
        }
        let pipe = format!("{}/{major}-{minor}", m.pipes);
        for part in Path::new(&pipe).ancestors() {
            let meta = fs::symlink_metadata(part)?;
            if !meta.is_dir()
                || meta.uid() != 0 && !(part == Path::new(&pipe) && meta.uid() == m.uid)
                || meta.mode() & 0o022 != 0 && meta.mode() & 0o1000 == 0
            {
                return Err(bad("untrusted MPS pipe directory"));
            }
        }
        Ok(Self {
            stream,
            percent: m.percent,
            memory: m.memory_mb,
            pipe,
            next: Instant::now() + EVERY,
        })
    }

    pub(crate) const fn due(&self) -> Instant {
        self.next
    }

    /// The running job can itself consume its budget. Only new admissions
    /// are compared with free headroom. Its own hard limits must stay active.
    pub(crate) fn check(&mut self, force: bool) -> io::Result<()> {
        if !force && Instant::now() < self.next {
            return Ok(());
        }
        if Instant::now() >= self.next + EVERY {
            return Err(bad("MPS lease expired"));
        }
        let [age, busy, _, reserved, percent, memory] = attest(&mut self.stream, "renew")?;
        if age > 1000
            || busy > 100
            || reserved > 100
            || reserved < percent
            || percent != u64::from(self.percent)
            || memory != self.memory
        {
            return Err(bad(
                "MPS enforcement was withdrawn or its measurements expired",
            ));
        }
        self.next = Instant::now() + EVERY;
        Ok(())
    }

    pub(crate) fn environment(&self, env: &mut Env, visible: bool) {
        env.unset("CUDA_MPS_LOG_DIRECTORY");
        env.unset("CUDA_MPS_PINNED_DEVICE_MEM_LIMIT");
        if !visible {
            env.set("CUDA_VISIBLE_DEVICES", "");
            env.unset("CUDA_MPS_PIPE_DIRECTORY");
            env.unset("CUDA_MPS_ACTIVE_THREAD_PERCENTAGE");
            return;
        }
        // The site server exposes the selected device. Numbering its
        // clients a second time can select the wrong local ordinal.
        env.unset("CUDA_VISIBLE_DEVICES");
        env.set(
            "CUDA_MPS_ACTIVE_THREAD_PERCENTAGE",
            self.percent.to_string(),
        );
        env.set("CUDA_MPS_PIPE_DIRECTORY", &self.pipe);
    }
}

/// Stable restart marker of the site rule. Never share a node with work
/// admitted under another policy generation or an unfenced legacy run.
pub(crate) fn stamp(pool: Option<&Pool>) -> Option<String> {
    use std::fmt::Write as _;
    let pool = pool?;
    let encoded = postcard::to_stdvec(&(&pool.class, &pool.backend)).ok()?;
    let mut stamp = String::new();
    for byte in encoded {
        let _ = write!(stamp, "{byte:02x}");
    }
    Some(stamp)
}

fn inventory(order: &Order, pool: &Pool) -> io::Result<()> {
    let devices = &order.launch.info.peers[order.launch.rank as usize].devices;
    let mut paths = BTreeSet::new();
    let mut instances = BTreeSet::new();
    let mut identities = BTreeSet::new();
    let mut controls = BTreeSet::new();
    let mut uuids = BTreeSet::new();
    for d in devices.iter().filter(|d| d.kind == "gpu") {
        let path = Path::new(
            d.file
                .as_deref()
                .ok_or_else(|| bad("explicit GPU files required"))?,
        );
        let identity = numbers(path).ok_or_else(|| bad("GPU file is not a character device"))?;
        if !paths.insert(path)
            || !identities.insert(identity)
            || !order.gpus.iter().any(|p| p == path)
        {
            return Err(bad("unrecognized or aliased GPU inventory"));
        }
        match &pool.backend {
            Backend::Mps(_) => {
                let numbered = path
                    .to_str()
                    .and_then(|p| p.strip_prefix("/dev/nvidia"))
                    .and_then(|s| s.parse::<u32>().ok());
                if numbered.is_none()
                    || !order.slices.is_empty()
                    || d.units != 100
                    || d.shared_as.as_deref() != Some("mps")
                {
                    return Err(bad(
                        "expected whole NVIDIA devices with 100 managed MPS units",
                    ));
                }
            }
            Backend::Mig => {
                let s = order
                    .slices
                    .iter()
                    .find(|s| s.file == path)
                    .ok_or_else(|| bad("missing MIG compute instance"))?;
                let instance =
                    numbers(&s.instance).ok_or_else(|| bad("MIG instance is unavailable"))?;
                let card = numbers(&s.card).ok_or_else(|| bad("MIG card is unavailable"))?;
                if d.units != 1
                    || d.shared_as.is_some()
                    || !instances.insert(instance)
                    || !uuids.insert(&s.uuid)
                    || !s.uuid.starts_with("MIG-")
                    || s.uuid.len() < 5
                    || s.uuid.len() > 128
                    || s.uuid
                        .bytes()
                        .any(|b| !b.is_ascii_alphanumeric() && !matches!(b, b'-' | b'/' | b'_'))
                {
                    return Err(bad(
                        "MIG needs a distinct GPU instance and UUID per allocation device",
                    ));
                }
                controls.insert(card);
            }
        }
    }
    if paths.len() != order.gpus.len()
        || !identities.is_disjoint(&controls)
        || !instances.is_disjoint(&controls)
        || !identities.is_disjoint(&instances)
        || matches!(pool.backend, Backend::Mig) && paths.len() != order.slices.len()
    {
        return Err(bad("incomplete or overlapping managed GPU inventory"));
    }
    Ok(())
}

/// Validate the actual launch against the receiving node's active policy.
/// The controller is never the only enforcement point.
pub(crate) fn begin(order: &Order, group: Option<&Path>, root: bool) -> io::Result<Option<Lease>> {
    let info = &order.launch.info;
    let spec = &info.spec;
    let pools = &order.params.gpu_pools;
    let rank = order.launch.rank as usize;
    let alloc = info
        .alloc
        .nodes
        .get(rank)
        .ok_or_else(|| bad("no allocation rank"))?;
    let peer = info.peers.get(rank).ok_or_else(|| bad("no peer"))?;
    let assigned = pools
        .iter()
        .find(|(_, p)| p.nodes.contains(&peer.name))
        .map(|(name, _)| name);
    if assigned != pools.get_key_value(&info.partition).map(|(name, _)| name) {
        return Err(bad(
            "GPU policy does not match this node's dedicated partition",
        ));
    }
    let Some(pool) = pools.get(&info.partition) else {
        if spec.res.gpu_consent().is_some() {
            return Err(bad("GPU packing policy is unavailable"));
        }
        if !pools.is_empty() {
            Rule::Whole.check(&spec.res).map_err(io::Error::other)?;
            for held in &alloc.devices {
                let d = peer
                    .devices
                    .get(usize::from(held.device))
                    .ok_or_else(|| bad("unknown whole GPU"))?;
                if d.kind == "gpu"
                    && (!order.slices.is_empty()
                        || held.units != d.units.max(1)
                        || d.shared_as.as_deref() == Some("mps")
                        || info
                            .gres_names
                            .get(held.kind.idx())
                            .is_none_or(|k| k != "gpu"))
                {
                    return Err(bad("unmanaged jobs require a complete physical GPU"));
                }
            }
            if spec.res.gres.iter().any(|g| g.kind == "gpu" && g.count > 0)
                && info.alloc.nodes.len() > 1
                && (!spec.res.exclusive
                    || info.alloc.guest
                    || !order.slices.is_empty()
                    || info.sharing.lend
                    || info.sharing.spare
                    || !root
                    || group.is_none()
                    || !order.params.constrain_devices
                    || peer
                        .devices
                        .iter()
                        .enumerate()
                        .filter(|(_, d)| d.kind == "gpu")
                        .any(|(i, _)| !alloc.devices.iter().any(|h| usize::from(h.device) == i)))
            {
                return Err(bad(
                    "distributed GPU work requires an exclusive whole-node grant",
                ));
            }
        }
        return Ok(None);
    };
    let group = group
        .filter(|_| root && order.params.constrain_devices)
        .ok_or_else(|| bad("managed GPUs require a privileged device cgroup"))?;
    Rule::Packed(Box::new(pool.clone()))
        .check(&spec.res)
        .map_err(io::Error::other)?;
    let consent = spec
        .res
        .gpu_consent()
        .ok_or_else(|| bad("missing GPU consent"))?;
    if consent.uid != spec.cred.uid
        || info.alloc.nodes.len() != 1
        || info.peers.len() != 1
        || info.alloc.guest
        || info.sharing.spare
        || info.sharing.lend
        || rank != 0
    {
        return Err(bad("managed GPU owner or allocation shape does not match"));
    }
    let [held] = alloc.devices.as_slice() else {
        return Err(bad("expected exactly one managed GPU"));
    };
    let device = peer
        .devices
        .get(usize::from(held.device))
        .ok_or_else(|| bad("unknown managed GPU"))?;
    if device.kind != "gpu"
        || info
            .gres_names
            .get(held.kind.idx())
            .is_none_or(|k| k != "gpu")
        || spec.res.gres[0]
            .model
            .as_ref()
            .is_some_and(|model| device.model.as_ref() != Some(model))
    {
        return Err(bad("wrong managed device identity"));
    }
    inventory(order, pool)?;
    match &pool.backend {
        Backend::Mig if held.units == 1 => Ok(None),
        Backend::Mps(m) if held.units == u32::from(m.percent) => {
            let file = device
                .file
                .as_deref()
                .and_then(|s| numbers(Path::new(s)))
                .ok_or_else(|| bad("missing MPS device"))?;
            Lease::acquire(m, info.run, file, group).map(Some)
        }
        Backend::Mig | Backend::Mps(_) => Err(bad("wrong number of managed device units")),
    }
}
