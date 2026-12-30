//! Accounting limits as the scheduler holds them: what runs against them, and whether one more
//! job would break one.
//!
//! Limits and groups come compiled from [`Profile`]s. A job of a profile adds to every group of
//! it while it holds its place, and may only take that if no limit of the profile is broken by
//! it. Limits on usage over time depend on what was used before, which the caller says before a
//! pass; where such a limit keeps somebody waiting it is noted, for the caller to say when time
//! alone will have changed that.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use super::shape::{Shape, ShapeMem};
use crate::acct::{self, Bound, Exceeded, ONE, Overrides, Profile, TresClass, Whose};
use crate::cluster::NodeConfig;
use crate::ids::JobId;
use crate::job::{Alloc, Reason};
use crate::spec::Per;
use crate::time::{Span, Time};

const CPU: usize = 0;
const MEM: usize = 1;
const NODE: usize = 2;
const BILLING: usize = 3;

const MINUTE: u128 = 60_000;

/// The resources of a job as limits count them, by the numbers of their names.
#[derive(Clone, Debug, Default)]
pub(super) struct Amounts {
    /// Of the whole job.
    total: Vec<u64>,
    /// Most on any one node.
    node: Vec<u64>,
    /// Those of an allocation, not the least that one could be.
    exact: bool,
}

/// A profile, with its names turned into numbers.
#[derive(Clone, Debug)]
struct Rules {
    charged: Vec<usize>,
    caps: Vec<Check>,
    blocked: Option<Reason>,
    over: Overrides,
    no_reserve: bool,
    min_priority: u32,
    factor: u64,
    safe: bool,
}

#[derive(Clone, Copy, Debug)]
struct Check {
    tally: Option<usize>,
    bound: Bound,
    tres: Option<usize>,
    max: u64,
    qos: bool,
}

/// What one group holds and has used.
#[derive(Clone, Debug)]
struct Tally {
    whose: Whose,
    jobs: u64,
    held: Vec<u64>,
    /// For each resource the sum of amount times end of the jobs that hold it.
    held_ends: Vec<i128>,
    ends: i128,
    /// Usage minutes by now, in millionths of a resource times milliseconds.
    used: Vec<u128>,
    used_wall: u128,
}

impl Tally {
    /// What the running jobs will still use, in resource milliseconds.
    fn remaining(&self, tres: usize, now: Time) -> u128 {
        let held = self.held.get(tres).copied().unwrap_or(0);
        let ends = self.held_ends.get(tres).copied().unwrap_or(0);
        u128::try_from(ends - i128::from(held) * i128::from(now.0)).unwrap_or(0)
    }

    fn remaining_wall(&self, now: Time) -> u128 {
        let jobs = i128::from(self.jobs);
        u128::try_from(self.ends - jobs * i128::from(now.0)).unwrap_or(0)
    }

    fn add(&mut self, amounts: &[u64], end: Time, sign: i64) {
        self.jobs = self.jobs.wrapping_add_signed(sign);
        self.ends += i128::from(sign) * i128::from(end.0);
        let n = self.held.len().max(amounts.len());
        self.held.resize(n, 0);
        self.held_ends.resize(n, 0);
        for (t, amount) in amounts.iter().enumerate() {
            let signed = i128::from(sign) * i128::from(*amount);
            self.held[t] = self.held[t].wrapping_add_signed(signed as i64);
            self.held_ends[t] += signed * i128::from(end.0);
        }
    }
}

/// A group, the number of running jobs that count in it, and what they hold of each resource.
pub type Holding<'a> = (Whose, u64, Vec<(&'a str, u64)>);

/// What one running job added.
#[derive(Clone, Debug)]
struct Booked {
    tallies: Vec<usize>,
    amounts: Vec<u64>,
    end: Time,
}

/// A limit on usage over time that keeps a job waiting.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Timed {
    /// The group.
    pub whose: Whose,
    /// The limit.
    pub bound: Bound,
    /// The resource; none for wall time.
    pub tres: Option<String>,
    /// Under `safe`, the least that a waiting job would still use of it, in millionths of a
    /// resource times milliseconds.
    pub need: u128,
    /// The limit, in minutes.
    pub max: u64,
}

/// A limit that holds a job back, with what counts against it, for `purr why`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Broken {
    /// What is limited.
    pub bound: Bound,
    /// The group it counts; none for a limit on each job by itself.
    pub whose: Option<Whose>,
    /// The resource, where the limit is on one.
    pub tres: Option<String>,
    /// True if the limit is a QOS's.
    pub qos: bool,
    /// The limit: jobs, amounts or minutes.
    pub max: u64,
    /// What counts against it already, in the same unit.
    pub used: u64,
    /// What the job would add.
    pub asked: u64,
}

/// See the module documentation.
#[derive(Clone, Debug, Default)]
pub struct Ledger {
    cfgs: Vec<Option<Arc<NodeConfig>>>,
    gres_names: Vec<String>,
    /// Names of resources by their number.
    names: Vec<String>,
    /// Profile `n` is `rules[n - 1]`; zero is no profile.
    rules: Vec<Rules>,
    interned: HashMap<Profile, u32>,
    tallies: Vec<Tally>,
    by_whose: HashMap<Whose, usize>,
    booked: HashMap<JobId, Booked>,
    /// What a job of each shape takes at least.
    least: HashMap<u32, Amounts>,
    /// The fewest hardware threads in a core, or one if threads are handed out by themselves.
    threads: u32,
    timed: BTreeMap<(Whose, Bound, usize), (u128, u64)>,
    /// Some limit is on usage over time.
    uses_time: bool,
    /// Allocations are billed, and with `MAX_TRES` only for the node that is billed most.
    bills: Option<bool>,
}

impl Ledger {
    /// A ledger with nothing in it, for these nodes. `threads` is what the smallest core has if
    /// whole cores are handed out.
    pub(super) fn new(cfgs: Vec<Option<Arc<NodeConfig>>>, threads: u32) -> Self {
        Self {
            cfgs,
            names: ["cpu", "mem", "node", "billing"]
                .map(str::to_owned)
                .to_vec(),
            threads: threads.max(1),
            ..Self::default()
        }
    }

    /// Says what the generic resources are called, and that allocations are billed; with
    /// `MAX_TRES` for the node that is billed the most.
    pub fn bill(&mut self, gres_names: &[String], max_tres: bool) {
        self.gres_names = gres_names.to_vec();
        self.bills = Some(max_tres);
    }

    /// What an allocation is billed: each resource by its weight, in units of 2^-32, the sum
    /// over its nodes; without weights its processors. Zero if nothing is billed.
    pub(crate) fn billing(&self, alloc: &Alloc, weights: &[(String, u64)]) -> u64 {
        let Some(max_tres) = self.bills else {
            return 0;
        };
        let weight = |name: &str| weights.iter().find(|w| w.0 == name).map(|w| w.1);
        let each = alloc.nodes.iter().map(|a| {
            if weights.is_empty() {
                return u128::from(a.cpus) << 32;
            }
            let node = self.cfgs.get(a.node.idx()).and_then(Option::as_deref);
            let mut sum = u128::from(weight("node").unwrap_or(0));
            acct::on_node(a, node, &self.gres_names, &mut |name, amount| {
                sum += u128::from(weight(name).unwrap_or(0)) * u128::from(amount);
            });
            sum
        });
        let sum: u128 = if max_tres {
            each.max().unwrap_or(0)
        } else {
            each.sum()
        };
        u64::try_from(sum >> 32).unwrap_or(u64::MAX)
    }

    fn name(&mut self, name: &str) -> usize {
        if let Some(at) = self.names.iter().position(|n| n == name) {
            return at;
        }
        self.names.push(name.to_owned());
        self.least.clear();
        self.names.len() - 1
    }

    fn tally(&mut self, whose: Whose) -> usize {
        *self.by_whose.entry(whose).or_insert_with(|| {
            self.tallies.push(Tally {
                whose,
                jobs: 0,
                held: Vec::new(),
                held_ends: Vec::new(),
                ends: 0,
                used: Vec::new(),
                used_wall: 0,
            });
            self.tallies.len() - 1
        })
    }

    /// The number of a profile.
    pub fn profile(&mut self, profile: Profile) -> u32 {
        if let Some(&id) = self.interned.get(&profile) {
            return id;
        }
        let caps = (profile.caps.iter())
            .map(|c| Check {
                tally: c.whose.map(|w| self.tally(w)),
                bound: c.bound,
                tres: c.tres.as_deref().map(|t| self.name(t)),
                max: c.max,
                qos: c.qos,
            })
            .collect::<Vec<_>>();
        self.uses_time |= caps
            .iter()
            .any(|c| matches!(c.bound, Bound::GrpWall | Bound::GrpTresMins));
        let rules = Rules {
            charged: profile.charged.iter().map(|&w| self.tally(w)).collect(),
            caps,
            blocked: profile.blocked,
            over: profile.over,
            no_reserve: profile.no_reserve,
            min_priority: profile.min_priority,
            factor: profile.factor,
            safe: profile.safe,
        };
        self.rules.push(rules);
        let id = self.rules.len() as u32;
        self.interned.insert(profile, id);
        id
    }

    fn rules(&self, profile: u32) -> Option<&Rules> {
        let at = (profile as usize).checked_sub(1)?;
        self.rules.get(at)
    }

    /// The partition limits that a profile sets aside.
    pub(super) fn over(&self, profile: u32) -> Overrides {
        self.rules(profile)
            .map_or_else(Overrides::default, |r| r.over)
    }

    /// True if a start may be planned for a job of this profile and priority.
    pub(super) fn plans(&self, profile: u32, priority: u32) -> bool {
        self.rules(profile)
            .is_none_or(|r| !r.no_reserve && priority >= r.min_priority)
    }

    /// Why a job of a profile cannot start at all, whatever runs.
    #[must_use]
    pub fn blocked(&self, profile: u32) -> Option<Reason> {
        self.rules(profile).and_then(|r| r.blocked)
    }

    /// The groups that a job of a profile counts in.
    pub fn charged(&self, profile: u32) -> impl Iterator<Item = Whose> + '_ {
        let rules = self.rules(profile).into_iter();
        rules
            .flat_map(|r| &r.charged)
            .map(|&t| self.tallies[t].whose)
    }

    /// Each group with how many running jobs count in it and what they hold, so that a checker
    /// can compare this with the jobs themselves.
    #[must_use]
    pub fn holdings(&self) -> Vec<Holding<'_>> {
        let held = |t: &Tally| {
            let names = self.names.iter().map(String::as_str);
            names
                .zip(t.held.iter().copied())
                .filter(|(_, n)| *n > 0)
                .collect()
        };
        let each = self.tallies.iter().map(|t| (t.whose, t.jobs, held(t)));
        each.collect()
    }

    /// The limits on jobs that are not over, for a job of a profile: the group, the most it
    /// may have, and what is said of one that goes over.
    #[must_use]
    pub fn submit_limits(&self, profile: u32) -> Vec<(Whose, u64, Reason)> {
        let caps = self.rules(profile).into_iter().flat_map(|r| &r.caps);
        caps.filter_map(|c| {
            let counts = matches!(
                c.bound,
                Bound::GrpSubmit | Bound::MaxSubmit | Bound::MaxSubmitPu | Bound::MaxSubmitPa
            );
            let tally = c.tally.filter(|_| counts)?;
            let exceeded = Exceeded {
                bound: c.bound,
                tres: TresClass::Cpu,
                qos: c.qos,
            };
            let reason = Reason::Limit(exceeded);
            Some((self.tallies[tally].whose, c.max, reason))
        })
        .collect()
    }

    /// The longest that a single job of a profile may be, if a limit says.
    #[must_use]
    pub fn max_wall(&self, profile: u32) -> Option<Span> {
        let caps = self.rules(profile).into_iter().flat_map(|r| &r.caps);
        let walls = caps.filter(|c| c.bound == Bound::MaxWall);
        let least = walls.map(|c| c.max).min()?;
        let millis = i64::try_from(u128::from(least) * MINUTE).unwrap_or(i64::MAX);
        Some(Span(millis).min(Span::UNLIMITED))
    }

    /// Why a job of a profile breaks a limit by itself, whatever else runs. Limits on groups
    /// count as limits on one job for this (`DenyOnLimit`).
    pub(super) fn alone(&self, profile: u32, job: &Amounts, limit: Span) -> Option<Reason> {
        let limit_ms = u128::try_from(limit.0).unwrap_or(0);
        for check in &self.rules(profile)?.caps {
            let t = check.tres;
            let amount = t.and_then(|t| job.total.get(t)).copied().unwrap_or(0);
            let node = t.and_then(|t| job.node.get(t)).copied().unwrap_or(0);
            let max = u128::from(check.max);
            let minutes = u128::from(amount).saturating_mul(limit_ms);
            let over = match check.bound {
                Bound::MaxWall | Bound::GrpWall => limit_ms > max * MINUTE,
                Bound::MaxTresPj | Bound::GrpTres | Bound::MaxTresPu | Bound::MaxTresPa => {
                    u128::from(amount) > max
                }
                Bound::MaxTresPn => u128::from(node) > max,
                Bound::MaxTresMinsPj
                | Bound::GrpTresMins
                | Bound::GrpTresRunMins
                | Bound::MaxTresRunMinsPu
                | Bound::MaxTresRunMinsPa => minutes > max * MINUTE,
                Bound::MinTresPj => {
                    let certain = job.exact || matches!(t, Some(CPU | NODE));
                    certain && u128::from(amount) < max
                }
                Bound::GrpJobs
                | Bound::GrpSubmit
                | Bound::MaxJobs
                | Bound::MaxSubmit
                | Bound::MaxJobsPu
                | Bound::MaxJobsPa
                | Bound::MaxSubmitPu
                | Bound::MaxSubmitPa => false,
            };
            if over {
                let tres = t.map_or(TresClass::Cpu, |t| TresClass::of(&self.names[t]));
                return Some(Reason::Limit(Exceeded {
                    bound: check.bound,
                    tres,
                    qos: check.qos,
                }));
            }
        }
        None
    }

    /// The resources of an allocation. Its billing has been worked out.
    pub(super) fn amounts(&self, alloc: &Alloc) -> Amounts {
        let n = self.names.len();
        let mut out = Amounts {
            total: vec![0; n],
            node: vec![0; n],
            exact: true,
        };
        out.total[BILLING] = alloc.billing;
        out.node[BILLING] = alloc.billing.div_ceil(alloc.nodes.len().max(1) as u64);
        for a in &alloc.nodes {
            let mut here = vec![0; n];
            here[NODE] = 1;
            let cfg = self.cfgs.get(a.node.idx()).and_then(Option::as_deref);
            acct::on_node(a, cfg, &self.gres_names, &mut |name, amount| {
                if let Some(at) = self.names.iter().position(|x| x == name) {
                    here[at] += amount;
                }
            });
            for (t, amount) in here.into_iter().enumerate() {
                out.total[t] += amount;
                out.node[t] = out.node[t].max(amount);
            }
        }
        out
    }

    /// The least that a job of a shape takes, kept for the next time.
    pub(super) fn least(&mut self, id: u32, shape: &Shape, weights: &[(String, u64)]) -> Amounts {
        if let Some(found) = self.least.get(&id) {
            return found.clone();
        }
        let out = self.least_of(shape, weights);
        self.least.insert(id, out.clone());
        out
    }

    /// The least that a job of a shape takes.
    pub(super) fn least_of(&self, shape: &Shape, weights: &[(String, u64)]) -> Amounts {
        let n = self.names.len();
        let mut total = vec![0_u64; n];
        let nodes = u64::from(shape.min_nodes.max(1));
        let tasks = u64::from(shape.tasks);
        let each = u64::from(if shape.one_thread { 1 } else { self.threads });
        let per_task = u64::from(shape.cpus_per_task);
        total[NODE] = nodes;
        let mut gpus = 0;
        let mut asked: Vec<(String, u64)> = Vec::new();
        for g in &shape.gres {
            let times = match g.per {
                Per::Task => tasks,
                Per::Node | Per::Job => nodes,
            };
            let amount = u64::from(g.count) * times;
            if g.is_gpu {
                gpus += amount;
            }
            let kind = self.gres_names.get(usize::from(g.kind.0));
            let kind = kind.map_or("", String::as_str);
            asked.push((format!("gres/{kind}"), amount));
            if let Some(model) = &g.model {
                asked.push((format!("gres/{kind}:{model}"), amount));
            }
        }
        let (spec, cpus_per_gpu, min_cpus) = match shape.extras.as_deref() {
            None => (None, 0, 0),
            Some(e) => (e.specialization, e.cpus_per_gpu, e.min_cpus),
        };
        let gpu_cpus = gpus.saturating_mul(u64::from(cpus_per_gpu));
        let cpus = (tasks * per_task)
            .max(gpu_cpus)
            .max(nodes * u64::from(min_cpus))
            .div_ceil(each)
            .saturating_mul(each)
            .max(nodes * each);
        let billed_cpus = if let Some(request) = spec {
            let least = shape
                .candidates
                .iter()
                .filter_map(|i| {
                    let cfg = self.cfgs.get(i.idx())?.as_ref()?;
                    crate::specialization::counts(
                        cfg.cpus(),
                        u32::from(cfg.threads_per_core),
                        cfg.specialized.len() as u32,
                        request,
                    )
                    .map(|(_, billed)| u64::from(billed))
                })
                .min()
                .unwrap_or(0);
            least.saturating_mul(nodes)
        } else {
            cpus
        };
        total[CPU] = billed_cpus;
        total[MEM] = match shape.mem {
            ShapeMem::PerNode(m) => u64::from(m) * nodes,
            ShapeMem::PerCpu(m) => u64::from(m).saturating_mul(cpus),
            ShapeMem::PerGpu(m) => u64::from(m) * gpus,
            ShapeMem::None | ShapeMem::Whole => 0,
        };
        let weight = |name: &str| weights.iter().find(|w| w.0 == name).map_or(0, |w| w.1);
        let billed = if weights.is_empty() {
            billed_cpus
        } else {
            let others = asked
                .iter()
                .map(|(n, a)| u128::from(weight(n)) * u128::from(*a));
            let sum = u128::from(weight("cpu")) * u128::from(billed_cpus)
                + u128::from(weight("mem")) * u128::from(total[MEM])
                + others.sum::<u128>();
            u64::try_from(sum >> 32).unwrap_or(u64::MAX)
        };
        total[BILLING] = billed;
        for (name, amount) in asked {
            if let Some(at) = self.names.iter().position(|x| *x == name) {
                total[at] += amount;
            }
        }
        let node = total.iter().map(|a| a.div_ceil(nodes)).collect();
        Amounts {
            total,
            node,
            exact: false,
        }
    }

    /// Forgets what is kept by shape.
    pub(super) fn forget_shapes(&mut self) {
        self.least.clear();
    }

    /// Why a job of a profile with these resources and this time limit may not take its place
    /// now; none if it may.
    pub(super) fn check(
        &mut self,
        profile: u32,
        job: &Amounts,
        limit: Span,
        now: Time,
    ) -> Option<Reason> {
        let rules = self.rules(profile)?;
        if rules.blocked.is_some() {
            return rules.blocked;
        }
        self.first_over(profile, job, limit, now).map(|(_, r)| r)
    }

    /// The first limit that keeps a job of a profile from its place now, with what counts
    /// against it. None if nothing does, or if what does is not a limit.
    pub(super) fn broken(
        &mut self,
        profile: u32,
        job: &Amounts,
        limit: Span,
        now: Time,
    ) -> Option<Broken> {
        let (at, _) = self.first_over(profile, job, limit, now)?;
        let rules = self.rules(profile)?;
        let check = *rules.caps.get(at)?;
        let tally = check.tally.map(|i| &self.tallies[i]);
        let t = check.tres;
        let amount = t.and_then(|t| job.total.get(t)).copied().unwrap_or(0);
        let node = t.and_then(|t| job.node.get(t)).copied().unwrap_or(0);
        let limit_ms = u128::try_from(limit.0).unwrap_or(0);
        let minutes = |ms: u128| u64::try_from(ms / MINUTE).unwrap_or(u64::MAX);
        let used_minutes = |v: u128| minutes(v / u128::from(ONE));
        let held = |x: &Tally| t.and_then(|t| x.held.get(t)).copied().unwrap_or(0);
        let own = minutes(u128::from(amount).saturating_mul(limit_ms));
        let (used, asked) = match check.bound {
            Bound::GrpJobs | Bound::MaxJobs | Bound::MaxJobsPu | Bound::MaxJobsPa => {
                (tally.map_or(0, |x| x.jobs), 1)
            }
            Bound::GrpTres | Bound::MaxTresPu | Bound::MaxTresPa => (tally.map_or(0, held), amount),
            Bound::GrpTresRunMins | Bound::MaxTresRunMinsPu | Bound::MaxTresRunMinsPa => {
                let left = tally.zip(t).map_or(0, |(x, t)| x.remaining(t, now));
                (minutes(left), own)
            }
            Bound::GrpTresMins => {
                let used = tally
                    .zip(t)
                    .map_or(0, |(x, t)| x.used.get(t).copied().unwrap_or(0));
                (used_minutes(used), own)
            }
            Bound::GrpWall => (
                tally.map_or(0, |x| used_minutes(x.used_wall)),
                minutes(limit_ms),
            ),
            Bound::MaxWall => (0, minutes(limit_ms)),
            Bound::MaxTresPj | Bound::MinTresPj => (0, amount),
            Bound::MaxTresPn => (0, node),
            Bound::MaxTresMinsPj => (0, own),
            Bound::GrpSubmit | Bound::MaxSubmit | Bound::MaxSubmitPu | Bound::MaxSubmitPa => (0, 0),
        };
        Some(Broken {
            bound: check.bound,
            whose: tally.map(|x| x.whose),
            tres: t.map(|t| self.names[t].clone()),
            qos: check.qos,
            max: check.max,
            used,
            asked,
        })
    }

    /// The position of the first limit of a profile that a job would break.
    fn first_over(
        &mut self,
        profile: u32,
        job: &Amounts,
        limit: Span,
        now: Time,
    ) -> Option<(usize, Reason)> {
        let rules = self.rules(profile)?;
        let limit_ms = u128::try_from(limit.0).unwrap_or(0);
        let one = u128::from(ONE);
        let mut timed = Vec::new();
        let mut broken = None;
        for (at, check) in rules.caps.iter().enumerate() {
            let t = check.tres;
            let amount = t.and_then(|t| job.total.get(t)).copied().unwrap_or(0);
            let node = t.and_then(|t| job.node.get(t)).copied().unwrap_or(0);
            let tally = check.tally.map(|i| &self.tallies[i]);
            let max = u128::from(check.max);
            let held = |x: &Tally| t.and_then(|t| x.held.get(t)).copied().unwrap_or(0);
            let remaining = |x: &Tally| t.map_or(0, |t| x.remaining(t, now));
            // What its own request comes to over its limit, in resource milliseconds.
            let own = u128::from(amount).saturating_mul(limit_ms);
            let asks = amount > 0;
            let over = match check.bound {
                Bound::GrpJobs | Bound::MaxJobs | Bound::MaxJobsPu | Bound::MaxJobsPa => {
                    tally.is_some_and(|x| u128::from(x.jobs) >= max)
                }
                // Refused at submission.
                Bound::GrpSubmit | Bound::MaxSubmit | Bound::MaxSubmitPu | Bound::MaxSubmitPa => {
                    false
                }
                Bound::GrpTres | Bound::MaxTresPu | Bound::MaxTresPa => {
                    asks && tally.is_some_and(|x| u128::from(held(x)) + u128::from(amount) > max)
                }
                Bound::GrpTresRunMins | Bound::MaxTresRunMinsPu | Bound::MaxTresRunMinsPa => {
                    asks && tally.is_some_and(|x| remaining(x).saturating_add(own) > max * MINUTE)
                }
                Bound::GrpTresMins => {
                    asks && tally.is_some_and(|x| {
                        let used = t.and_then(|t| x.used.get(t)).copied().unwrap_or(0);
                        let max = max * MINUTE * one;
                        // Under `safe` all of it must fit, else something must be left.
                        let need = if rules.safe {
                            own.saturating_mul(u128::from(rules.factor))
                        } else {
                            0
                        };
                        let over = if rules.safe {
                            let coming = remaining(x).saturating_mul(one);
                            used.saturating_add(coming).saturating_add(need) > max
                        } else {
                            used >= max
                        };
                        if over {
                            timed.push((x.whose, check.bound, t.unwrap_or(0), need, check.max));
                        }
                        over
                    })
                }
                Bound::GrpWall => tally.is_some_and(|x| {
                    let max = max * MINUTE * one;
                    let need = if rules.safe {
                        limit_ms.saturating_mul(one)
                    } else {
                        0
                    };
                    let over = if rules.safe {
                        let coming = x.remaining_wall(now).saturating_mul(one);
                        x.used_wall.saturating_add(coming).saturating_add(need) > max
                    } else {
                        x.used_wall >= max
                    };
                    if over {
                        timed.push((x.whose, check.bound, NODE, need, check.max));
                    }
                    over
                }),
                Bound::MaxWall => limit_ms > max * MINUTE,
                Bound::MaxTresPj => u128::from(amount) > max,
                Bound::MaxTresPn => u128::from(node) > max,
                Bound::MaxTresMinsPj => own > max * MINUTE,
                // The least of a shape is certain for processors and nodes only.
                Bound::MinTresPj => {
                    let certain = job.exact || matches!(t, Some(CPU | NODE));
                    certain && u128::from(amount) < max
                }
            };
            if over {
                let tres = t.map_or(TresClass::Cpu, |t| TresClass::of(&self.names[t]));
                let exceeded = Exceeded {
                    bound: check.bound,
                    tres,
                    qos: check.qos,
                };
                broken = Some((at, Reason::Limit(exceeded)));
                break;
            }
        }
        for (whose, bound, tres, need, max) in timed {
            let slot = self
                .timed
                .entry((whose, bound, tres))
                .or_insert((need, max));
            slot.0 = slot.0.min(need);
        }
        broken
    }

    /// Counts a job that takes its place until `end`.
    pub(super) fn book(&mut self, job: JobId, profile: u32, amounts: Amounts, end: Time) {
        let Some(rules) = self.rules(profile) else {
            return;
        };
        let tallies = rules.charged.clone();
        for &t in &tallies {
            self.tallies[t].add(&amounts.total, end, 1);
        }
        let booked = Booked {
            tallies,
            amounts: amounts.total,
            end,
        };
        self.booked.insert(job, booked);
    }

    /// Takes a job out again that holds nothing any more.
    pub(super) fn release(&mut self, job: JobId) {
        if let Some(booked) = self.booked.remove(&job) {
            for t in booked.tallies {
                self.tallies[t].add(&booked.amounts, booked.end, -1);
            }
        }
    }

    /// Changes when a job is expected to be over.
    pub(super) fn set_end(&mut self, job: JobId, end: Time) {
        let Some(booked) = self.booked.get_mut(&job) else {
            return;
        };
        for &t in &booked.tallies {
            self.tallies[t].add(&booked.amounts, booked.end, -1);
            self.tallies[t].add(&booked.amounts, end, 1);
        }
        booked.end = end;
    }

    /// True if usage over time must be said before a pass.
    #[must_use]
    pub const fn uses_time(&self) -> bool {
        self.uses_time
    }

    /// The limits on usage over time, each once; `need` is zero.
    #[must_use]
    pub fn usage_limits(&self) -> Vec<Timed> {
        let caps = self.rules.iter().flat_map(|r| &r.caps);
        let mut out: Vec<(Whose, Bound, Option<usize>, u64)> = caps
            .filter(|c| matches!(c.bound, Bound::GrpWall | Bound::GrpTresMins))
            .filter_map(|c| Some((self.tallies[c.tally?].whose, c.bound, c.tres, c.max)))
            .collect();
        out.sort_unstable();
        out.dedup();
        (out.into_iter())
            .map(|(whose, bound, tres, max)| Timed {
                whose,
                bound,
                tres: tres.map(|t| self.names[t].clone()),
                need: 0,
                max,
            })
            .collect()
    }

    /// Says what a group has used by now, in millionths of a resource times milliseconds.
    pub fn set_used(&mut self, whose: Whose, of: &dyn Fn(&str) -> u128, wall: u128) {
        let Some(&at) = self.by_whose.get(&whose) else {
            return;
        };
        let used = self.names.iter().map(|n| of(n)).collect();
        (self.tallies[at].used, self.tallies[at].used_wall) = (used, wall);
    }

    /// The limits on usage over time that kept somebody waiting since the last call.
    pub fn take_timed(&mut self) -> Vec<Timed> {
        let timed = std::mem::take(&mut self.timed);
        let names = &self.names;
        (timed.into_iter())
            .map(|((whose, bound, tres), (need, max))| Timed {
                whose,
                bound,
                tres: (bound != Bound::GrpWall).then(|| names[tres].clone()),
                need,
                max,
            })
            .collect()
    }

    /// How many jobs of a group hold their place, and how much of each resource.
    #[must_use]
    pub fn holds(&self, whose: Whose) -> Option<(u64, Vec<(&str, u64)>)> {
        let tally = &self.tallies[*self.by_whose.get(&whose)?];
        let held = self.names.iter().zip(&tally.held);
        let held = held.filter(|(_, a)| **a > 0);
        Some((tally.jobs, held.map(|(n, a)| (n.as_str(), *a)).collect()))
    }
}
