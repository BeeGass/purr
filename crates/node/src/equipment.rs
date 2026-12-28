//! Exclusive hardware transactions. The shepherd holds the lock for the
//! lifetime of the job. Its replacement can restore an abandoned intent only
//! after establishing that no workload can still be using the device.

pub(crate) mod clearance;
pub mod cxl;
mod driver;
mod guard;
pub mod mig;
pub(crate) use driver::program;
#[cfg(test)]
mod tests;

use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use purr_core::equipment::{Caps, Profile};
use purr_core::ids::Run;
use purr_core::time::Time;
use serde::{Deserialize, Serialize};

use self::driver::{Device, Interface};
use crate::env::Env;
use crate::proto::Order;
use crate::spool;

const INTENT: &str = "hardware-intent-v1";
pub(crate) const MANAGED: &str = "hardware-managed";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
enum Phase {
    /// No user process could have started.
    Preparing,
    /// The shepherd may have started user work.
    Live(Option<PathBuf>),
    /// All job processes have been reaped.
    Empty,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Saved {
    run: Run,
    owner: String,
    profile: Profile,
    baseline: Device,
    phase: Phase,
    paths: (Option<PathBuf>, Option<PathBuf>),
    boot: String,
}

fn boot() -> io::Result<String> {
    fs::read_to_string("/proc/sys/kernel/random/boot_id")
}

fn lock(dir: &Path) -> io::Result<File> {
    let meta = fs::metadata(dir)?;
    let uid = rustix::process::geteuid().as_raw();
    if meta.uid() != uid || meta.mode() & 0o022 != 0 {
        return Err(io::Error::other(
            "hardware spool must belong to the daemon and exclude other writers",
        ));
    }
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(dir.join("hardware-lock"))?;
    file.try_lock().map_err(io::Error::other)?;
    Ok(file)
}

fn saved(dir: &Path) -> io::Result<Option<Saved>> {
    let path = dir.join(INTENT);
    if !path.try_exists()? {
        return Ok(None);
    }
    let saved: Saved =
        spool::load(&path).ok_or_else(|| io::Error::other("damaged hardware intent"))?;
    if !saved.profile.valid()
        || !purr_core::equipment::name(&saved.owner)
        || saved.baseline.owner != "-"
    {
        return Err(io::Error::other("invalid hardware intent"));
    }
    Ok(Some(saved))
}

pub(crate) fn pending(dir: &Path) -> io::Result<Option<Run>> {
    clearance::pending(dir)
}

fn unique() -> io::Result<String> {
    let mut bytes = [0; 16];
    if rustix::rand::getrandom(&mut bytes, rustix::rand::GetRandomFlags::empty())? != bytes.len() {
        return Err(io::Error::other("cannot identify hardware owner"));
    }
    Ok(format!("{:032x}", u128::from_le_bytes(bytes)))
}

pub(crate) struct Claim {
    dir: PathBuf,
    intent: Saved,
    device: Interface,
    current: Device,
    pub(crate) next: Option<Instant>,
}

impl Claim {
    fn persist(&self) -> io::Result<()> {
        let path = self.dir.join(INTENT);
        let bytes = postcard::to_stdvec(&self.intent).map_err(io::Error::other)?;
        spool::write(&path, &bytes)?;
        File::open(&path)?.sync_all()?;
        File::open(&self.dir)?.sync_all()
    }

    fn target(&self, now: Time) -> Device {
        let profile = &self.intent.profile;
        let mut next = self.intent.baseline.clone();
        if self.device.fenced() {
            next.owner.clone_from(&self.intent.owner);
        }
        (next.cpu, next.gpu) = profile.limits(now, next.cpu, next.gpu);
        if let Some((layout, _)) = &profile.layout {
            next.layout.clone_from(layout);
        }
        if let Some(mib) = profile.attach_mib {
            next.attached = mib;
        }
        next
    }

    fn reserve(dir: &Path, profile: &Profile, run: Run, sys: &Path) -> io::Result<Self> {
        if !profile.valid() {
            return Err(io::Error::other("invalid hardware policy"));
        }
        let device = Interface::open(profile, lock(dir)?, sys)?;
        clearance::admitted(dir, run)?;
        if saved(dir)?.is_some() {
            return Err(io::Error::other("earlier hardware owner still has a claim"));
        }
        let baseline = device.inspect()?;
        let peak = profile.peak.map_or(Caps::default(), |(_, caps)| caps);
        if baseline.owner != "-"
            || (profile.caps.cpu > 0 || peak.cpu > 0) && baseline.cpu == 0
            || (profile.caps.gpu > 0 || peak.gpu > 0) && baseline.gpu == 0
        {
            return Err(io::Error::other(
                "hardware is owned or lacks a requested power control",
            ));
        }
        let intent = Saved {
            run,
            owner: unique()?,
            profile: profile.clone(),
            baseline: baseline.clone(),
            paths: device.paths(),
            phase: Phase::Preparing,
            boot: boot()?,
        };
        let claim = Self {
            dir: dir.to_owned(),
            intent,
            device,
            current: baseline,
            next: None,
        };
        claim.persist()?;
        clearance::activate(dir, &claim.intent)?;
        Ok(claim)
    }

    /// Restore on every preparation error. A failed rollback leaves the
    /// durable intent in place to block even unprofiled launches.
    pub(crate) fn prepare(dir: &Path, order: &mut Order, now: Time) -> io::Result<Option<Self>> {
        let info = &order.launch.info;
        purr_core::equipment::check_grant(
            &order.params,
            &info.partition,
            info.spec.res.hardware_profile(),
            &info.alloc,
        )
        .map_err(io::Error::other)?;
        if purr_core::equipment::per_node(&info.alloc).is_some()
            && (!order.params.constrain_ram
                || !order.cgroups.as_ref().is_some_and(|c| c.memory)
                || order.params.allowed_ram_percent > 100.0)
        {
            return Err(io::Error::other(
                "memory pool grant requires an enforced cgroup limit",
            ));
        }
        let profile = purr_core::equipment::select(
            &order.params.hardware,
            &info.partition,
            info.spec.res.hardware_profile(),
        )
        .map_err(io::Error::other)?;
        let Some(profile) = profile else {
            return Ok(None);
        };
        if info.alloc.guest {
            return Err(io::Error::other("guests cannot reconfigure hardware"));
        }
        let spool = dir
            .parent()
            .ok_or_else(|| io::Error::other("no hardware spool"))?;
        let mut claim = Self::reserve(spool, profile, info.run, Path::new("/sys"))?;
        let apply = claim.retune(now).and_then(|()| claim.map_slices(order));
        if let Err(e) = apply {
            claim.restore()?;
            return Err(e);
        }
        Ok(Some(claim))
    }

    pub(crate) fn maps_slices(&self) -> bool {
        self.intent.profile.layout.is_some()
    }

    fn map_slices(&self, order: &mut Order) -> io::Result<()> {
        let Some((_, count)) = self.intent.profile.layout else {
            return Ok(());
        };
        let slices = self.device.slices(&self.intent.owner, count)?;
        let rank = order.launch.rank as usize;
        let info = &order.launch.info;
        let devices = info.peers[rank]
            .devices
            .iter()
            .enumerate()
            .filter(|(_, d)| d.kind == "gpu");
        let held = &info.alloc.nodes[rank].devices;
        if devices.clone().count() != slices.len()
            || !devices.zip(&slices).all(|((i, d), slice)| {
                d.file.as_deref().is_none_or(|f| Path::new(f) == slice.file)
                    && held
                        .iter()
                        .any(|h| usize::from(h.device) == i && h.units == d.units.max(1))
            })
        {
            return Err(io::Error::other(
                "the hardware layout differs from the assigned logical slots",
            ));
        }
        order.gpus = slices.iter().map(|s| s.file.clone()).collect();
        order.slices = slices;
        // Physical locality from the old layout cannot attest to new instances.
        order.topology.note_gpus(&[]);
        Ok(())
    }

    fn verify_owner(&self) -> io::Result<()> {
        if saved(&self.dir)?.as_ref() != Some(&self.intent)
            || !clearance::owns(&self.dir, &self.intent)?
        {
            return Err(io::Error::other("hardware owner record changed"));
        }
        Ok(())
    }

    fn transition(&mut self, phase: Phase) -> io::Result<()> {
        self.verify_owner()?;
        self.intent.phase = phase;
        self.persist()
    }

    pub(crate) fn live(&mut self, group: Option<PathBuf>) -> io::Result<()> {
        self.transition(Phase::Live(group))
    }

    pub(crate) fn retune(&mut self, now: Time) -> io::Result<()> {
        self.next = None;
        let target = self.target(now);
        if target != self.current {
            self.verify_owner()?;
            self.device.exchange(&self.current, &target)?;
            self.current = target;
        }
        if self.intent.profile.peak.is_some() {
            self.next = Some(Instant::now() + Duration::from_secs(1));
        }
        Ok(())
    }

    pub(crate) fn environment(&self, env: &mut Env) {
        env.set("PURR_HARDWARE_PROFILE", &self.intent.profile.name);
        env.set("PURR_HARDWARE_LAYOUT", &self.current.layout);
        env.set("PURR_ATTACHED_MIB", self.current.attached.to_string());
        env.set("PURR_CPU_LIMIT_UW", self.current.cpu.to_string());
        env.set("PURR_GPU_LIMIT_UW", self.current.gpu.to_string());
    }

    /// The caller has reaped the workload and completed the epilog.
    pub(crate) fn release(mut self) -> io::Result<()> {
        self.transition(Phase::Empty)?;
        self.restore()
    }

    fn restore(&self) -> io::Result<()> {
        if saved(&self.dir)?.as_ref() != Some(&self.intent) {
            return Err(io::Error::other("hardware owner record changed"));
        }
        let owned = clearance::owns(&self.dir, &self.intent)?;
        let now = self.device.inspect()?;
        let before = &self.intent.baseline;
        if now != *before {
            if !owned {
                return Err(io::Error::other(
                    "hardware changed outside the authorized transaction",
                ));
            }
            if self.device.fenced() {
                if now.owner != self.intent.owner {
                    return Err(io::Error::other("a different owner holds the hardware"));
                }
            } else {
                let peak = self.intent.profile.peak.map_or(0, |(w, _)| w.start);
                let off = self.intent.profile.peak.map_or(0, |(w, _)| w.end);
                let a = self.target(Time::from_secs(i64::from(peak) * 60));
                let b = self.target(Time::from_secs(i64::from(off) * 60));
                // Either constraint could have been the last successful write.
                if boot()? != self.intent.boot
                    || ![a.cpu, b.cpu, before.cpu].contains(&now.cpu)
                    || ![a.gpu, b.gpu, before.gpu].contains(&now.gpu)
                {
                    return Err(io::Error::other(
                        "cannot establish ownership of changed power limits",
                    ));
                }
            }
            self.device.exchange(&now, before)?;
        }
        clearance::restored(&self.dir, &self.intent)?;
        fs::remove_file(self.dir.join(INTENT))?;
        File::open(&self.dir)?.sync_all()
    }
}

/// A live shepherd owns its cleanup. Recovery is for its absence, and never
/// writes on behalf of another run or with unknown surviving processes.
pub(crate) fn recover(dir: &Path, run: Run) -> io::Result<()> {
    let Some(intent) = saved(dir)? else {
        let _guard = lock(dir)?;
        return clearance::withdraw(dir, run);
    };
    if intent.run != run {
        return Err(io::Error::other("a different attempt owns the hardware"));
    }
    if let Phase::Live(group) = &intent.phase
        && intent.boot == boot()?
    {
        let path = group.as_ref().ok_or_else(|| {
            io::Error::other("cannot prove cleanup of a lost job without a cgroup")
        })?;
        if path.try_exists()? {
            let events = fs::read_to_string(path.join("cgroup.events"))?;
            if !events.lines().any(|l| l == "populated 0") {
                return Err(io::Error::other("hardware owner still has processes"));
            }
        }
    }
    // A different attempt or a live workload is never a reason to contend
    // for its lock. Revalidate the durable owner under lock before any I/O.
    let lock = lock(dir)?;
    if saved(dir)?.as_ref() != Some(&intent) {
        return Err(io::Error::other("hardware owner changed during recovery"));
    }
    let device = Interface::open(&intent.profile, lock, Path::new("/sys"))?;
    if intent.paths != device.paths() {
        return Err(io::Error::other("power constraint paths changed"));
    }
    let current = intent.baseline.clone();
    Claim {
        intent,
        device,
        current,
        dir: dir.to_owned(),
        next: None,
    }
    .restore()
}
