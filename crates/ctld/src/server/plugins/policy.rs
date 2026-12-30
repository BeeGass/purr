//! Integer-only inputs. Neither the general plugin JSON nor a serialized
//! job is on this path. In particular no names, paths or labels enter it.

use purr_core::job::{Job, JobState};
use purr_core::machine::Core;
use purr_core::msg::JobChange;
use purr_core::plugin::{MAX_CANDIDATES, Permit, Profile};
use purr_core::spec::{JobKind, JobSpec, MemReq, Per};
use purr_plugin::policy::Packet;

use crate::plugins::{Subject, Waiting};

fn signed(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

fn describe(
    core: &Core,
    spec: &JobSpec,
    op: i64,
    actor: u32,
    job: Option<&Job>,
    changes: &[JobChange],
) -> Packet {
    let r = &spec.res;
    let (mem_kind, mem) = match r.mem {
        None => (0, 0),
        Some(MemReq::PerNode(m)) => (1, signed(m)),
        Some(MemReq::PerCpu(m)) => (2, signed(m)),
        Some(MemReq::PerGpu(m)) => (3, signed(m)),
        Some(MemReq::WholeNode) => (4, 0),
    };
    let gpus = |per| {
        r.gres
            .iter()
            .filter(|g| g.kind == "gpu" && g.per == per)
            .map(|g| i64::from(g.count))
            .fold(0, i64::saturating_add)
    };
    let capacity = r.budget();
    let requested = spec.array.as_ref().map_or(1, |a| {
        a.ranges
            .iter()
            .map(|range| i64::from(range.last.saturating_sub(range.first) / range.step.max(1)) + 1)
            .fold(0, i64::saturating_add)
    });
    let mut partition = &spec.partitions;
    let mut limit = job.map(|j| j.limit).or(spec.limit);
    let mut mask = 0;
    let mut exclusive = r.exclusive;
    for change in changes {
        mask |= match change {
            JobChange::Limit(l) => {
                limit = Some(*l);
                1
            }
            JobChange::Partitions(p) => {
                partition = p;
                2
            }
            JobChange::Priority(_) | JobChange::Nice(_) => 4,
            JobChange::Account { .. } | JobChange::Qos(_) => 8,
            JobChange::Specialization(_) => {
                exclusive = true;
                16
            }
            JobChange::Reservation(_)
            | JobChange::Licenses(_)
            | JobChange::Switches(_)
            | JobChange::NumNodes { .. } => 16,
            JobChange::Begin(_) | JobChange::Deadline(_) | JobChange::Dependency(_) => 32,
            JobChange::Requeue(_) | JobChange::Throttle(_) => 64,
            JobChange::Name(_) | JobChange::Comment(_) | JobChange::Outcome(_) => 128,
        };
    }
    let part = match partition.as_slice() {
        [] => 0,
        [name] => core.state().part(name).map_or(-1, |p| i64::from(p.0) + 1),
        _ => -2, // exhaustive-ok: slice length match (2+ partitions)
    };
    let alloc = job.and_then(|j| j.alloc.as_ref());
    let used = job
        .filter(|_| op == 3)
        .map_or_else(Default::default, |j| j.usage);
    let mut words = [
        op,
        i64::from(spec.cred.uid),
        i64::from(actor),
        match spec.kind {
            JobKind::Batch => 1,
            JobKind::Run => 2,
            JobKind::Alloc => 3,
        },
        job.map_or(0, |j| i64::from(j.id.0)),
        job.map_or(0, |j| i64::from(j.attempt)),
        0,
        i64::from(r.min_nodes),
        r.max_nodes.map_or(0, i64::from),
        r.ntasks.map_or(0, i64::from),
        r.cpus_per_task.map_or(0, i64::from),
        mem_kind,
        mem,
        gpus(Per::Job),
        gpus(Per::Node),
        gpus(Per::Task),
        i64::from(exclusive),
        limit.map_or(-1, |s| s.0),
        i64::from(capacity.watts),
        i64::from(capacity.io_mibps),
        i64::from(capacity.network_mbps),
        requested,
        part,
        mask,
        0,
        0,
        signed(used.user_us.saturating_add(used.sys_us)),
        signed(used.gpu_us),
        signed(used.max_rss_kb),
        alloc.map_or(0, |a| i64::from(a.cpus())),
        alloc.map_or(0, |a| signed(a.nodes.len() as u64)),
        0,
    ];
    if let Some(job) = job.filter(|_| op == 3) {
        words[24] = job.exit.code.into();
        words[25] = job.exit.signal.into();
        words[31] = i64::from(job.state == JobState::Completed);
    }
    Packet(words)
}

pub(super) fn projected(core: &Core, waiting: &Waiting) -> Option<Packet> {
    let uid = waiting.caller.cred.uid;
    match &waiting.subject {
        Subject::Submit { job, test, .. } => {
            let mut packet = describe(core, &job.spec, 1, uid, None, &[]);
            packet.0[6] = i64::from(*test);
            Some(packet)
        }
        Subject::Modify { job, changes, jobs } => {
            let record = core.state().jobs.get(*job)?;
            if record.end.is_some() || !core.may_touch(&waiting.caller, record) {
                return None;
            }
            // Conventional plugins see a representative. A decision for one
            // job must never authorize changes to the rest of an array.
            if crate::query::pick(core.state(), std::slice::from_ref(jobs)).len() != 1 {
                return None;
            }
            Some(describe(core, &record.spec, 2, uid, Some(record), changes))
        }
        Subject::Account(packet) => Some(**packet),
    }
}

/// Computed on configuration change. The node registry never reuses an ID.
pub(super) fn roster(core: &Core) -> Vec<Permit> {
    if core.config().nodes.len() > MAX_CANDIDATES {
        return Vec::new();
    }
    core.state()
        .node_names
        .iter()
        .enumerate()
        .filter_map(|(index, _)| {
            let node = purr_core::ids::NodeIdx(index as u32);
            Some(Permit {
                node,
                profile: Profile::of(core.node_config(node)?),
            })
        })
        .collect()
}

pub(super) fn question(core: &Core, waiting: &mut Waiting, roster: Option<&[Permit]>) -> String {
    let Some(packet) = projected(core, waiting) else {
        return String::new();
    };
    if waiting
        .checked
        .as_deref()
        .is_some_and(|earlier| earlier != &packet)
    {
        return String::new();
    }
    waiting.checked = Some(Box::new(packet));
    if let Some(roster) = roster {
        let Subject::Submit { job, .. } = &mut waiting.subject else {
            return String::new();
        };
        if job.spec.res.policy_nodes().is_none() {
            job.spec
                .res
                .set_extras(|extras| extras.policy_nodes = Some(roster.to_vec()));
        }
        let pending = job.spec.res.policy_nodes().unwrap_or_default();
        return purr_plugin::policy::filter::Batch::new(packet, pending)
            .map_or_else(String::new, |b| b.line());
    }
    packet.line()
}

pub(super) fn accounting(core: &Core, job: &Job) -> Packet {
    describe(core, &job.spec, 3, job.spec.cred.uid, Some(job), &[])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn specialization_update_is_an_exclusive_resource_change_before_approval() {
        let core = Core::new(
            purr_core::cluster::ClusterConfig::default(),
            purr_core::state::State::default(),
            purr_core::time::Time(0),
        );
        let change = JobChange::Specialization(purr_core::specialization::Request::Cores(0));
        let packet = describe(&core, &JobSpec::default(), 2, 1000, None, &[change]);
        assert_eq!((packet.0[16], packet.0[23]), (1, 16));
    }
}
