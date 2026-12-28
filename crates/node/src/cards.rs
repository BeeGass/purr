//! What the guests on the GPUs of this node may do, decided from one measurement to the next.
//! See "Giving back" in `docs/design/spare-capacity.md`.
//!
//! Guests also stop for processes that belong to no job, such as a model server that runs beside
//! the scheduler. Those have been promised nothing, though, and may be a desktop, so they have to
//! compute more, and for a moment.

use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

use purr_core::cluster::NodeParams;
use purr_core::ids::Run;
use purr_core::job::StepId;
use purr_core::msg::GpuState;

/// How long owners have to be quiet before guests go on.
const CALM: Duration = Duration::from_secs(10);
/// How long at most, for owners that keep coming back.
const PATIENCE: Duration = Duration::from_secs(600);
/// Owners that are back sooner than this were not really gone.
const SOON: Duration = Duration::from_secs(60);
/// How often the controller hears how things are, if nothing special happens.
const REPORT_EVERY: Duration = Duration::from_secs(5);
/// Over how many measurements the computing of processes that belong to no job is averaged. One
/// that computes all the time is noticed in the second or third of them.
const MOMENT: usize = 3;

/// What the meter says about a GPU.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Card {
    pub(crate) mem_mb: u64,
    pub(crate) used_mb: u64,
    pub(crate) temp: u8,
    /// Core clock in MHz; zero if unknown.
    pub(crate) clock: u32,
    /// Cumulative whole-device energy. A slice has none of its own.
    pub(crate) energy_mj: Option<u64>,
    pub(crate) slowed: bool,
    /// The driver can tell how much each process computes.
    pub(crate) by_process: bool,
}

/// What a process does on a GPU.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Use {
    /// Position of the GPU in the node's configuration.
    pub(crate) card: u16,
    /// The run it belongs to, if any.
    pub(crate) run: Option<Run>,
    /// Only set if the PID was in this run's matching step cgroup.
    pub(crate) step: Option<StepId>,
    pub(crate) used_mb: u64,
    /// Percentage of the time in which its kernels ran.
    pub(crate) busy: Option<u8>,
}

/// One measurement.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Sample {
    /// By position in the node's configuration; none where nothing can be measured.
    pub(crate) cards: Vec<Option<Card>>,
    pub(crate) uses: Vec<Use>,
}

/// A run that holds GPUs of this node.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Tenant {
    pub(crate) run: Run,
    pub(crate) guest: bool,
    /// It has been told to leave.
    pub(crate) leaving: bool,
    /// When it came, in any unit.
    pub(crate) came: i64,
    /// Units it holds, by position of the GPU.
    pub(crate) units: Vec<(u16, u32)>,
}

impl Tenant {
    fn holds(&self, card: usize) -> u32 {
        let here = self.units.iter().filter(|(c, _)| usize::from(*c) == card);
        here.map(|(_, units)| units).sum()
    }
}

/// Something to do about a guest.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Act {
    Freeze(Run),
    Thaw(Run),
    /// It has to leave, because the memory it borrowed is needed.
    SendAway(Run),
}

/// Whether the owners of a card compute, and how long to believe it when they stop.
#[derive(Clone, Copy, Debug)]
struct Mood {
    quiet: bool,
    /// When they last computed.
    heard: Instant,
    wait: Duration,
    /// When guests were last allowed to go on.
    allowed: Option<Instant>,
}

/// Sums over the measurements since the last report.
#[derive(Clone, Copy, Debug, Default)]
struct Average {
    owners: u32,
    guests: u32,
    samples: u32,
}

/// The GPUs of a node.
#[derive(Debug)]
pub(crate) struct Cards {
    /// Units that each is divided into.
    units: Vec<u32>,
    below: u8,
    margin_mb: u64,
    moods: BTreeMap<usize, Mood>,
    /// What processes that belong to no job computed in the latest measurements, by GPU.
    strangers: Vec<[u32; MOMENT]>,
    frozen: BTreeSet<Run>,
    averages: Vec<Average>,
    last: Sample,
    reported: Option<Instant>,
    /// Guests may or may not compute any more somewhere.
    news: bool,
}

impl Cards {
    pub(crate) fn new(units: Vec<u32>, params: &NodeParams) -> Self {
        Self {
            averages: vec![Average::default(); units.len()],
            strangers: vec![[0; MOMENT]; units.len()],
            units,
            below: params.spare_below,
            margin_mb: params.spare_margin_mb,
            moods: BTreeMap::new(),
            frozen: BTreeSet::new(),
            last: Sample::default(),
            reported: None,
            news: false,
        }
    }

    /// Takes in the units of each GPU and the limits, which may change while it runs.
    pub(crate) fn configure(&mut self, units: &[u32], params: &NodeParams) {
        self.units = units.to_vec();
        self.averages.resize(units.len(), Average::default());
        self.strangers.resize(units.len(), [0; MOMENT]);
        self.below = params.spare_below;
        self.margin_mb = params.spare_margin_mb;
    }

    /// True if a run is stopped at present.
    pub(crate) fn is_frozen(&self, run: Run) -> bool {
        self.frozen.contains(&run)
    }

    /// Decides what to do after a measurement, or after one that failed.
    pub(crate) fn step(
        &mut self,
        now: Instant,
        sample: Option<Sample>,
        tenants: &[Tenant],
    ) -> Vec<Act> {
        self.last = sample.unwrap_or_default();
        let guests: BTreeSet<Run> = tenants.iter().filter(|t| t.guest).map(|t| t.run).collect();
        self.frozen.retain(|run| guests.contains(run));
        let mut acts = Vec::new();
        for card in 0..self.units.len() {
            let owned = tenants.iter().any(|t| !t.guest && t.holds(card) > 0);
            let loud = self.is_loud(card, &guests, owned);
            self.listen(card, loud, owned, now);
            acts.extend(self.short_of_memory(card, tenants).map(Act::SendAway));
        }
        acts.dedup();
        for t in tenants.iter().filter(|t| t.guest) {
            let mut mine = (0..self.units.len()).filter(|c| t.holds(*c) > 0);
            let quiet = mine.all(|c| self.moods.get(&c).is_none_or(|m| m.quiet));
            let leaves = t.leaving || acts.contains(&Act::SendAway(t.run));
            if quiet || leaves {
                // Whoever has to leave needs to be able to say goodbye.
                if self.frozen.remove(&t.run) {
                    acts.push(Act::Thaw(t.run));
                }
            } else if self.frozen.insert(t.run) {
                acts.push(Act::Freeze(t.run));
            }
        }
        acts
    }

    fn card(&self, card: usize) -> Option<Card> {
        self.last.cards.get(card).copied().flatten()
    }

    /// Adds up what owners and guests compute on a card, and says whether guests are in the way.
    fn is_loud(&mut self, card: usize, guests: &BTreeSet<Run>, owned: bool) -> bool {
        let on_card = |u: &&Use| usize::from(u.card) == card;
        let (mut of_owners, mut of_strangers, mut of_guests, mut turns) = (0, 0, 0, 1);
        for u in self.last.uses.iter().filter(on_card) {
            let busy = u32::from(u.busy.unwrap_or(0));
            match u.run {
                Some(run) if guests.contains(&run) => {
                    of_guests += busy;
                    turns += u32::from(busy > 0);
                }
                Some(_) => of_owners += busy,
                None => of_strangers += busy,
            }
        }
        let latest = &mut self.strangers[card];
        latest.rotate_right(1);
        latest[0] = of_strangers;
        let lately = latest.iter().sum::<u32>() / MOMENT as u32;
        let average = &mut self.averages[card];
        average.owners += (of_owners + of_strangers).min(100);
        average.guests += of_guests.min(100);
        average.samples += 1;
        if self.indifferent() {
            return false;
        }
        let below = u32::from(self.below);
        if self.card(card).is_none_or(|c| !c.by_process) {
            // Nobody can tell, so an owner is assumed to compute.
            return owned;
        }
        // The driver gives every process an equal turn, so among several an owner that would
        // like to compute all the time cannot reach more than its turn, and one that waits for
        // its kernels now and then reaches much less. Of a stranger only the first is believed: a
        // browser that shows a page takes a tenth of a card that others keep busy.
        let whole_turn = 80 / turns;
        of_owners * turns > below || of_strangers.min(lately) > below.min(whole_turn)
    }

    /// Guests may compute whatever their owners do.
    fn indifferent(&self) -> bool {
        self.below >= 100
    }

    fn listen(&mut self, card: usize, loud: bool, owned: bool, now: Instant) {
        let indifferent = self.indifferent();
        let mood = self.moods.entry(card).or_insert(Mood {
            // An owner that was there before anybody listened may be about to go on.
            quiet: !owned || indifferent,
            heard: now,
            wait: CALM,
            allowed: None,
        });
        let before = mood.quiet;
        if loud {
            if mood.quiet {
                let soon = mood.allowed.is_some_and(|at| now < at + SOON);
                mood.wait = if soon {
                    (mood.wait * 2).min(PATIENCE)
                } else {
                    CALM
                };
            }
            mood.heard = now;
            mood.quiet = false;
        } else if !mood.quiet && now >= mood.heard + mood.wait {
            mood.quiet = true;
            mood.allowed = Some(now);
        }
        self.news |= mood.quiet != before;
    }

    /// The guest that has to leave because the memory of a card runs out.
    fn short_of_memory(&self, card: usize, tenants: &[Tenant]) -> Option<Run> {
        let promised: u32 = tenants.iter().map(|t| t.holds(card)).sum();
        let state = self.card(card)?;
        if promised <= self.units[card] {
            return None;
        }
        let used_by = |run: Run| -> u64 {
            let uses = self.last.uses.iter();
            let mine = uses.filter(|u| u.run == Some(run) && usize::from(u.card) == card);
            mine.map(|u| u.used_mb).sum()
        };
        let here = tenants.iter().filter(|t| t.guest && t.holds(card) > 0);
        let (leaving, staying): (Vec<&Tenant>, Vec<&Tenant>) = here.partition(|t| t.leaving);
        let on_its_way: u64 = leaving.iter().map(|t| used_by(t.run)).sum();
        let free = state.mem_mb.saturating_sub(state.used_mb) + on_its_way;
        let last = staying.into_iter().max_by_key(|t| (t.came, t.run))?;
        (free < self.margin_mb / 2).then_some(last.run)
    }

    /// The state of all cards for the controller, if it is time to say something.
    pub(crate) fn report(&mut self, now: Instant) -> Option<Vec<Option<GpuState>>> {
        let due = self.reported.is_none_or(|at| now >= at + REPORT_EVERY);
        if !due && !self.news {
            return None;
        }
        self.reported = Some(now);
        self.news = false;
        let averages = std::mem::replace(
            &mut self.averages,
            vec![Average::default(); self.units.len()],
        );
        let state = |(i, average): (usize, Average)| {
            let card = self.card(i)?;
            let percent = |sum: u32| (sum / average.samples.max(1)) as u8;
            Some(GpuState {
                mem_mb: card.mem_mb,
                used_mb: card.used_mb,
                owners: percent(average.owners),
                guests: percent(average.guests),
                quiet: self.moods.get(&i).is_none_or(|m| m.quiet),
                temp: card.temp,
                slowed: card.slowed,
                clock_mhz: card.clock,
            })
        };
        Some(averages.into_iter().enumerate().map(state).collect())
    }
}

#[cfg(test)]
mod tests;
