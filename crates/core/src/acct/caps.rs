//! The limits that hold for one kind of job: those of its QOS, of its partition's QOS and of
//! its association and the accounts above it, with what comes first where several speak of the
//! same thing (`resource_limits.html`).

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use super::{Accounts, Amount, Bound, Count, Limits, ONE, Policy, Qos, QosFlags};
use crate::cluster::PartitionConfig;
use crate::job::Reason;

/// Whose jobs a limit counts together.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Whose {
    /// Jobs of an association and of those below it.
    Assoc(u32),
    /// Jobs of a QOS.
    Qos(u32),
    /// Jobs of one user of a QOS, by user id.
    QosUser(u32, u32),
    /// Jobs of one account of a QOS, by the account's association.
    QosAccount(u32, u32),
}

/// One limit on a kind of job.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Cap {
    /// The group it counts, or none for a limit on each job by itself.
    pub whose: Option<Whose>,
    /// What is limited.
    pub bound: Bound,
    /// The resource, where the limit is on one.
    pub tres: Option<String>,
    /// How much; walls and minutes are in minutes.
    pub max: u64,
    /// True if it is a QOS's.
    pub qos: bool,
}

/// The job that limits are asked for.
#[derive(Clone, Copy, Debug, Default)]
pub struct Subject<'a> {
    /// The association of its user in its account, zero for none.
    pub assoc: u32,
    /// The account, which partitions ask about.
    pub account: Option<&'a str>,
    /// Its QOS.
    pub qos: Option<u32>,
    /// Its user.
    pub uid: u32,
    /// The fair-share factor of its association, if one is known.
    pub fair_share: Option<f64>,
}

/// Every limit on one kind of job in one partition, and every group that it counts in.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct Profile {
    /// The groups whose use it adds to, limited or not.
    pub charged: Vec<Whose>,
    /// The limits that hold for it.
    pub caps: Vec<Cap>,
    /// Why it cannot start at all, whatever runs.
    pub blocked: Option<Reason>,
    /// The partition limits that its QOS sets aside.
    pub over: Overrides,
    /// `NoReserve`: no start is planned for it.
    pub no_reserve: bool,
    /// `MinPrioThreshold`: with less priority no start is planned for it.
    pub min_priority: u32,
    /// `UsageFactorSafe` with `UsageFactor`, in millionths: what its own request counts.
    pub factor: u64,
    /// `AccountingStorageEnforce=safe`: usage limits count what a job may still use.
    pub safe: bool,
}

/// The partition limits that a QOS sets aside (`Flags=Partition...`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
// GUARDRAIL-ALLOW(DESIGN-BOOL-STATE-MATRIX): owner=API-DESIGN reason=orthogonal flags (time, max_nodes, min_nodes)
pub struct Overrides {
    /// `MaxTime`.
    pub time: bool,
    /// `MaxNodes`.
    pub max_nodes: bool,
    /// `MinNodes`.
    pub min_nodes: bool,
}

const QOS_GRP: [(Count, Bound); 3] = [
    (Count::GrpJobs, Bound::GrpJobs),
    (Count::GrpSubmit, Bound::GrpSubmit),
    (Count::GrpWall, Bound::GrpWall),
];

const GRP_TRES: [(Amount, Bound); 3] = [
    (Amount::GrpTres, Bound::GrpTres),
    (Amount::GrpTresMins, Bound::GrpTresMins),
    (Amount::GrpTresRunMins, Bound::GrpTresRunMins),
];

const PER_JOB: [(Amount, Bound); 3] = [
    (Amount::MaxTresPj, Bound::MaxTresPj),
    (Amount::MaxTresPn, Bound::MaxTresPn),
    (Amount::MaxTresMinsPj, Bound::MaxTresMinsPj),
];

/// What has been taken up already: a kind of limit on a resource.
type Taken = BTreeSet<(Bound, Option<String>)>;

struct Builder {
    out: Profile,
    taken: Taken,
}

impl Builder {
    fn cap(&mut self, whose: Option<Whose>, bound: Bound, tres: Option<&str>, max: u64, qos: bool) {
        self.out.caps.push(Cap {
            whose,
            bound,
            tres: tres.map(str::to_owned),
            max,
            qos,
        });
    }

    /// The limits of one QOS that nothing before it speaks of.
    fn qos(&mut self, id: u32, qos: &Qos, who: &Subject, account: u32) {
        let mut mine = Taken::new();
        let limits = &qos.limits;
        let pa = Whose::QosAccount(id, account);
        let pu = Whose::QosUser(id, who.uid);
        let groups = [(Whose::Qos(id), &QOS_GRP[..])];
        for (whose, bounds) in groups {
            for &(count, bound) in bounds {
                self.count(&mut mine, limits, count, Some(whose), bound);
            }
        }
        self.count(&mut mine, limits, Count::MaxWall, None, Bound::MaxWall);
        self.count(
            &mut mine,
            limits,
            Count::MaxJobsPu,
            Some(pu),
            Bound::MaxJobsPu,
        );
        self.count(
            &mut mine,
            limits,
            Count::MaxJobsPa,
            Some(pa),
            Bound::MaxJobsPa,
        );
        self.count(
            &mut mine,
            limits,
            Count::MaxSubmitPu,
            Some(pu),
            Bound::MaxSubmitPu,
        );
        self.count(
            &mut mine,
            limits,
            Count::MaxSubmitPa,
            Some(pa),
            Bound::MaxSubmitPa,
        );
        for (amount, bound) in GRP_TRES {
            self.amount(
                &mut mine,
                limits,
                amount,
                Some(Whose::Qos(id)),
                bound,
                true,
                ONE,
            );
        }
        for (amount, bound) in PER_JOB {
            self.amount(&mut mine, limits, amount, None, bound, true, ONE);
        }
        for (amount, whose, bound) in [
            (Amount::MaxTresPu, pu, Bound::MaxTresPu),
            (Amount::MaxTresPa, pa, Bound::MaxTresPa),
            (Amount::MaxTresRunMinsPu, pu, Bound::MaxTresRunMinsPu),
            (Amount::MaxTresRunMinsPa, pa, Bound::MaxTresRunMinsPa),
        ] {
            self.amount(&mut mine, limits, amount, Some(whose), bound, true, ONE);
        }
        self.amount(
            &mut mine,
            limits,
            Amount::MinTresPj,
            None,
            Bound::MinTresPj,
            true,
            ONE,
        );
        // What a QOS says of a user stands for what associations say of one.
        for (qos_bound, assoc_bound) in [
            (Bound::MaxJobsPu, Bound::MaxJobs),
            (Bound::MaxSubmitPu, Bound::MaxSubmit),
        ] {
            if mine.contains(&(qos_bound, None)) {
                mine.insert((assoc_bound, None));
            }
        }
        self.taken.append(&mut mine);
    }

    fn count(
        &mut self,
        mine: &mut Taken,
        limits: &Limits,
        count: Count,
        whose: Option<Whose>,
        bound: Bound,
    ) {
        let Some(max) = limits.count(count) else {
            return;
        };
        if !self.taken.contains(&(bound, None)) {
            mine.insert((bound, None));
            self.cap(whose, bound, None, max, true);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn amount(
        &mut self,
        mine: &mut Taken,
        limits: &Limits,
        amount: Amount,
        whose: Option<Whose>,
        bound: Bound,
        qos: bool,
        factor: u64,
    ) {
        for (tres, &max) in limits.tres.get(&amount).into_iter().flatten() {
            let slot = (bound, Some(tres.clone()));
            if !self.taken.contains(&slot) {
                mine.insert(slot);
                let scaled = u128::from(max) * u128::from(factor) / u128::from(ONE);
                let max = u64::try_from(scaled).unwrap_or(u64::MAX);
                self.cap(whose, bound, Some(tres), max, qos);
            }
        }
    }

    /// The limits of the association and the accounts above it that no QOS speaks of.
    fn assocs(&mut self, db: &Accounts, who: &Subject, factor: u64) {
        let mut mine = Taken::new();
        // Limits on each job or user come from the nearest association that has one.
        let near = db.inherited(who.assoc);
        let own = Some(Whose::Assoc(who.assoc));
        for (count, whose, bound) in [
            (Count::MaxJobs, own, Bound::MaxJobs),
            (Count::MaxSubmit, own, Bound::MaxSubmit),
            (Count::MaxWall, None, Bound::MaxWall),
        ] {
            if let Some(max) = near.count(count)
                && !self.taken.contains(&(bound, None))
            {
                self.cap(whose, bound, None, max, false);
            }
        }
        for (amount, bound) in PER_JOB {
            self.amount(&mut mine, &near, amount, None, bound, false, factor);
        }
        // Limits on a group hold at each association that has one, for all that is below it.
        for (id, assoc) in db.path(who.assoc) {
            let whose = Some(Whose::Assoc(id));
            for (count, bound) in QOS_GRP {
                if let Some(max) = assoc.limits.count(count)
                    && !self.taken.contains(&(bound, None))
                {
                    self.cap(whose, bound, None, max, false);
                }
            }
            for (amount, bound) in GRP_TRES {
                let mut level = Taken::new();
                self.amount(
                    &mut level,
                    &assoc.limits,
                    amount,
                    whose,
                    bound,
                    false,
                    factor,
                );
            }
        }
    }
}

impl Profile {
    /// The limits and groups of a job in a partition.
    pub fn new(db: &Accounts, who: &Subject<'_>, part: &PartitionConfig, policy: &Policy) -> Self {
        let account = db.assoc(who.assoc).map_or(0, |a| a.parent);
        let mut charged: Vec<Whose> = db.path(who.assoc).map(|(id, _)| Whose::Assoc(id)).collect();
        let by_id = |id: u32| db.qos(id).map(|q| (id, q));
        let job = who.qos.and_then(by_id);
        let of_part = part.qos.as_deref().and_then(|name| db.qos_id(name));
        let of_part = of_part.filter(|p| Some(*p) != who.qos).and_then(by_id);
        for (id, _) in job.iter().chain(&of_part) {
            charged.extend([
                Whose::Qos(*id),
                Whose::QosUser(*id, who.uid),
                Whose::QosAccount(*id, account),
            ]);
        }
        let over = job.is_some_and(|(_, q)| q.flags.has(QosFlags::OVER_PART_QOS));
        let order = if over { [job, of_part] } else { [of_part, job] };
        let has = |flag| order.iter().flatten().any(|(_, q)| q.flags.has(flag));
        let mine = job.map(|(_, q)| q);
        let mut build = Builder {
            out: Self {
                charged,
                over: Overrides {
                    time: has(QosFlags::PARTITION_TIME_LIMIT),
                    max_nodes: has(QosFlags::PARTITION_MAX_NODES),
                    min_nodes: has(QosFlags::PARTITION_MIN_NODES),
                },
                no_reserve: has(QosFlags::NO_RESERVE),
                factor: mine
                    .filter(|q| q.flags.has(QosFlags::USAGE_FACTOR_SAFE))
                    .map_or(ONE, |q| q.usage_factor),
                safe: policy.enforce.safe,
                ..Self::default()
            },
            taken: Taken::new(),
        };
        if policy.enforce.limits {
            for (id, qos) in order.into_iter().flatten() {
                build.qos(id, qos, who, account);
            }
            let factor = order
                .into_iter()
                .flatten()
                .find_map(|(_, q)| q.limit_factor);
            build.assocs(db, who, factor.unwrap_or(ONE));
            let threshold = |l: &Limits| l.count(Count::MinPrioThreshold);
            let needed = (order.iter().flatten())
                .find_map(|(_, q)| threshold(&q.limits))
                .or_else(|| threshold(&db.inherited(who.assoc)));
            build.out.min_priority = needed.map_or(0, |n| u32::try_from(n).unwrap_or(u32::MAX));
        }
        let threshold = mine.and_then(|q| {
            let needed = q.flags.has(QosFlags::ENFORCE_USAGE_THRESHOLD);
            q.usage_threshold.filter(|_| needed)
        });
        let starved = threshold
            .zip(who.fair_share)
            .is_some_and(|(t, f)| f < t as f64 / ONE as f64);
        build.out.blocked = if who.assoc != 0 && db.assoc(who.assoc).is_none() {
            Some(Reason::InvalidAccount)
        } else if who.qos.is_some_and(|q| db.qos(q).is_none()) {
            Some(Reason::InvalidQos)
        } else {
            let root = who.uid == 0;
            let refused = db.partition_refuses(part, who.account, who.qos, root);
            refused.or(starved.then_some(Reason::QosUsageThreshold))
        };
        build.out
    }
}
