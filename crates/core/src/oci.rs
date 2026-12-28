//! OCI requests carry names only. The privileged scheduler and shepherd
//! must never resolve or read a submitted bundle path.
use serde::{Deserialize, Serialize};

use crate::cluster::NodeParams;
use crate::spec::{BUNDLE_LABEL, JobSpec};

/// The user-visible name of one rootless OCI bundle.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Bundle {
    /// Absolute path on the execution nodes.
    pub path: String,
    /// Optional runtime name in the task's own state directory.
    pub id: Option<String>,
}

/// Syntax only. A lookup or canonicalization here would use the wrong credentials.
#[must_use]
pub fn absolute(path: &str) -> bool {
    path.len() <= 4096
        && path.starts_with('/')
        && !path.chars().any(char::is_control)
        && path[1..].split('/').all(|p| !matches!(p, "" | "." | ".."))
}

impl Bundle {
    /// A container ID cannot select a running container or supply a path.
    ///
    /// # Errors
    /// Returns an error if `id` is set without `path`, or if the bundle path or container ID is invalid.
    // GUARDRAIL-ALLOW(DESIGN-STRINGLY-ERR): owner=API-DESIGN reason=preserves cross-crate Result<_, &'static str> contract
    pub fn parse(path: Option<&str>, id: Option<&str>) -> Result<Option<Self>, &'static str> {
        let Some(path) = path else {
            return if id.is_some() {
                Err("--container-id requires --container")
            } else {
                Ok(None)
            };
        };
        let bundle = Self {
            path: path.to_owned(),
            id: id.map(str::to_owned),
        };
        bundle.validate()?;
        Ok(Some(bundle))
    }

    /// Recheck input supplied over the wire.
    ///
    /// # Errors
    /// Returns an error if the bundle path is not normalized absolute syntax or the container ID has invalid length or characters.
    // GUARDRAIL-ALLOW(DESIGN-STRINGLY-ERR): owner=API-DESIGN reason=preserves cross-crate Result<_, &'static str> contract
    pub fn validate(&self) -> Result<(), &'static str> {
        if !absolute(&self.path) {
            return Err(
                "--container needs an absolute bundle directory without dot or empty components",
            );
        }
        if self.id.as_deref().is_some_and(|s| {
            s.len() > 64
                || !s.as_bytes().first().is_some_and(u8::is_ascii_alphanumeric)
                || !s
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
        }) {
            return Err(
                "invalid --container-id, use a name of up to 64 letters, digits, dots, underscores or hyphens",
            );
        }
        Ok(())
    }

    /// A rootless CPU workload has a narrower execution contract than a
    /// general job. Both the controller and the launching node check it.
    ///
    /// # Errors
    /// Returns an error if the bundle is invalid, OCI execution is disabled, credentials are privileged, constraints are missing, or incompatible job/node features are requested.
    // GUARDRAIL-ALLOW(DESIGN-STRINGLY-ERR): owner=API-DESIGN reason=preserves cross-crate Result<_, &'static str> contract
    pub fn admit(&self, spec: &JobSpec, node: &NodeParams) -> Result<(), &'static str> {
        self.validate()?;
        if node
            .oci_runtime
            .as_deref()
            .is_none_or(|path| !absolute(path))
        {
            return Err("rootless OCI execution is disabled (OciRuntime)");
        }
        if matches!(spec.cred.uid, 0 | u32::MAX)
            || matches!(spec.cred.gid, 0 | u32::MAX)
            || spec.cred.groups.contains(&0)
        {
            return Err("OCI requires a non-root job owner and group");
        }
        if !node.constrain_cores || !node.constrain_ram {
            return Err("OCI requires ConstrainCores=yes and ConstrainRAMSpace=yes");
        }
        if spec.throwaway
            || spec.tenant.is_some()
            || spec.res.required_tenant().is_some()
            || spec.tied
            || spec.group.is_some()
            || spec.service.is_some()
            || spec.dispatch.is_some()
            || spec.save_and_yield
            || spec.scope.is_some()
            || spec.res.hardware_profile().is_some()
            || spec
                .labels
                .iter()
                .any(|(key, _)| key == BUNDLE_LABEL || key == "purr.inputs.v1")
            || spec
                .argv
                .windows(2)
                .any(|pair| pair[0] == "pool" && matches!(pair[1].as_str(), "_worker" | "_launch"))
        {
            return Err(
                "OCI cannot combine with a tenant, pool, scoped, staged, coordinated or hardware-managed job",
            );
        }
        if node.task_prolog.is_some()
            || node.task_epilog.is_some()
            || !node.plugins.is_empty()
            || spec.tasks.pty.is_some()
            || !spec.res.gres.is_empty()
            || spec.res.gpu_consent().is_some()
        {
            return Err("OCI requires CPU-only tasks without task hooks, terminal or node plugins");
        }
        Ok(())
    }
}
