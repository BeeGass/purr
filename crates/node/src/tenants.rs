//! The daemon's side of the GPUs: which runs hold them, what the meter says, what the guests
//! among them may do ([`crate::cards`] decides that), and what to tell whom. The meter runs
//! only while some run holds a GPU.

use std::collections::{BTreeMap, HashMap};
use std::os::fd::AsFd;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use purr_core::cluster::NodeParams;
use purr_core::ids::Run;
use purr_core::job::StepId;
use purr_core::msg::{GpuReport, GpuUse};
use purr_core::pairing::{Load, Observation};
use purr_net::poll::Poller;

use crate::cards::{Act, Card, Cards, Sample, Tenant, Use};
use crate::daemon::log;
use crate::meter::{Meter, MeterSample};
use crate::proto::{CardUse, Facts, ToShepherd, Watching};
use crate::{cgroup, procfs, spool};

mod accounting;

/// After this long without a measurement nothing is taken to be measured.
const SILENT: Duration = Duration::from_secs(5);
/// How often guests are judged while nothing is measured.
const BLIND: Duration = Duration::from_secs(1);
/// How long after a meter failed the next one is started.
const RESTART: Duration = Duration::from_secs(10);
/// How long an idle meter stays warm before being stopped.
const METER_IDLE_KEEPALIVE: Duration = Duration::from_secs(3);

/// What the daemon is to do about the GPUs.
#[derive(Debug, PartialEq)]
pub(crate) enum Word {
    /// For the shepherd of a run.
    Tell(Run, ToShepherd),
    /// For the controller.
    Report(GpuReport),
    /// Only measured data attributable to a live process of the run.
    Profiles(Vec<Observation>),
}

/// A run that holds GPUs.
#[derive(Debug)]
struct Holder {
    guest: bool,
    came: i64,
    /// Units it holds, by position of the GPU.
    units: Vec<(u16, u32)>,
    leaving: bool,
    /// Its run directory, where its shepherd says what its processes are.
    dir: PathBuf,
    watching: Watching,
    /// What its shepherd last said.
    totals: Option<GpuUse>,
}

// GUARDRAIL-ALLOW(DA-SECRET-DEBUG): owner=API-AUDIT reason=token is a u64 poller registration id, not a secret
#[derive(Debug)]
pub(crate) struct Tenants {
    /// Units that each device of the node is divided into, by position; zero for the others.
    units: Vec<u32>,
    files: BTreeMap<u16, PathBuf>,
    params: NodeParams,
    runs: BTreeMap<Run, Holder>,
    cards: Cards,
    meter: Option<Meter>,
    /// The token of the meter in the daemon's poller.
    token: u64,
    /// When the last measurement came, or the meter was started.
    heard: Instant,
    /// Not before this is a meter started again.
    again: Instant,
    judged: Instant,
    /// When `runs` last became empty while keeping the meter warm.
    idle_since: Option<Instant>,
    /// Last unambiguous reading of each cumulative whole-device counter.
    energy: BTreeMap<u16, accounting::Reading>,
    /// Last shared/shard baseline per device for conservation-bounded attribution.
    shared_energy: BTreeMap<u16, accounting::SharedBaseline>,
}

impl Tenants {
    pub(crate) fn new(token: u64) -> Self {
        let params = NodeParams::default();
        let now = Instant::now();
        Self {
            units: Vec::new(),
            files: BTreeMap::new(),
            cards: Cards::new(Vec::new(), &params),
            params,
            runs: BTreeMap::new(),
            meter: None,
            token,
            heard: now,
            again: now,
            judged: now,
            idle_since: None,
            energy: BTreeMap::new(),
            shared_energy: BTreeMap::new(),
        }
    }

    /// What the controller says about the node.
    pub(crate) fn set_params(&mut self, poller: &Poller, params: &NodeParams) {
        if params.gpu_meter != self.params.gpu_meter {
            self.stop(poller);
            self.again = Instant::now();
        }
        self.params = params.clone();
        self.cards.configure(&self.units, &self.params);
    }

    /// Notes a device of the node, as a launch or an earlier daemon's record names it.
    pub(crate) fn device(&mut self, position: u16, units: u32, file: &Path) {
        let at = usize::from(position);
        if at >= self.units.len() {
            self.units.resize(at + 1, 0);
        }
        if self.units[at] != units.max(1) {
            self.energy.remove(&position);
            self.shared_energy.remove(&position);
            self.units[at] = units.max(1);
            self.cards.configure(&self.units, &self.params);
        }
        if !file.as_os_str().is_empty() && self.files.get(&position).is_none_or(|f| f != file) {
            self.energy.remove(&position);
            self.shared_energy.remove(&position);
            self.files.insert(position, file.to_owned());
        }
    }

    /// A run that holds GPUs, newly started or found again.
    pub(crate) fn join(&mut self, run: Run, facts: &Facts, dir: &Path) {
        if facts.cards.is_empty() {
            return;
        }
        for card in &facts.cards {
            // The node inventory is restated at every launch, including
            // CPU-only work. Only a new holder changes this card's tenancy.
            self.energy.remove(&card.device);
            if let Some(base) = self.shared_energy.get_mut(&card.device) {
                base.eligible_runs.remove(&run);
            }
            self.device(card.device, card.of, &card.file);
        }
        self.idle_since = None;
        if self.runs.is_empty() {
            // The first measurement may take a moment.
            self.heard = Instant::now();
        }
        let units = facts.cards.iter().map(|c| (c.device, c.units)).collect();
        self.runs.insert(
            run,
            Holder {
                guest: facts.guest,
                came: facts.came,
                units,
                leaving: false,
                dir: dir.to_owned(),
                watching: Watching::default(),
                totals: None,
            },
        );
    }

    /// The run is ending.
    pub(crate) fn ending(&mut self, run: Run) {
        if let Some(holder) = self.runs.get_mut(&run) {
            holder.leaving = true;
        }
    }

    /// The run is over.
    pub(crate) fn gone(&mut self, run: Run) {
        if let Some(holder) = self.runs.remove(&run) {
            for (device, _) in holder.units {
                self.energy.remove(&device);
                self.shared_energy.remove(&device);
            }
        }
    }

    pub(crate) fn totals(&mut self, run: Run, totals: GpuUse) {
        if let Some(holder) = self.runs.get_mut(&run) {
            holder.totals = Some(totals);
        }
    }

    /// The next time something is due without the meter saying anything.
    pub(crate) fn deadline(&self) -> Option<Instant> {
        if self.runs.is_empty() {
            let meter = self.meter.as_ref()?;
            return Some(match self.idle_since {
                Some(since) => (since + METER_IDLE_KEEPALIVE).min(meter.deadline()),
                None => Instant::now(),
            });
        }
        let unmeasured = (self.heard + SILENT).max(self.judged + BLIND);
        let meter = match &self.meter {
            Some(meter) => meter.deadline(),
            None => self.again,
        };
        Some(unmeasured.min(meter))
    }

    /// Starts and ends the meter as needed, and judges the guests while nothing is measured.
    pub(crate) fn tick(&mut self, poller: &Poller) -> Vec<Word> {
        self.tick_at(poller, Instant::now())
    }

    fn tick_at(&mut self, poller: &Poller, now: Instant) -> Vec<Word> {
        if self.runs.is_empty() {
            if self.meter.is_none() {
                self.idle_since = None;
                return Vec::new();
            }
            let first_idle = self.idle_since.is_none();
            let since = *self.idle_since.get_or_insert(now);
            if now.saturating_duration_since(since) < METER_IDLE_KEEPALIVE {
                if self.meter.as_ref().is_some_and(|m| m.deadline() <= now) {
                    log("the meter does not answer and is ended");
                    self.stop(poller);
                    self.again = now + RESTART;
                }
                if first_idle {
                    self.energy.clear();
                    self.shared_energy.clear();
                    // Nothing is measured from now on, which the controller should not forget.
                    self.cards = Cards::new(self.units.clone(), &self.params);
                    return vec![Word::Report(GpuReport {
                        devices: vec![None; self.units.len()],
                        runs: Vec::new(),
                    })];
                }
                return Vec::new();
            }
            self.stop(poller);
            return Vec::new();
        }
        self.idle_since = None;
        match &self.meter {
            Some(meter) if meter.deadline() <= now => {
                log("the meter does not answer and is ended");
                self.stop(poller);
                self.again = now + RESTART;
            }
            None if self.again <= now => self.start(poller),
            _ => {}
        }
        if self.heard + SILENT <= now && self.judged + BLIND <= now {
            return self.judge(now, None);
        }
        Vec::new()
    }

    /// The meter has something to say.
    pub(crate) fn measured(&mut self, poller: &Poller) -> Vec<Word> {
        let Some(meter) = &mut self.meter else {
            return Vec::new();
        };
        let now = Instant::now();
        match meter.read() {
            Ok(samples) => {
                if self.runs.is_empty() {
                    if !samples.is_empty() {
                        self.heard = now;
                    }
                    self.energy.clear();
                    self.shared_energy.clear();
                    return Vec::new();
                }
                let count = samples.len();
                let prev_heard = self.heard;
                let span = now.saturating_duration_since(prev_heard);
                let mut words = Vec::new();
                for (idx, sample) in samples.into_iter().enumerate() {
                    let sample_at = if count <= 1 {
                        now
                    } else if span.as_micros() >= count as u128 {
                        let num = u32::try_from(idx + 1).unwrap_or(u32::MAX);
                        let den = u32::try_from(count).unwrap_or(1);
                        prev_heard + (span * num) / den
                    } else {
                        now + Duration::from_micros(idx as u64)
                    };
                    self.heard = sample_at;
                    let (sample, profiles) = self.translate(&sample);
                    if self.params.gpu_pairing {
                        words.push(Word::Profiles(profiles));
                    }
                    words.extend(self.judge(sample_at, Some(sample)));
                }
                words
            }
            Err(e) => {
                log(format!("the meter is gone: {e}"));
                self.stop(poller);
                self.again = now + RESTART;
                Vec::new()
            }
        }
    }

    fn start(&mut self, poller: &Poller) {
        let started = Meter::start(self.params.gpu_meter.as_deref()).and_then(|meter| {
            poller.add(meter.as_fd(), self.token, false)?;
            Ok(meter)
        });
        match started {
            Ok(meter) => self.meter = Some(meter),
            Err(e) => {
                log(format!("cannot start the meter: {e}"));
                self.again = Instant::now() + RESTART;
            }
        }
    }

    pub(crate) fn stop(&mut self, poller: &Poller) {
        self.idle_since = None;
        self.energy.clear();
        self.shared_energy.clear();
        if let Some(meter) = self.meter.take() {
            // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort poller deregister when stopping meter
            let _ = poller.remove(meter.as_fd());
        }
    }

    /// What the meter says, in terms of the configured devices and of the runs.
    fn translate(&mut self, sample: &MeterSample) -> (Sample, Vec<Observation>) {
        for holder in self.runs.values_mut() {
            // Known once the shepherd has made the group, which it may do late.
            if holder.watching.group.is_none() {
                let text = std::fs::read_to_string(holder.dir.join(spool::SHEPHERD));
                holder.watching = Watching::read(&text.unwrap_or_default());
            }
        }
        let position = |file: &Path| self.files.iter().find(|f| f.1 == file).map(|f| *f.0);
        let mut cards = vec![None; self.units.len()];
        for card in &sample.cards {
            let Some(at) = position(&card.file) else {
                continue;
            };
            cards[usize::from(at)] = Some(Card {
                mem_mb: card.mem_mb,
                used_mb: card.used_mb,
                temp: card.temp,
                clock: card.clock,
                energy_mj: card.energy_mj,
                slowed: card.slowed,
                by_process: !card.blind,
            });
        }
        let mut known = HashMap::new();
        let mut measured = BTreeMap::<(Run, u16), Load>::new();
        let uses = sample.uses.iter().filter_map(|u| {
            let device = position(&u.file)?;
            // One that has exited since holds nothing any more, and counted as nobody's it
            // would stop guests for a while whenever a job ends.
            if !Path::new("/proc").join(u.pid.to_string()).exists() {
                // Its owner could no longer be checked. This sample is
                // unusable for attributing the card's energy to one job.
                if let Some(card) = cards[usize::from(device)].as_mut() {
                    card.energy_mj = None;
                }
                return None;
            }
            let found = *known.entry(u.pid).or_insert_with(|| self.run_of(u.pid));
            if self.params.gpu_pairing
                && let Some((run, _)) = found
                && let Some(info) =
                    cards[usize::from(device)].filter(|c| c.by_process && c.mem_mb > 0)
                && let Some(compute) = u.sm.or(u.busy)
                && !self.cards.is_frozen(run)
                && self
                    .runs
                    .get(&run)
                    .is_some_and(|h| !h.leaving && h.units.iter().any(|d| d.0 == device))
            {
                let resident = (u.used_mb.saturating_mul(100) / info.mem_mb).min(100) as u8;
                let load = Load {
                    compute,
                    resident,
                    memory: u.memory,
                    tensor: u.tensor,
                    pcie: u.pcie,
                    nvlink: u.nvlink,
                };
                measured.entry((run, device)).or_default().combine(load);
            }
            Some(Use {
                card: device,
                run: found.map(|v| v.0),
                step: found.and_then(|v| v.1),
                used_mb: u.used_mb,
                busy: u.busy,
            })
        });
        let sample = Sample {
            uses: uses.collect(),
            cards,
        };
        let profiles = measured
            .into_iter()
            .map(|((run, device), load)| Observation { run, device, load })
            .collect();
        (sample, profiles)
    }

    /// The run a process belongs to: its cgroup is that of the job, or a group below it; where
    /// there are no cgroups, it descends from the shepherd.
    fn run_of(&self, pid: u32) -> Option<(Run, Option<StepId>)> {
        let own = std::fs::read_to_string(format!("/proc/{pid}/cgroup")).unwrap_or_default();
        let own = cgroup::group_of(Path::new(cgroup::MOUNT), &own);
        if let Some(own) = own {
            for (run, holder) in &self.runs {
                if let Some(group) = holder.watching.group.as_ref()
                    && let Ok(below) = own.strip_prefix(group)
                {
                    return Some((*run, accounting::step(below)));
                }
            }
        }
        let mut at = pid;
        while at > 1 {
            if let Some((run, _)) = self.runs.iter().find(|(_, h)| h.watching.pid == at) {
                return Some((*run, None));
            }
            at = procfs::parent_of(at)?;
        }
        None
    }

    /// Lets the guests stop or go after a measurement, or for lack of one, and says what
    /// follows from it.
    fn judge(&mut self, now: Instant, sample: Option<Sample>) -> Vec<Word> {
        self.judged = now;
        let tenants: Vec<Tenant> = self
            .runs
            .iter()
            .map(|(run, h)| Tenant {
                run: *run,
                guest: h.guest,
                leaving: h.leaving,
                came: h.came,
                units: h.units.clone(),
            })
            .collect();
        let mut words = Vec::new();
        if let Some(sample) = &sample {
            let mut energy = self.deltas(now, sample);
            let mut shared_energy = self.shared_deltas(now, sample);
            for (run, holder) in &self.runs {
                let cards = holder.units.iter().map(|&(d, _)| usage(sample, *run, d));
                words.push(Word::Tell(*run, ToShepherd::GpuUse(cards.collect())));
                if holder.watching.measured {
                    let steps = accounting::steps(sample, *run, holder);
                    let energy = energy.remove(run).unwrap_or_default();
                    words.push(Word::Tell(*run, ToShepherd::Measurements { steps, energy }));
                    if let Some(se) = shared_energy.remove(run)
                        && !se.is_empty()
                    {
                        words.push(Word::Tell(*run, ToShepherd::SharedEnergy(se)));
                    }
                }
            }
        } else {
            self.energy.clear();
            self.shared_energy.clear();
        }
        for act in self.cards.step(now, sample, &tenants) {
            if let Act::SendAway(run) = act
                && let Some(holder) = self.runs.get_mut(&run)
                && !holder.leaving
            {
                holder.leaving = true;
                words.push(Word::Tell(run, ToShepherd::Leave));
            }
        }
        // Said every time, so that a shepherd that missed it, or that an earlier daemon
        // stopped, hears what holds now.
        for (run, holder) in &self.runs {
            if holder.guest && !holder.leaving {
                let stop = self.cards.is_frozen(*run);
                words.push(Word::Tell(*run, ToShepherd::Pause(stop)));
            }
        }
        if let Some(devices) = self.cards.report(now) {
            let runs = self.runs.iter().filter_map(|(run, h)| {
                let totals = h.totals.clone()?;
                Some(GpuUse {
                    frozen: self.cards.is_frozen(*run),
                    ..totals
                })
            });
            words.push(Word::Report(GpuReport {
                devices,
                runs: runs.collect(),
            }));
        }
        words
    }
}

/// Initializes a [`CardUse`] summary from an optional device [`Card`] sample.
#[must_use]
pub(super) fn card_use(device: u16, card: Option<Card>) -> CardUse {
    CardUse {
        device,
        mem_mb: card.map_or(0, |c| c.mem_mb),
        used_mb: 0,
        busy: card.filter(|c| c.by_process).and(Some(0)),
        slowed: card.is_some_and(|c| c.slowed),
        clock: card.map_or(0, |c| c.clock),
    }
}

/// Accumulates one process observation into `total`, saturating memory and utilization.
pub(super) fn add_process_use(total: &mut CardUse, used_mb: u64, busy: Option<u8>) {
    total.used_mb = total.used_mb.saturating_add(used_mb);
    total.busy = total
        .busy
        .zip(busy)
        .map(|(a, b)| a.saturating_add(b).min(100));
}

/// What the processes of a run do on one GPU.
fn usage(sample: &Sample, run: Run, device: u16) -> CardUse {
    let card = sample.cards.get(usize::from(device)).copied().flatten();
    let mut total = card_use(device, card);
    for u in sample
        .uses
        .iter()
        .filter(|u| u.run == Some(run) && u.card == device)
    {
        add_process_use(&mut total, u.used_mb, u.busy);
    }
    total
}

#[cfg(test)]
mod keepalive_tests {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::PermissionsExt;

    use purr_core::ids::JobId;

    use super::*;
    use crate::proto::HeldCard;

    fn run_id(job: u32) -> Run {
        Run {
            job: JobId(job),
            attempt: 0,
        }
    }

    fn gpu_facts() -> Facts {
        Facts {
            cards: vec![HeldCard {
                device: 0,
                units: 8,
                of: 8,
                file: "/dev/null".into(),
            }],
            ..Facts::default()
        }
    }

    fn write_meter_script(dir: &Path, name: &str, body: &str) -> String {
        let path = dir.join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path.to_string_lossy().into_owned()
    }

    #[test]
    fn warm_meter_stays_alive_across_short_idle_gap_and_stops_after_keepalive() {
        let dir = tempfile::tempdir().unwrap();
        let spawns = dir.path().join("spawns");
        let meter = write_meter_script(
            dir.path(),
            "meter.sh",
            &format!("echo $$ >> '{}'\nexec sleep 30", spawns.display()),
        );
        let poller = Poller::new().unwrap();
        let mut tenants = Tenants::new(7);
        let params = NodeParams {
            gpu_meter: Some(meter),
            ..NodeParams::default()
        };
        tenants.set_params(&poller, &params);

        let r1 = run_id(1);
        let r2 = run_id(2);
        let t0 = Instant::now();
        tenants.join(r1, &gpu_facts(), Path::new("/unread"));
        assert_eq!(tenants.tick_at(&poller, t0), []);
        let first_fd = tenants.meter.as_ref().unwrap().as_fd().as_raw_fd();

        // First transition to empty emits clearing report immediately, keeps meter alive.
        tenants.gone(r1);
        let words = tenants.tick_at(&poller, t0);
        assert!(matches!(
            words.as_slice(),
            [Word::Report(GpuReport { runs, .. })] if runs.is_empty()
        ));
        assert!(tenants.meter.is_some());
        assert_eq!(tenants.idle_since, Some(t0));
        let deadline = tenants.deadline().unwrap();
        assert!(
            deadline
                >= (t0 + METER_IDLE_KEEPALIVE)
                    .checked_sub(Duration::from_millis(5))
                    .unwrap()
        );
        assert!(deadline <= t0 + METER_IDLE_KEEPALIVE);

        // Stay warm across a 100 ms idle gap and reuse the exact same meter fd/process for job 2.
        std::thread::sleep(Duration::from_millis(100));
        let t_mid = t0 + Duration::from_millis(100);
        assert_eq!(tenants.tick_at(&poller, t_mid), []);
        assert_eq!(tenants.measured(&poller), []);
        assert!(tenants.meter.is_some());
        tenants.join(r2, &gpu_facts(), Path::new("/unread"));
        assert_eq!(tenants.idle_since, None);
        assert_eq!(
            tenants.meter.as_ref().unwrap().as_fd().as_raw_fd(),
            first_fd
        );
        let recorded = std::fs::read_to_string(&spawns).unwrap();
        assert_eq!(
            recorded.lines().count(),
            1,
            "meter must not respawn: {recorded}"
        );

        // Idle past METER_IDLE_KEEPALIVE stops the meter and clears deadline.
        tenants.gone(r2);
        let t_idle = t_mid + Duration::from_millis(10);
        let words = tenants.tick_at(&poller, t_idle);
        assert_eq!(words.len(), 1);
        assert!(tenants.meter.is_some());
        assert_eq!(tenants.tick_at(&poller, t_idle + METER_IDLE_KEEPALIVE), []);
        assert!(tenants.meter.is_none());
        assert_eq!(tenants.idle_since, None);
        assert_eq!(tenants.deadline(), None);

        // stop() immediately shuts down a warm idle meter too.
        tenants.join(r1, &gpu_facts(), Path::new("/unread"));
        assert_eq!(tenants.tick_at(&poller, t_idle + METER_IDLE_KEEPALIVE), []);
        tenants.gone(r1);
        assert_eq!(
            tenants
                .tick_at(&poller, t_idle + METER_IDLE_KEEPALIVE)
                .len(),
            1
        );
        assert!(tenants.meter.is_some());
        tenants.stop(&poller);
        assert!(tenants.meter.is_none());
        assert_eq!(tenants.idle_since, None);
        assert_eq!(tenants.deadline(), None);
    }

    #[test]
    fn measured_drains_idle_pipe_and_clears_energy_without_emitting() {
        let dir = tempfile::tempdir().unwrap();
        let meter = write_meter_script(
            dir.path(),
            "sample-meter.sh",
            "printf 'gpu /dev/null memory 1000 used 0 busy 0 temp 30 clock 1000 energy_mj 50\\nend\\n'\nexec sleep 30",
        );
        let poller = Poller::new().unwrap();
        let mut tenants = Tenants::new(9);
        let params = NodeParams {
            gpu_meter: Some(meter),
            ..NodeParams::default()
        };
        tenants.set_params(&poller, &params);
        let r1 = run_id(10);
        tenants.join(r1, &gpu_facts(), Path::new("/unread"));
        tenants.tick(&poller);
        std::thread::sleep(Duration::from_millis(100));
        tenants.gone(r1);
        assert_eq!(tenants.measured(&poller), []);
        assert!(tenants.energy.is_empty());
        assert!(tenants.shared_energy.is_empty());
        assert!(tenants.meter.is_some());
        tenants.stop(&poller);
    }
}
