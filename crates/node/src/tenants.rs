//! The daemon's side of the GPUs: which runs hold them, what the meter says, what the guests
//! among them may do ([`crate::cards`] decides that), and what to tell whom. The meter runs
//! only while some run holds a GPU.

use std::collections::{BTreeMap, HashMap};
use std::os::fd::AsFd;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use purr_core::cluster::NodeParams;
use purr_core::ids::Run;
use purr_core::msg::{GpuReport, GpuUse};
use purr_net::poll::Poller;

use crate::cards::{Act, Card, Cards, Sample, Tenant, Use};
use crate::daemon::log;
use crate::meter::{Meter, MeterSample};
use crate::proto::{CardUse, Facts, ToShepherd, Watching};
use crate::{cgroup, procfs, spool};

/// After this long without a measurement nothing is taken to be measured.
const SILENT: Duration = Duration::from_secs(5);
/// How often guests are judged while nothing is measured.
const BLIND: Duration = Duration::from_secs(1);
/// How long after a meter failed the next one is started.
const RESTART: Duration = Duration::from_secs(10);

/// What the daemon is to do about the GPUs.
#[derive(Debug, PartialEq)]
pub(crate) enum Word {
    /// For the shepherd of a run.
    Tell(Run, ToShepherd),
    /// For the controller.
    Report(GpuReport),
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
            self.units[at] = units.max(1);
            self.cards.configure(&self.units, &self.params);
        }
        if !file.as_os_str().is_empty() {
            self.files.insert(position, file.to_owned());
        }
    }

    /// A run that holds GPUs, newly started or found again.
    pub(crate) fn join(&mut self, run: Run, facts: &Facts, dir: &Path) {
        if facts.cards.is_empty() {
            return;
        }
        for card in &facts.cards {
            self.device(card.device, card.of, &card.file);
        }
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
        self.runs.remove(&run);
    }

    pub(crate) fn totals(&mut self, run: Run, totals: GpuUse) {
        if let Some(holder) = self.runs.get_mut(&run) {
            holder.totals = Some(totals);
        }
    }

    /// The next time something is due without the meter saying anything.
    pub(crate) fn deadline(&self) -> Option<Instant> {
        if self.runs.is_empty() {
            return self.meter.is_some().then(Instant::now);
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
        let now = Instant::now();
        if self.runs.is_empty() {
            if self.meter.is_none() {
                return Vec::new();
            }
            self.stop(poller);
            // Nothing is measured from now on, which the controller should not forget.
            self.cards = Cards::new(self.units.clone(), &self.params);
            return vec![Word::Report(GpuReport {
                devices: vec![None; self.units.len()],
                runs: Vec::new(),
            })];
        }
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
                let mut words = Vec::new();
                for sample in samples {
                    self.heard = now;
                    let sample = self.translate(&sample);
                    words.extend(self.judge(now, Some(sample)));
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
        if let Some(meter) = self.meter.take() {
            let _ = poller.remove(meter.as_fd());
        }
    }

    /// What the meter says, in terms of the configured devices and of the runs.
    fn translate(&mut self, sample: &MeterSample) -> Sample {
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
                slowed: card.slowed,
                by_process: !card.blind,
            });
        }
        let mut known: HashMap<u32, Option<Run>> = HashMap::new();
        let uses = sample.uses.iter().filter_map(|u| {
            // One that has exited since holds nothing any more, and counted as nobody's it
            // would stop guests for a while whenever a job ends.
            if !Path::new("/proc").join(u.pid.to_string()).exists() {
                return None;
            }
            Some(Use {
                card: position(&u.file)?,
                run: *known.entry(u.pid).or_insert_with(|| self.run_of(u.pid)),
                used_mb: u.used_mb,
                busy: u.busy.unwrap_or(0),
            })
        });
        Sample {
            uses: uses.collect(),
            cards,
        }
    }

    /// The run a process belongs to: its cgroup is that of the job, or a group below it; where
    /// there are no cgroups, it descends from the shepherd.
    fn run_of(&self, pid: u32) -> Option<Run> {
        let own = std::fs::read_to_string(format!("/proc/{pid}/cgroup")).unwrap_or_default();
        let own = cgroup::group_of(Path::new(cgroup::MOUNT), &own);
        let by_group = own.and_then(|own| {
            let mut holders = self.runs.iter();
            holders.find(|(_, h)| {
                h.watching
                    .group
                    .as_ref()
                    .is_some_and(|g| own.starts_with(g))
            })
        });
        if let Some((run, _)) = by_group {
            return Some(*run);
        }
        let mut at = pid;
        while at > 1 {
            if let Some((run, _)) = self.runs.iter().find(|(_, h)| h.watching.pid == at) {
                return Some(*run);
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
            for (run, holder) in &self.runs {
                let cards = holder.units.iter().map(|&(d, _)| usage(sample, *run, d));
                words.push(Word::Tell(*run, ToShepherd::GpuUse(cards.collect())));
            }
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

/// What the processes of a run do on one GPU.
fn usage(sample: &Sample, run: Run, device: u16) -> CardUse {
    let card = sample.cards.get(usize::from(device)).copied().flatten();
    let mine = sample
        .uses
        .iter()
        .filter(|u| u.run == Some(run) && u.card == device);
    let (used_mb, busy) = mine.fold((0, 0_u32), |(used, busy), u| {
        (used + u.used_mb, busy + u32::from(u.busy))
    });
    CardUse {
        device,
        mem_mb: card.map_or(0, |c| c.mem_mb),
        used_mb,
        busy: card.filter(|c| c.by_process).map(|_| busy.min(100) as u8),
        slowed: card.is_some_and(|c| c.slowed),
        clock: card.map_or(0, |c| c.clock),
    }
}
