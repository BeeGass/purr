//! Which limit holds a job, of whom, and how far it is from it.

use purr_core::acct::{Bound, Whose};
use purr_core::job::Job;
use purr_core::sched::Broken;

use super::World;
use crate::{facts, limits, text};

impl World<'_> {
    /// The association or QOS whose limit it is, by name.
    fn owner(&self, job: &Job, broken: &Broken) -> String {
        let db = self.accounts.map(|view| &view.accounts);
        let assoc = |id| {
            let found = db.and_then(|db| db.assoc(id));
            match found {
                Some(a) => match &a.user {
                    Some(user) => format!("user {user} of account {}", a.account),
                    None => format!("account {}", a.account),
                },
                None => "an association".to_owned(),
            }
        };
        let qos = |id| {
            let found = db.and_then(|db| db.qos(id));
            found.map_or_else(|| "a QOS".to_owned(), |q| format!("QOS {}", q.name))
        };
        match broken.whose {
            Some(Whose::Assoc(id)) => assoc(id),
            Some(Whose::Qos(id)) => qos(id),
            Some(Whose::QosUser(id, uid)) => {
                let user = self.facts.people.user(uid);
                format!("{} for user {user}", qos(id))
            }
            Some(Whose::QosAccount(id, account)) => {
                format!("{} for {}", qos(id), assoc(account))
            }
            None if broken.qos => format!("QOS {}", facts::qos(job)),
            None => {
                let account = job.spec.account.as_deref().unwrap_or_default();
                format!("the association of account {account} or of one above it")
            }
        }
    }

    /// One sentence about the limit, without the full stop.
    pub(super) fn limit(&self, job: &Job, broken: &Broken) -> String {
        let Broken {
            bound,
            max,
            used,
            asked,
            ..
        } = *broken;
        let owner = self.owner(job, broken);
        let name = bound.keyword();
        let resource = broken.tres.as_deref();
        let amount = |n: u64| match resource {
            Some("mem") => text::mem(n),
            _ => n.to_string(), // exhaustive-ok: Option<&str> TRES name; only "mem" formats with units
        };
        let of = |n: u64| match resource {
            Some(r) => format!("{r}={}", amount(n)),
            None => n.to_string(),
        };
        let half = self.accounts.map_or(0, |view| view.policy.half_life.secs());
        let waits = if half > 0 {
            let half = text::long_duration(half);
            format!("usage halves every {half}")
        } else {
            "usage is kept until it is reset".to_owned()
        };
        // A job without a time limit would use any limit up by itself.
        let endless = job.limit.is_unlimited();
        let adds = |asked: u64| {
            if endless {
                "it has no time limit".to_owned()
            } else {
                format!("it would add {asked}")
            }
        };
        match bound {
            Bound::GrpJobs | Bound::MaxJobs | Bound::MaxJobsPu | Bound::MaxJobsPa => {
                let run = if used == 1 { "job runs" } else { "jobs run" };
                format!("{name}={max} of {owner} is reached: {used} such {run}")
            }
            Bound::GrpSubmit | Bound::MaxSubmit | Bound::MaxSubmitPu | Bound::MaxSubmitPa => {
                format!("{name}={max} of {owner} is reached")
            }
            Bound::GrpTres | Bound::MaxTresPu | Bound::MaxTresPa => format!(
                "{name} of {owner} is {}: {} are held and it needs {} more",
                of(max),
                amount(used),
                amount(asked)
            ),
            Bound::MaxTresPj | Bound::MaxTresPn => {
                let each = if bound == Bound::MaxTresPn {
                    "on each node"
                } else {
                    "per job"
                };
                format!(
                    "{name} of {owner} allows {} {each}, and it asks for {}",
                    of(max),
                    amount(asked)
                )
            }
            Bound::MinTresPj => format!(
                "{name} of {owner} asks of every job at least {}, and it asks for {}",
                of(max),
                amount(asked)
            ),
            Bound::MaxWall if endless => format!(
                "MaxWall of {owner} is {}, and it has no time limit",
                limits::wall(max)
            ),
            Bound::MaxWall => format!(
                "MaxWall of {owner} is {}, and its time limit is {}",
                limits::wall(max),
                limits::wall(asked)
            ),
            Bound::GrpWall => {
                format!("GrpWall of {owner} is {max} minutes, and {used} are used; {waits}")
            }
            Bound::GrpTresMins => format!(
                "{name} of {owner} is {} minutes, and {used} are used; {waits}",
                of(max)
            ),
            Bound::MaxTresMinsPj if endless => format!(
                "{name} of {owner} allows {} minutes per job, and it has no time limit",
                of(max)
            ),
            Bound::MaxTresMinsPj => format!(
                "{name} of {owner} allows {} minutes per job, and it could use {asked}",
                of(max)
            ),
            Bound::GrpTresRunMins | Bound::MaxTresRunMinsPu | Bound::MaxTresRunMinsPa => {
                let running = if used >= u64::from(u32::MAX) {
                    "jobs without a time limit are running".to_owned()
                } else {
                    format!("running jobs have {used} to go")
                };
                format!(
                    "{name} of {owner} is {} minutes: {running} and {}",
                    of(max),
                    adds(asked)
                )
            }
        }
    }
}
