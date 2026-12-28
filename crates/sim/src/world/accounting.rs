//! Accounts in a history: what the cluster keeps about them, who changes it, and what jobs
//! say. The promises that limits make are in `check::limits`.

use purr_core::acct::op::{Entity, Filter, ListOp, Op, Settings};
use purr_core::acct::{Amount, Count, Enforce, QosFlags, Shares};
use purr_core::cluster::{ClusterConfig, PartitionConfig, PriorityWeights};
use purr_core::ids::ConnId;
use purr_core::machine::Input;
use purr_core::msg::{JobChange, Request};
use purr_core::spec::JobSpec;
use purr_core::time::Span;

use super::World;
use super::client::{self, Role, USERS};
use crate::login_name;
use crate::rng::Rng;

/// The accounts of a history; `c` is below `a`.
const ACCOUNTS: [&str; 3] = ["a", "b", "c"];
const QOS: [&str; 2] = ["high", "low"];

/// Chooses how a history does its accounting and changes the configuration for it.
pub(super) fn configure(config: &mut ClusterConfig, rng: &mut Rng) {
    let policy = &mut config.params.accounting;
    let limits = Enforce {
        associations: true,
        limits: true,
        ..Enforce::default()
    };
    policy.enforce = match rng.weighted(&[40, 30, 10, 10, 10]) {
        0 => limits,
        1 => Enforce {
            qos: true,
            ..limits
        },
        2 => Enforce {
            safe: true,
            ..limits
        },
        3 => Enforce {
            associations: true,
            ..Enforce::default()
        },
        _ => Enforce::default(),
    };
    let halves = [0, 10, 60, 7 * 86_400];
    policy.half_life = Span::from_secs(*rng.pick(&halves).unwrap_or(&0));
    policy.calc_period = Span::from_secs(*rng.pick(&[1, 30, 300]).unwrap_or(&300));
    policy.flags.classic_fair_share = rng.percent(20);
    if rng.percent(30) {
        policy.tres_weights = vec![("cpu".into(), 100)];
    }
    if rng.percent(50) {
        config.params.weights = PriorityWeights {
            age: 1000,
            fairshare: 10_000,
            qos: 1000,
            assoc: 100,
            ..config.params.weights
        };
    }
    for part in &mut config.partitions {
        restrict(part, rng);
    }
}

fn restrict(part: &mut PartitionConfig, rng: &mut Rng) {
    if rng.percent(10) {
        part.qos = rng.pick(&QOS).map(|q| (*q).to_owned());
    }
    if rng.percent(5) {
        part.deny_qos = vec!["high".into()];
    }
    if rng.percent(4) {
        part.allow_accounts = vec!["a".into()];
    }
    if rng.percent(20) {
        // A unit per processor and a quarter of one per GiB.
        part.billing_weights = vec![("cpu".into(), 1 << 32), ("mem".into(), 1 << 20)];
    }
}

/// A limit, or with `set` false nothing of its kind any more.
fn limit(rng: &mut Rng, qos: bool, set: bool) -> Settings {
    let mut settings = Settings::default();
    let small = |rng: &mut Rng, most: u64| set.then(|| 1 + rng.below(most));
    let counts = |settings: &mut Settings, kind, value| settings.counts.push((kind, value));
    let cpu = |settings: &mut Settings, kind, value| {
        let what = (kind, "cpu".to_owned(), ListOp::Set, value);
        settings.tres.push(what);
    };
    let s = &mut settings;
    match rng.below(12) {
        0 => counts(s, Count::GrpJobs, small(rng, 3)),
        1 if qos => counts(s, Count::MaxJobsPu, small(rng, 2)),
        1 => counts(s, Count::MaxJobs, small(rng, 2)),
        2 => counts(s, Count::GrpSubmit, small(rng, 6)),
        3 if qos => counts(s, Count::MaxSubmitPu, small(rng, 5)),
        3 => counts(s, Count::MaxSubmit, small(rng, 5)),
        4 => cpu(s, Amount::GrpTres, small(rng, 24)),
        5 => cpu(s, Amount::MaxTresPj, small(rng, 16)),
        6 if qos => cpu(s, Amount::MaxTresPu, small(rng, 16)),
        6 => counts(s, Count::MaxWall, small(rng, 8)),
        7 if qos => cpu(s, Amount::MaxTresPa, small(rng, 16)),
        7 => counts(s, Count::GrpWall, small(rng, 10)),
        8 => cpu(s, Amount::GrpTresMins, small(rng, 30)),
        9 => cpu(s, Amount::GrpTresRunMins, small(rng, 100)),
        10 if qos => counts(s, Count::MaxJobsPa, small(rng, 3)),
        _ => cpu(s, Amount::MaxTresPn, small(rng, 16)),
    }
    settings
}

fn named(name: &str) -> Filter {
    Filter {
        names: vec![name.to_owned()],
        ..Filter::default()
    }
}

fn add_accounts(names: &[&str], parent: Option<&str>) -> Op {
    Op::AddAccounts {
        names: names.iter().map(|n| (*n).to_owned()).collect(),
        settings: Settings {
            parent: parent.map(str::to_owned),
            ..Settings::default()
        },
    }
}

fn add_user(uid: u32, accounts: &[&str]) -> Op {
    let allowed = ["normal", "high", "low"].map(str::to_owned).to_vec();
    Op::AddUsers {
        names: vec![login_name(uid).to_string()],
        accounts: accounts.iter().map(|a| (*a).to_owned()).collect(),
        partitions: Vec::new(),
        settings: Settings {
            qos: vec![(ListOp::Set, allowed)],
            ..Settings::default()
        },
    }
}

fn add_qos(name: &str, settings: Settings) -> Op {
    Op::AddQos {
        names: vec![name.to_owned()],
        settings,
    }
}

fn request(op: Op) -> Request {
    Request::Account {
        op: Box::new(op),
        commit: true,
    }
}

impl World<'_> {
    /// The accounts, users and QOS a history starts with, some of them limited.
    pub(super) fn open_accounts(&mut self) {
        let mut ops = vec![add_accounts(&["a", "b"], None)];
        ops.push(add_accounts(&["c"], Some("a")));
        for name in QOS {
            let mut settings = Settings {
                priority: Some(Some(self.rng.below(100) as u32)),
                ..Settings::default()
            };
            for (flag, percent) in [(QosFlags::DENY_ON_LIMIT, 20), (QosFlags::OVER_PART_QOS, 20)] {
                if self.rng.percent(percent) {
                    settings.flags.push((ListOp::Add, flag.0));
                }
            }
            ops.push(add_qos(name, settings));
        }
        let homes: [&[&str]; 3] = [&["a", "c"], &["b"], &["c", "b"]];
        for (uid, accounts) in USERS.iter().zip(homes) {
            ops.push(add_user(*uid, accounts));
        }
        for _ in 0..2 + self.rng.below(5) {
            ops.push(self.some_limit());
        }
        for op in ops {
            self.input(Input::Request {
                conn: ConnId(0),
                caller: client::cred(0).into(),
                request: request(op),
            });
        }
        self.settle();
    }

    /// Sets a limit of an account, a user or a QOS, or takes one away.
    fn some_limit(&mut self) -> Op {
        let set = self.rng.percent(75);
        let (entity, filter) = match self.rng.weighted(&[35, 30, 35]) {
            0 => {
                let account = self.rng.pick(&["root", "a", "b", "c"]);
                (Entity::Account, named(account.unwrap_or(&"a")))
            }
            1 => {
                let uid = *self.rng.pick(&USERS).unwrap_or(&USERS[0]);
                (Entity::User, named(&login_name(uid)))
            }
            _ => {
                let qos = self.rng.pick(&["normal", "high", "low"]);
                (Entity::Qos, named(qos.unwrap_or(&"normal")))
            }
        };
        let settings = limit(&mut self.rng, entity == Entity::Qos, set);
        Op::Modify {
            entity,
            filter,
            settings: Box::new(settings),
        }
    }

    /// Somebody changes the accounts.
    pub(super) fn accounting_request(&mut self) {
        let uid = *self.rng.pick(&USERS).unwrap_or(&USERS[0]);
        let account = *self.rng.pick(&ACCOUNTS).unwrap_or(&"a");
        let op = match self.rng.weighted(&[60, 8, 8, 6, 6, 4, 4, 4]) {
            0 => self.some_limit(),
            1 => Op::Remove {
                entity: Entity::User,
                filter: Filter {
                    accounts: vec![account.to_owned()],
                    ..named(&login_name(uid))
                },
            },
            2 => add_user(uid, &[account]),
            3 => Op::Modify {
                entity: Entity::Account,
                filter: named(account),
                settings: Box::new(Settings {
                    shares: Some(Some(Shares::Count(self.rng.below(100) as u32))),
                    reset_usage: self.rng.percent(30),
                    ..Settings::default()
                }),
            },
            4 => Op::Remove {
                entity: Entity::Qos,
                filter: named("low"),
            },
            5 => add_qos("low", Settings::default()),
            6 => Op::Modify {
                entity: Entity::Account,
                filter: named("c"),
                settings: Box::new(Settings {
                    parent: self.rng.pick(&["a", "b"]).map(|p| (*p).to_owned()),
                    ..Settings::default()
                }),
            },
            _ => Op::Modify {
                entity: Entity::User,
                filter: named(&login_name(uid)),
                settings: Box::new(Settings {
                    default_account: Some(account.to_owned()),
                    ..Settings::default()
                }),
            },
        };
        self.add_client(0, Role::Once(Box::new(request(op))));
    }

    /// What a user may say about account and QOS.
    pub(super) fn bill_to(&mut self, spec: &mut JobSpec) {
        if self.rng.percent(45) {
            let account = self.rng.pick(&["a", "b", "c", "a", "b", "c", "zz"]);
            spec.account = account.map(|a| (*a).to_owned());
        }
        if self.rng.percent(45) {
            let qos = self
                .rng
                .pick(&["normal", "high", "low", "high", "low", "zz"]);
            spec.qos = qos.map(|q| (*q).to_owned());
        }
    }

    /// `scontrol update` of a job's account or QOS.
    pub(super) fn bill_anew(&mut self) -> JobChange {
        let mut spec = JobSpec::default();
        while spec.account.is_none() && spec.qos.is_none() {
            self.bill_to(&mut spec);
        }
        match spec.account {
            Some(name) => JobChange::Account { name, assoc: 0 },
            None => JobChange::Qos(spec.qos.unwrap_or_default()),
        }
    }

    /// Takes every restriction away, so that whatever waits for one can run.
    pub(super) fn open_up(&mut self) {
        let mut ops = vec![add_qos("low", Settings::default())];
        for (uid, account) in USERS.iter().flat_map(|u| ACCOUNTS.map(|a| (u, a))) {
            ops.push(add_user(*uid, &[account]));
        }
        let kinds = [
            (Entity::Account, &["root", "a", "b", "c"][..]),
            (Entity::Qos, &["normal", "high", "low"][..]),
        ];
        let users = USERS.map(login_name);
        let users: Vec<&str> = users.iter().map(AsRef::as_ref).collect();
        let none = Settings {
            counts: [
                Count::GrpJobs,
                Count::GrpSubmit,
                Count::GrpWall,
                Count::MaxJobs,
                Count::MaxSubmit,
                Count::MaxWall,
                Count::MaxJobsPu,
                Count::MaxJobsPa,
                Count::MaxSubmitPu,
                Count::MaxSubmitPa,
            ]
            .map(|c| (c, None))
            .to_vec(),
            tres: [
                Amount::GrpTres,
                Amount::GrpTresMins,
                Amount::GrpTresRunMins,
                Amount::MaxTresPj,
                Amount::MaxTresPn,
                Amount::MaxTresPu,
                Amount::MaxTresPa,
            ]
            .map(|a| (a, "cpu".to_owned(), ListOp::Set, None))
            .to_vec(),
            ..Settings::default()
        };
        for (entity, names) in kinds.into_iter().chain([(Entity::User, &users[..])]) {
            ops.extend(names.iter().map(|name| Op::Modify {
                entity,
                filter: named(name),
                settings: Box::new(none.clone()),
            }));
        }
        for op in ops {
            self.input(Input::Request {
                conn: ConnId(0),
                caller: client::cred(0).into(),
                request: request(op),
            });
        }
        self.settle();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn world_handles_dynamic_license_resources() {
        let mut world = World::new(13_752, None);
        world.boot();
        let op = Op::AddResources {
            names: vec!["simlic".to_owned()],
            settings: Settings {
                count: Some(Some(8)),
                allowed: Some(Some(50)),
                ..Settings::default()
            },
        };
        world.input(Input::Request {
            conn: ConnId(0),
            caller: client::cred(0).into(),
            request: request(op),
        });
        world.settle();
        assert_eq!(world.failure, None);
        let core = &world.ctl.as_ref().unwrap().core;
        assert_eq!(
            core.state().accounts.effective_licenses(),
            vec![("simlic".to_owned(), 4)]
        );
    }
}
