//! Content identity for controller-side comparisons after site policy.

use purr_core::msg::Hardware;
use purr_core::spec::JobSpec;
use sha2::{Digest, Sha256};
use std::fmt::Write as _;

// GUARDRAIL-ALLOW(DESIGN-STRINGLY-ERR): owner=API-DESIGN reason=preserves cross-crate Result<_, String> error contract
/// Include the actual program, argument vector, effective exported bytes,
/// launch shape and registered hardware. Omit controller bookkeeping,
/// connection state and text such as the literal submission command.
///
/// # Errors
/// Returns an error if serializing the job metadata or OCI bundle descriptor fails.
pub fn identity(
    spec: &JobSpec,
    script: &[u8],
    env: &[u8],
    hardware: Option<&Hardware>,
    opened: Option<purr_core::time::Time>,
) -> Result<String, String> {
    let program = (
        &spec.kind,
        &spec.name,
        &spec.cwd,
        &spec.argv,
        &spec.script_path,
        &spec.submit_host,
        &spec.stdio,
        &spec.tasks,
        spec.umask,
        &spec.rlimits,
        &spec.scope,
        &spec.account,
        &spec.qos,
    );
    let shape = (
        &spec.partitions,
        &spec.res,
        spec.limit,
        &spec.array,
        spec.throwaway,
        spec.save_and_yield,
        spec.tied,
    );
    let actual = hardware.map(|h| {
        (
            &h.arch,
            &h.cpu,
            &h.os,
            h.sockets,
            h.cores_per_socket,
            h.threads_per_core,
            h.mem_mb,
            &h.gpus,
            &h.gpu_driver,
            &h.enforcement,
        )
    });
    let labels: Vec<_> = spec
        .labels
        .iter()
        .filter(|l| !l.0.starts_with("purr.") && l.0 != "rerun")
        .collect();
    let encoded = crate::wire::to_vec(&(program, shape, actual, labels, opened))
        .map_err(|e| e.to_string())?;
    let mut hash = Sha256::new();
    if let Some(bundle) = &spec.oci {
        // Advisory hints may compare the same named OCI workload. Its
        // mutable filesystem cannot authorize an automatic reduction.
        hash.update(b"purr size oci v1\0");
        let descriptor = crate::wire::to_vec(bundle).map_err(|e| e.to_string())?;
        hash.update((descriptor.len() as u64).to_le_bytes());
        hash.update(&descriptor);
    } else {
        hash.update(b"purr size v1\0");
    }
    for part in [encoded.as_slice(), script, env] {
        hash.update((part.len() as u64).to_le_bytes());
        hash.update(part);
    }
    let mut out = String::with_capacity(64);
    for byte in hash.finalize() {
        let _ = write!(out, "{byte:02x}");
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oci_advice_is_separate_from_host_and_other_bundle_histories() {
        let key = |path, id| {
            let job = JobSpec {
                oci: purr_core::oci::Bundle::parse(path, id).unwrap(),
                ..JobSpec::default()
            };
            identity(&job, b"job", b"env", None, None).unwrap()
        };
        let a = key(Some("/images/a"), None);
        assert_ne!(key(None, None), a);
        assert_ne!(key(Some("/images/b"), None), a);
        assert_ne!(key(Some("/images/a"), Some("trial")), a);
        assert_eq!(key(Some("/images/a"), None), a);
    }

    #[test]
    fn no_reuse_across_arguments_architecture_request_or_environment() {
        let mut spec = JobSpec::default();
        let mut node = Hardware {
            arch: "x86_64".into(),
            ..Hardware::default()
        };
        let original = identity(&spec, b"ab", b"c", Some(&node), None).unwrap();
        assert_ne!(
            identity(&spec, b"a", b"bc", Some(&node), None).unwrap(),
            original
        );
        assert_ne!(
            identity(
                &spec,
                b"ab",
                b"c",
                Some(&node),
                Some(purr_core::time::Time(1))
            )
            .unwrap(),
            original
        );
        spec.submit_line = "only presentation changed".into();
        spec.labels
            .push(("purr.program.v1".into(), "dynamic".into()));
        assert_eq!(
            identity(&spec, b"ab", b"c", Some(&node), None).unwrap(),
            original
        );
        node.arch = "aarch64".into();
        assert_ne!(
            identity(&spec, b"ab", b"c", Some(&node), None).unwrap(),
            original
        );
        node.arch = "x86_64".into();
        spec.argv = vec!["other".into()];
        assert_ne!(
            identity(&spec, b"ab", b"c", Some(&node), None).unwrap(),
            original
        );
        spec.argv.clear();
        spec.res.cpus_per_task = Some(12);
        assert_ne!(
            identity(&spec, b"ab", b"c", Some(&node), None).unwrap(),
            original
        );
    }
}
