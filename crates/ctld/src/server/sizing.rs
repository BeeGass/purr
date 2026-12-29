//! Called on the controller thread immediately before local admission.
//! Historical results cannot be supplied by a submitting client.

use crate::plugins::job::Submission;
use purr_core::machine::{Caller, Core};
use purr_core::sizing::{RECEIPT, REQUEST};
use purr_core::spec::{JobKind, MemReq};
use purr_core::time::Time;
use std::fmt::Write as _;

pub(super) fn prepare(
    core: &Core,
    store: &purr_store::Store,
    caller: &Caller,
    job: &mut Submission,
    now: Time,
) -> Result<Option<String>, String> {
    let spec = &mut job.spec;
    let mut labels = spec
        .labels
        .iter()
        .filter(|l| l.0 == REQUEST || l.0 == RECEIPT);
    let Some((name, request)) = labels.next() else {
        return Ok(None);
    };
    if name != REQUEST
        || labels.next().is_some()
        || spec.kind != JobKind::Batch
        || spec.content_key().is_some()
    {
        return Err("invalid or duplicate sizing request".into());
    }
    let asked = match spec.res.mem {
        Some(MemReq::PerNode(mb)) => mb,
        _ => 0,
    };
    let floor = if request == "hint" {
        None
    } else {
        let (original, floor) = request
            .strip_prefix("auto/")
            .and_then(|v| v.split_once('/'))
            .ok_or("invalid memory sizing request")?;
        let floor = floor.parse::<u64>().map_err(|_| "invalid memory floor")?;
        if floor == 0
            || floor > asked
            || original.parse::<u64>() != Ok(asked)
            || spec.res.max_nodes != Some(1)
            || spec.res.nodelist.len() != 1
            || spec.partitions.len() != 1
            || spec.key.is_some()
            || spec.scope.is_some()
            || caller.scope.is_some()
            || caller.scoped_token
            || spec.array.is_some()
            || spec.tied
            || spec.save_and_yield
        {
            return Err(
                "memory sizing requires a matching single-node batch template and explicit floor"
                    .into(),
            );
        }
        Some(floor)
    };
    spec.labels.retain(|l| l.0 != REQUEST);
    if floor.is_some() && spec.oci.is_some() {
        // Even an identical path and ID can name a different rootfs on
        // the next launch. No reduction and no sample receipt in this case.
        return Ok(Some(
            "sizing: unchanged, the OCI bundle has no immutable execution identity".into(),
        ));
    }
    let state = core.state();
    let site = match spec.res.nodelist.as_slice() {
        [name] => state.node(name),
        [] if core.config().nodes.len() == 1 => state.node(&core.config().nodes[0].name),
        _ => None,
    };
    let registered = site
        .filter(|&id| core.link(id).is_some_and(|l| l.conn.is_some()))
        .and_then(|id| state.nodes.get(id.idx()));
    let hardware = registered.and_then(|node| node.hardware.as_deref());
    let gpu = spec
        .res
        .gres
        .iter()
        .any(|g| matches!(g.kind.as_str(), "gpu" | "shard"));
    if floor.is_some()
        && (!core.config().params.select_memory
            || hardware.is_none_or(|h| {
                h.arch.is_empty()
                    || h.cpu.is_empty()
                    || h.os.is_empty()
                    || !h.enforcement.memory
                    || gpu
                        && (h.gpus.is_empty()
                            || h.gpu_driver.is_empty()
                            || h.gpus.iter().any(|g| g.model.is_empty() || g.mem_mb == 0))
            }))
    {
        return Ok(Some(
            "sizing: unchanged, registered hardware or cgroup memory enforcement is unavailable"
                .into(),
        ));
    }
    let script = job
        .script
        .as_deref()
        .ok_or("a sizing request needs a batch script")?;
    let epoch = spec
        .scope
        .as_ref()
        .and_then(|path| state.scopes.get(caller.cred.uid, path))
        .map(|s| s.opened);
    if spec.scope.is_some() && epoch.is_none() {
        return Ok(Some("sizing: unchanged, unknown scope generation".into()));
    }
    // Use the store's opaque, controller-local content identifiers. Neither
    // an environment value nor its standalone checksum goes into a label.
    let source = store.preview_blob(script);
    let variables = store.preview_blob(&job.env);
    let key = purr_net::sizing::identity(spec, &source.0, &variables.0, hardware, epoch)?;
    let advice = state
        .sizing
        .advise(caller.cred.uid, &key, now, asked, floor);
    let seen = registered.and_then(|node| node.seen).map_or(-1, |t| t.0);
    spec.labels.push((
        RECEIPT.into(),
        format!("{key}/{asked}/{}/{seen}", floor.unwrap_or(0)),
    ));
    if let Some(mb) = advice.reduced {
        spec.res.mem = Some(MemReq::PerNode(mb));
    }
    if !purr_net::encode_within(spec, &mut Vec::new(), 1 << 20) {
        return Err("sizing receipt exceeds the job description limit".into());
    }
    let mut note = advice.note;
    if asked > 0 {
        let _ = write!(note, ", request {asked} MiB");
    }
    if let Some(limit) = spec.limit.filter(|t| !t.is_unlimited()) {
        let _ = write!(note, ", time limit {} ms", limit.0);
    }
    if gpu && let Some(h) = hardware {
        let capacity = h.gpus.iter().filter(|g| g.mem_mb > 0).map(|g| g.mem_mb);
        if let (Some(small), Some(large)) = (capacity.clone().min(), capacity.max()) {
            let _ = write!(note, ", registered GPUs {small}–{large} MiB per device");
        }
    }
    Ok(Some(note))
}

#[cfg(test)]
mod tests {
    use super::*;
    use purr_core::spec::{Cred, JobSpec};

    #[test]
    fn mutable_oci_bundles_keep_requested_memory_and_cannot_train_automatic_sizing() {
        let dir = tempfile::tempdir().unwrap();
        let (store, state) =
            purr_store::Store::open(dir.path(), purr_store::Options::default(), || {}).unwrap();
        let core = Core::new(purr_core::cluster::ClusterConfig::default(), state, Time(0));
        let caller = Caller::from(Cred {
            uid: 1001,
            gid: 1001,
            ..Cred::default()
        });
        let mut spec = JobSpec {
            oci: purr_core::oci::Bundle::parse(Some("/images/work"), None).unwrap(),
            partitions: vec!["main".into()],
            labels: vec![(REQUEST.into(), "auto/1024/128".into())],
            ..JobSpec::default()
        };
        spec.res.mem = Some(MemReq::PerNode(1024));
        spec.res.nodelist.push("n1".into());
        spec.res.max_nodes = Some(1);
        let mut job = Submission {
            spec: Box::new(spec),
            script: Some(b"job".to_vec()),
            env: vec![],
        };
        let reason = prepare(&core, &store, &caller, &mut job, Time(0))
            .unwrap()
            .unwrap();
        assert!(reason.contains("OCI bundle"));
        assert_eq!(job.spec.res.mem, Some(MemReq::PerNode(1024)));
        assert_eq!(job.spec.labels, []);
        job.spec.labels.push((REQUEST.into(), "hint".into()));
        prepare(&core, &store, &caller, &mut job, Time(0)).unwrap();
        assert_eq!(job.spec.labels.len(), 1);
        assert_eq!(job.spec.labels[0].0, RECEIPT);
        assert_eq!(job.spec.res.mem, Some(MemReq::PerNode(1024)));
    }
}
