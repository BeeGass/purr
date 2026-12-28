//! An exclusive node and a durable, host-bound obligation to clean it.
//! No user task starts before verified clearance. A failed exit readback
//! keeps the intent even after the ordinary run directory is collected.
mod site;

use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use purr_core::cluster::NodeParams;
use purr_core::gpu_scrub::Policy;
use purr_core::ids::Run;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::proto::Order;
use crate::spool;

const BINDING: &str = "gpu-scrub-binding-v1";
const INTENT: &str = "gpu-scrub-intent-v1";
const RECEIPT: &str = "gpu-scrub-receipt-v1";
const LOCK: &str = "gpu-scrub-lock";
const WITNESS: &str = "gpu-scrub-owner-v1";
pub(crate) const MARKER: &str = "gpu-scrub-managed";
pub(crate) const FAILED: &str = "gpu-scrub-failed";

/// Only a supervisor that failed admission before the sole allocation
/// node started work can attest that retry cannot duplicate execution.
pub(crate) fn admission_failure(run: Run) -> String {
    format!("admission {} {}", run.job, run.attempt)
}

pub(crate) fn never_started(job: &Path, run: Run) -> bool {
    fs::read(job.join(FAILED)).is_ok_and(|bytes| bytes == admission_failure(run).as_bytes())
}

fn error(why: &str) -> io::Error {
    io::Error::other(format!("GPU clearance: {why}"))
}

fn hostname() -> io::Result<String> {
    rustix::system::uname()
        .nodename()
        .to_str()
        .map(str::to_owned)
        .map_err(io::Error::other)
}

fn machine() -> io::Result<String> {
    let id = fs::read_to_string("/etc/machine-id")?;
    let id = id.trim();
    if id.len() != 32 || !id.bytes().all(|n| n.is_ascii_hexdigit()) || id.bytes().all(|n| n == b'0')
    {
        return Err(error("unknown physical host"));
    }
    Ok(id.into())
}

fn boot() -> io::Result<String> {
    let id = fs::read_to_string("/proc/sys/kernel/random/boot_id")?;
    if id.trim().len() != 36 {
        return Err(error("unknown boot identity"));
    }
    Ok(id)
}

fn nonce() -> io::Result<u128> {
    let mut bytes = [0u8; 16];
    purr_sys::os::random(&mut bytes)?;
    Ok(u128::from_le_bytes(bytes))
}

fn guard(dir: &Path) -> io::Result<()> {
    if !rustix::process::geteuid().is_root() || !dir.is_absolute() {
        return Err(error("requires a trusted root-owned local spool"));
    }
    for part in dir.ancestors() {
        let meta = fs::symlink_metadata(part)?;
        if !meta.is_dir() || meta.uid() != 0 || meta.mode() & 0o022 != 0 {
            return Err(error("untrusted component of cleanup spool path"));
        }
    }
    Ok(())
}

fn lock(dir: &Path, name: &str) -> io::Result<File> {
    guard(dir)?;
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(dir.join(name))?;
    let stat = file.metadata()?;
    if !stat.is_file() || stat.uid() != 0 || stat.mode() & 0o077 != 0 || stat.nlink() != 1 {
        return Err(error("untrusted cleanup lock"));
    }
    file.try_lock()
        .map_err(|_| error("earlier owner or driver still active"))?;
    Ok(file)
}

fn load<T: DeserializeOwned>(dir: &Path, name: &str) -> io::Result<Option<T>> {
    let path = dir.join(name);
    let meta = match fs::symlink_metadata(&path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        other => other?,
    };
    guard(dir)?;
    if !meta.is_file()
        || meta.uid() != 0
        || meta.mode() & 0o077 != 0
        || meta.nlink() != 1
        || meta.len() > 1 << 20
    {
        return Err(error("invalid cleanup record"));
    }
    let bytes = fs::read(path)?;
    let (digest, payload) = bytes
        .split_at_checked(32)
        .ok_or_else(|| error("truncated cleanup record"))?;
    if Sha256::digest(payload).as_slice() != digest {
        return Err(error("damaged cleanup record"));
    }
    let (value, rest) =
        postcard::take_from_bytes(payload).map_err(|_| error("damaged cleanup record"))?;
    if !rest.is_empty() {
        return Err(error("trailing cleanup data"));
    }
    Ok(Some(value))
}

fn persist<T: Serialize>(dir: &Path, name: &str, value: &T) -> io::Result<()> {
    let path = dir.join(name);
    let payload = postcard::to_stdvec(value).map_err(io::Error::other)?;
    let mut bytes = Sha256::digest(&payload).to_vec();
    bytes.extend_from_slice(&payload);
    spool::write(&path, &bytes)?;
    File::open(path)?.sync_all()?;
    File::open(dir)?.sync_all()
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Device {
    file: String,
    number: (u32, u32),
    uuid: String,
    capacity: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Binding {
    node: String,
    machine: String,
    policy: Policy,
    devices: Vec<Device>,
}

impl Binding {
    fn validate(&self, name: &str) -> io::Result<()> {
        if self.node != name
            || !purr_core::equipment::name(name)
            || self.machine != machine()?
            || self.policy.host != hostname()?
            || !self.policy.valid()
            || self.devices.len() != self.policy.files.len()
        {
            return Err(error("node or enrolled host identity changed"));
        }
        let mut uuids = BTreeSet::new();
        let mut numbers = BTreeSet::new();
        for (file, d) in self.policy.files.iter().zip(&self.devices) {
            if file != &d.file
                || site::device(file)? != d.number
                || !numbers.insert(d.number)
                || !uuids.insert(&d.uuid)
                || !purr_core::equipment::name(&d.uuid)
                || d.capacity == 0
            {
                return Err(error("invalid or changed whole-device binding"));
            }
        }
        site::trusted(&self.policy)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
enum Phase {
    Preparing,
    Live,
    Cleaning,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Intent {
    binding: Binding,
    run: Run,
    uid: u32,
    generation: u128,
    boot: String,
    group: PathBuf,
    phase: Phase,
}

impl Intent {
    fn validate_owner(&self, dir: &Path) -> io::Result<()> {
        let name = self.group.file_name().and_then(|s| s.to_str());
        let plain = format!("job_{}", self.run.job);
        let full = format!("{plain}.{}", self.run.attempt);
        if !self.group.starts_with(crate::cgroup::MOUNT)
            || name.is_none_or(|n| n != plain && n != full)
            || matches!(self.uid, 0 | u32::MAX)
            || self.generation == 0
            || self.boot.trim().len() != 36
        {
            return Err(error("ambiguous cleanup owner or cgroup"));
        }
        let job = dir.join(spool::run_name(self.run));
        // The controller may already have acknowledged a failed report.
        // In that case its transient run directory has been collected,
        // but the durable host binding and global obligation must remain.
        if job.try_exists()? {
            let mut expected = self.clone();
            expected.phase = Phase::Preparing;
            let owner = crate::proto::Facts::read(&fs::read_to_string(job.join(spool::RECORD))?)
                .map(|f| f.owner);
            let watching =
                crate::proto::Watching::read(&fs::read_to_string(job.join(spool::SHEPHERD))?);
            if owner != Some(self.uid)
                || watching.group.as_ref() != Some(&self.group)
                || !job.join(MARKER).try_exists()?
                || load::<Intent>(&job, WITNESS)?.as_ref() != Some(&expected)
            {
                return Err(error("owner, generation or supervised cgroup changed"));
            }
        }
        Ok(())
    }

    fn empty(&self, recovery: bool) -> io::Result<()> {
        if self.boot != boot()? {
            return if recovery {
                Ok(())
            } else {
                Err(error("boot identity changed"))
            };
        }
        if recovery && !self.group.try_exists()? {
            return Ok(());
        }
        let events = fs::read_to_string(self.group.join("cgroup.events"))?;
        if !events.lines().any(|l| l == "populated 0") {
            return Err(error("previous owner still has live processes"));
        }
        Ok(())
    }
}

/// A missing binding is consistent only with a first enrollment. Use
/// the same check on takeover and while a running node accepts work.
fn binding(dir: &Path) -> io::Result<Option<Binding>> {
    let Some(binding) = load::<Binding>(dir, BINDING)? else {
        if dir.join(INTENT).try_exists()? || dir.join(RECEIPT).try_exists()? {
            return Err(error("missing GPU enrollment record"));
        }
        return Ok(None);
    };
    if spool::is_new(dir) {
        return Err(error("missing enrolled spool identity"));
    }
    Ok(Some(binding))
}

/// Enrollment persists across controller changes. An ordinary alias or
/// the removal of a policy must never open a still-enrolled device.
pub(crate) fn enrolled(dir: &Path, node: &str) -> io::Result<bool> {
    let Some(binding) = binding(dir)? else {
        return Ok(false);
    };
    binding.validate(node)?;
    Ok(true)
}

pub(crate) fn pending(dir: &Path) -> io::Result<Option<Run>> {
    let Some(intent) = load::<Intent>(dir, INTENT)? else {
        return Ok(None);
    };
    intent.validate_owner(dir)?;
    Ok(Some(intent.run))
}

/// Guard the node itself as well as the selected partition. A controller
/// may be replaced while an earlier supervisor still owns a transaction.
pub(crate) fn selected(
    dir: &Path,
    node: &str,
    partition: &str,
    params: &NodeParams,
    enrolled: bool,
) -> io::Result<bool> {
    if params.gpu_scrub.is_empty() && !enrolled {
        return Ok(false);
    }
    let host = hostname()?;
    let Some(policy) = params.gpu_scrub.get(node) else {
        if enrolled
            || params
                .gpu_scrub
                .values()
                .any(|p| p.partition == partition || p.host.eq_ignore_ascii_case(&host))
        {
            return Err(error("unprotected alias for a guarded GPU node"));
        }
        return Ok(false);
    };
    guard(dir)?;
    if !policy.valid()
        || policy.partition != partition
        || policy.host != host
        || !params.constrain_devices
    {
        return Err(error("host, device isolation or partition mismatch"));
    }
    if let Some(binding) = binding(dir)? {
        binding.validate(node)?;
        if binding.policy != *policy {
            return Err(error("enrolled GPU policy changed"));
        }
    } else if enrolled {
        return Err(error("missing GPU enrollment record"));
    }
    if pending(dir)?.is_some() {
        return Err(error("an earlier clearance is incomplete"));
    }
    Ok(true)
}

pub(crate) struct Claim {
    dir: PathBuf,
    intent: Intent,
    _lock: File,
}

impl Claim {
    pub(crate) fn acquire(
        job: &Path,
        order: &Order,
        group: Option<&Path>,
    ) -> io::Result<Option<Self>> {
        let rank = order.launch.rank as usize;
        let info = &order.launch.info;
        let peer = &info.peers[rank];
        let Some(policy) = order.params.gpu_scrub.get(&peer.name) else {
            return Ok(None);
        };
        let dir = job.parent().ok_or_else(|| error("missing cleanup spool"))?;
        let lease = lock(dir, LOCK)?;
        let enrolled = binding(dir)?;
        let group = group.ok_or_else(|| error("device fencing requires a job cgroup"))?;
        if !selected(
            dir,
            &peer.name,
            &info.partition,
            &order.params,
            enrolled.is_some(),
        )? || !job.join(MARKER).try_exists()?
            || !order.slices.is_empty()
            || info.alloc.guest
            || info.spec.tenant.is_some()
            || info.spec.res.gpu_consent().is_some()
            || matches!(info.spec.cred.uid, 0 | u32::MAX)
            || order
                .params
                .hardware
                .iter()
                .any(|p| p.partition == info.partition)
        {
            return Err(error("unsupported isolated, privileged or shared context"));
        }
        let devices = site::inventory(policy, order)?;
        let mut intent = Intent {
            binding: Binding {
                policy: policy.clone(),
                node: peer.name.clone(),
                machine: machine()?,
                devices,
            },
            run: info.run,
            uid: info.spec.cred.uid,
            generation: nonce()?,
            boot: boot()?,
            group: group.to_owned(),
            phase: Phase::Preparing,
        };
        intent.empty(false)?;
        site::identify(dir, &mut intent)?;
        intent.binding.validate(&peer.name)?;
        if binding(dir)? != enrolled {
            return Err(error("GPU enrollment changed during inspection"));
        }
        match enrolled {
            Some(bound) if bound != intent.binding => {
                return Err(error("physical GPU inventory changed"));
            }
            Some(_) => {}
            None => persist(dir, BINDING, &intent.binding)?,
        }
        persist(job, WITNESS, &intent)?;
        persist(dir, INTENT, &intent)?;
        let mut claim = Self {
            dir: dir.to_owned(),
            intent,
            _lock: lease,
        };
        claim.clear("enter")?;
        claim.transition(Phase::Live)?;
        Ok(Some(claim))
    }

    fn check(&self) -> io::Result<()> {
        self.intent.validate_owner(&self.dir)?;
        if load::<Intent>(&self.dir, INTENT)?.as_ref() != Some(&self.intent)
            || load::<Binding>(&self.dir, BINDING)?.as_ref() != Some(&self.intent.binding)
        {
            return Err(error("owner or durable enrollment changed"));
        }
        self.intent.binding.validate(&self.intent.binding.node)
    }

    fn transition(&mut self, phase: Phase) -> io::Result<()> {
        self.check()?;
        self.intent.phase = phase;
        persist(&self.dir, INTENT, &self.intent)
    }

    fn clear(&self, phase: &str) -> io::Result<()> {
        self.check()?;
        for device in &self.intent.binding.devices {
            site::clear(&self.dir, &self.intent, device, phase)?;
        }
        self.check()
    }

    fn finish(mut self, recovery: bool) -> io::Result<()> {
        self.check()?;
        self.intent.empty(recovery)?;
        self.transition(Phase::Cleaning)?;
        self.clear(if recovery { "recover" } else { "leave" })?;
        self.intent.empty(recovery)?;
        persist(&self.dir, RECEIPT, &self.intent)?;
        fs::remove_file(self.dir.join(INTENT))?;
        File::open(self.dir)?.sync_all()
    }

    pub(crate) fn release(self) -> io::Result<()> {
        self.finish(false)
    }
}

pub(crate) fn recover(dir: &Path, node: &str, run: Run) -> io::Result<()> {
    let lease = lock(dir, LOCK)?;
    let intent: Intent = load(dir, INTENT)?.ok_or_else(|| error("lost pending cleanup"))?;
    intent.binding.validate(node)?;
    if intent.run != run {
        return Err(error("ambiguous cleanup owner or cgroup"));
    }
    Claim {
        dir: dir.to_owned(),
        intent,
        _lock: lease,
    }
    .finish(true)
}

pub(crate) fn confirmed(dir: &Path, job: &Path, run: Run, success: bool) -> io::Result<()> {
    if pending(dir)?.is_some() {
        return Err(error("unresolved clearance obligation"));
    }
    let Some(mut owner) = load::<Intent>(job, WITNESS)? else {
        return if success {
            Err(error("missing owner record"))
        } else {
            Ok(())
        };
    };
    if owner.phase != Phase::Preparing {
        return Err(error("invalid owner record"));
    }
    owner.phase = Phase::Cleaning;
    if owner.run != run || load::<Intent>(dir, RECEIPT)?.as_ref() != Some(&owner) {
        return Err(error("missing clearance receipt for the supervised owner"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use purr_core::ids::JobId;

    #[test]
    fn only_the_current_admission_can_certify_non_execution() {
        let dir = tempfile::tempdir().unwrap();
        let run = Run {
            job: JobId(4),
            attempt: 1,
        };
        let path = dir.path().join(FAILED);
        assert!(!never_started(dir.path(), run));
        for bytes in [
            "1",
            "cleanup",
            "admission 4 0",
            "admission 3 1",
            "admission 4 1 extra",
        ] {
            fs::write(&path, bytes).unwrap();
            assert!(!never_started(dir.path(), run));
        }
        fs::write(path, admission_failure(run)).unwrap();
        assert!(never_started(dir.path(), run));
    }
}
