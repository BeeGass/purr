//! The only destructive edits are to the last recorded member of a claim.
//! Unknown additions are never adopted, even at the requested placement.

use std::fs::File;
use std::io::{self, Read};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::{Device, Plan, Run, Slot, invalid, uuid};
use crate::spool;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Compute {
    pub id: u32,
    pub uuid: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Instance {
    pub id: u32,
    pub slot: Slot,
    pub size: u32,
    pub compute: Option<Compute>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Board {
    pub index: u32,
    pub minor: u32,
    pub instances: Vec<Instance>,
}

impl Board {
    pub(super) fn validate(&mut self) -> io::Result<()> {
        self.instances.sort_unstable_by_key(|i| i.id);
        let mut occupied = 0_u64;
        let mut names = std::collections::BTreeSet::new();
        if self.instances.len() > 64 || self.instances.windows(2).any(|w| w[0].id == w[1].id) {
            return Err(invalid("duplicate or excessive GPU instances"));
        }
        for row in &self.instances {
            if row.id == u32::MAX
                || row.slot.profile == u32::MAX
                || row.size == 0
                || row.slot.start >= 64
                || row.size > 64 - row.slot.start
            {
                return Err(invalid("invalid GPU placement"));
            }
            let mask = (u64::MAX >> (64 - row.size)) << row.slot.start;
            if occupied & mask != 0 {
                return Err(invalid("overlapping GPU placements"));
            }
            occupied |= mask;
            if let Some(ci) = &row.compute
                && (ci.id == u32::MAX || !uuid(&ci.uuid, "MIG-") || !names.insert(&ci.uuid))
            {
                return Err(invalid("duplicate or invalid MIG device identity"));
            }
        }
        Ok(())
    }

    fn baseline(&self, plan: &Plan) -> bool {
        self.instances.len() == plan.keep.len()
            && self.instances.iter().all(|gi| {
                gi.compute
                    .as_ref()
                    .is_some_and(|ci| plan.keep.contains(&ci.uuid))
            })
    }
}

pub(super) struct Created {
    pub gpu: u32,
    pub id: u32,
    pub ci: Option<u32>,
    pub success: bool,
}

pub(super) trait Hardware {
    fn inventory(&mut self) -> io::Result<Board>;
    fn create(&mut self, slot: Slot) -> io::Result<Created>;
    fn remove(&mut self, gpu: u32, compute: Option<u32>) -> io::Result<()>;
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Generation {
    pub owner: String,
    pub run: Run,
    pub boot: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
enum Phase {
    Building,
    Ready,
    RemovingCompute,
    RemovingGpu,
    Restoring,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Lease {
    generation: Generation,
    plan: Plan,
    initial: Board,
    created: Vec<Instance>,
    phase: Phase,
}

impl Lease {
    fn board(&self) -> io::Result<Board> {
        let mut expected = self.initial.clone();
        expected.instances.extend_from_slice(&self.created);
        expected.validate()?;
        Ok(expected)
    }

    fn advance_removal(&mut self) -> io::Result<()> {
        let bad = || invalid("unexpected MIG transition");
        let row = self.created.last_mut().ok_or_else(bad)?;
        match self.phase {
            Phase::RemovingCompute if row.compute.is_some() => row.compute = None,
            Phase::RemovingGpu if row.compute.is_none() => {
                self.created.pop();
            }
            Phase::Building
            | Phase::Ready
            | Phase::RemovingCompute
            | Phase::RemovingGpu
            | Phase::Restoring => return Err(bad()),
        }
        self.phase = Phase::Restoring;
        Ok(())
    }

    fn verify(&mut self, plan: &Plan, live: &Board) -> io::Result<()> {
        if self.plan != *plan
            || !self.initial.baseline(plan)
            || self.generation.boot != super::super::boot()?
            || self.created.len() > plan.slots.len()
            || self
                .created
                .iter()
                .zip(&plan.slots)
                .any(|(gi, slot)| gi.slot != *slot)
            || self.phase == Phase::Ready
                && (self.created.len() != plan.slots.len()
                    || self.created.iter().any(|gi| gi.compute.is_none()))
        {
            return Err(invalid("MIG claim, boot or profile changed"));
        }
        if self.board()? != *live {
            // A crash may follow a successful deletion but precede its
            // receipt. Only that one exact, previously authorized delta fits.
            self.advance_removal()?;
            if self.board()? != *live {
                return Err(invalid(
                    "MIG inventory changed outside the recorded operation",
                ));
            }
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Ledger {
    gpu: String,
    sequence: u64,
    last_owner: String,
    active: Option<Lease>,
}

pub(super) fn free() -> Device {
    Device {
        owner: "-".into(),
        cpu: 0,
        gpu: 0,
        layout: "-".into(),
        attached: 0,
    }
}

impl Ledger {
    fn device(&self) -> Device {
        let mut state = free();
        if let Some(lease) = &self.active {
            state.owner.clone_from(&lease.generation.owner);
            if lease.phase == Phase::Ready {
                state.layout.clone_from(&lease.plan.name);
            }
        }
        state
    }

    fn active(&mut self) -> io::Result<&mut Lease> {
        self.active
            .as_mut()
            .ok_or_else(|| invalid("MIG generation is no longer active"))
    }
}

pub(super) struct Manager<'a> {
    pub dir: &'a Path,
    pub plan: &'a Plan,
}

const RECORD: &str = "mig-owner-v1";
const LIMIT: u64 = 64 << 10;

impl Manager<'_> {
    fn save(&self, state: &Ledger) -> io::Result<()> {
        let path = self.dir.join(RECORD);
        let payload = postcard::to_stdvec(state).map_err(io::Error::other)?;
        let mut bytes = Sha256::digest(&payload).to_vec();
        bytes.extend_from_slice(&payload);
        if bytes.len() as u64 > LIMIT {
            return Err(invalid("MIG ownership record too large"));
        }
        spool::write(&path, &bytes)?;
        File::open(&path)?.sync_all()?;
        File::open(self.dir)?.sync_all()
    }

    fn load(&self) -> io::Result<Ledger> {
        let corrupt = || invalid("invalid MIG ownership ledger");
        let path = self.dir.join(RECORD);
        let file = match File::options()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)
        {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return Ok(Ledger {
                    gpu: self.plan.gpu.clone(),
                    sequence: 0,
                    last_owner: String::new(),
                    active: None,
                });
            }
            Err(e) => return Err(e),
        };
        let meta = file.metadata()?;
        if !meta.is_file()
            || meta.len() > LIMIT
            || meta.mode() & 0o077 != 0
            || meta.uid() != rustix::process::geteuid().as_raw()
        {
            return Err(corrupt());
        }
        let mut bytes = Vec::new();
        file.take(LIMIT + 1).read_to_end(&mut bytes)?;
        let (digest, payload) = bytes.split_first_chunk::<32>().ok_or_else(corrupt)?;
        if Sha256::digest(payload).as_slice() != digest {
            return Err(corrupt());
        }
        let (ledger, rest) = postcard::take_from_bytes::<Ledger>(payload).map_err(|_| corrupt())?;
        if !rest.is_empty()
            || ledger.gpu != self.plan.gpu
            || ledger.sequence == 0
            || ledger
                .active
                .as_ref()
                .is_some_and(|lease| lease.generation.owner != ledger.last_owner)
        {
            return Err(corrupt());
        }
        Ok(ledger)
    }

    fn observe(&self, driver: &mut impl Hardware) -> io::Result<(Ledger, Board)> {
        let mut ledger = self.load()?;
        let mut board = driver.inventory()?;
        board.validate()?;
        if let Some(active) = &mut ledger.active {
            active.verify(self.plan, &board)?;
        } else if !board.baseline(self.plan) {
            return Err(invalid("unowned instances on the selected MIG board"));
        }
        Ok((ledger, board))
    }

    pub(super) fn inspect(&self, driver: &mut impl Hardware) -> io::Result<Device> {
        self.observe(driver).map(|(ledger, _)| ledger.device())
    }

    pub(super) fn exchange(
        &self,
        driver: &mut impl Hardware,
        grant: &Generation,
        old: &Device,
        new: &Device,
    ) -> io::Result<()> {
        let (mut ledger, board) = self.observe(driver)?;
        if ledger.device() != *old || grant.boot != super::super::boot()? {
            return Err(invalid("stale MIG comparison or changed boot"));
        }
        if *old == free() {
            let target = Device {
                owner: grant.owner.clone(),
                layout: self.plan.name.clone(),
                ..free()
            };
            if *new != target || grant.owner == ledger.last_owner {
                return Err(invalid("wrong layout or retired MIG generation"));
            }
            ledger.sequence = ledger
                .sequence
                .checked_add(1)
                .ok_or_else(|| invalid("MIG generations exhausted"))?;
            ledger.last_owner.clone_from(&grant.owner);
            ledger.active = Some(Lease {
                generation: grant.clone(),
                plan: self.plan.clone(),
                initial: board,
                created: Vec::new(),
                phase: Phase::Building,
            });
            self.save(&ledger)?;
            self.acquire(driver, &mut ledger)?;
        } else {
            if *new != free() || ledger.active()?.generation != *grant {
                return Err(invalid("only this MIG generation may restore the board"));
            }
            self.restore(driver, &mut ledger)?;
        }
        if self.inspect(driver)? != *new {
            return Err(invalid("MIG final readback mismatch"));
        }
        Ok(())
    }

    fn acquire(&self, driver: &mut impl Hardware, ledger: &mut Ledger) -> io::Result<()> {
        for slot in &self.plan.slots {
            let before = ledger.active()?.board()?;
            if before
                .instances
                .iter()
                .any(|gi| (gi.slot.start..gi.slot.start + gi.size).contains(&slot.start))
            {
                return Err(invalid("MIG placement starts in an occupied interval"));
            }
            if driver.inventory()? != before {
                return Err(invalid("MIG board changed before creation"));
            }
            let receipt = driver.create(*slot)?;
            let mut after = driver.inventory()?;
            after.validate()?;
            let index = after
                .instances
                .iter()
                .position(|gi| gi.id == receipt.id && gi.slot == *slot)
                .ok_or_else(|| invalid("created GPU instance has no matching receipt"))?;
            let created = after.instances.remove(index);
            if receipt.gpu != before.index || created.compute.as_ref().map(|c| c.id) != receipt.ci {
                return Err(invalid(
                    "MIG creation receipt disagrees with instance identity",
                ));
            }
            if after != before {
                return Err(invalid("unrelated MIG instances changed during creation"));
            }
            let complete = receipt.success && created.compute.is_some();
            ledger.active()?.created.push(created);
            // Save a confirmed GI even when its default compute instance
            // failed. The caller can restore that precise partial prefix.
            self.save(ledger)?;
            if !complete {
                return Err(invalid("incomplete MIG creation"));
            }
        }
        ledger.active()?.phase = Phase::Ready;
        self.save(ledger)
    }

    fn restore(&self, driver: &mut impl Hardware, ledger: &mut Ledger) -> io::Result<()> {
        while let Some(row) = ledger.active()?.created.last().cloned() {
            let ci = row.compute.map(|c| c.id);
            ledger.active()?.phase = if ci.is_some() {
                Phase::RemovingCompute
            } else {
                Phase::RemovingGpu
            };
            self.save(ledger)?;
            if driver.inventory()? != ledger.active()?.board()? {
                return Err(invalid("MIG board changed before deletion"));
            }
            driver.remove(row.id, ci)?;
            ledger.active()?.advance_removal()?;
            if driver.inventory()? != ledger.active()?.board()? {
                return Err(invalid("MIG deletion readback mismatch"));
            }
            self.save(ledger)?;
        }
        if driver.inventory()? != ledger.active()?.initial {
            return Err(invalid("MIG baseline not restored"));
        }
        ledger.active = None;
        self.save(ledger)
    }

    pub(super) fn slices(
        &self,
        driver: &mut impl Hardware,
        grant: &Generation,
    ) -> io::Result<(u32, Vec<Instance>)> {
        let (mut ledger, board) = self.observe(driver)?;
        let active = ledger.active()?;
        if active.generation != *grant || active.phase != Phase::Ready {
            return Err(invalid("MIG layout is not held by this generation"));
        }
        Ok((board.minor, active.created.clone()))
    }
}
