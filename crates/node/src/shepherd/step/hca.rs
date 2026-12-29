//! Optional task-local RDMA selection. Consume only GPUs made visible by
//! the scheduler and CPU IDs in the resolved task mask. Existing application
//! allowlists limit candidates before locality is compared.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::Path;

use purr_core::affinity::Hca;
use purr_core::bits::BitSet;

use crate::env::Env;
use crate::gpu::Gpus;
use crate::hardware::{Topology, rdma};

/// Rank shells inherit the original effective binding.
pub(super) const VARIABLES: [&str; 7] = [
    "PURR_HCA_BIND",
    "PURR_HCA",
    "PURR_HCA_TRANSPORT",
    "PURR_HCA_SOURCE",
    "PURR_HCA_AUTO",
    "NCCL_IB_HCA",
    "UCX_NET_DEVICES",
];

struct Mask {
    entries: Vec<(String, Option<u16>)>,
    excluded: bool,
    exact: bool,
}

impl Mask {
    fn parse(value: &str, nccl: bool) -> io::Result<Self> {
        let malformed =
            || io::Error::other("invalid NCCL_IB_HCA or UCX_NET_DEVICES mask for --hca-bind");
        let excluded = nccl && value.starts_with('^');
        let value = if excluded { &value[1..] } else { value };
        let exact = !nccl || value.starts_with('=');
        let value = if nccl {
            value.strip_prefix('=').unwrap_or(value)
        } else {
            value
        };
        let mut entries = Vec::new();
        for item in value.split(',') {
            let (name, port) = match item.split_once(':') {
                Some((name, p)) => (
                    name,
                    Some(
                        p.parse::<u16>()
                            .ok()
                            .filter(|p| *p > 0)
                            .ok_or_else(malformed)?,
                    ),
                ),
                None => (item, None),
            };
            if name.is_empty()
                || !name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b))
            {
                return Err(malformed());
            }
            entries.push((name.to_owned(), port));
        }
        Ok(Self {
            entries,
            excluded,
            exact,
        })
    }

    fn permits(&self, port: &Hca) -> bool {
        let matched = self.entries.iter().any(|(name, number)| {
            let fits = if self.exact {
                port.name == *name
            } else {
                port.name.starts_with(name)
            };
            fits && number.is_none_or(|n| n == port.port)
        });
        matched != self.excluded
    }
}

/// Eligible active ports shared by all the tasks of this step on this node.
pub(super) struct Policy {
    pub(super) verbose: bool,
    eligible: BTreeMap<String, BTreeSet<u16>>,
    auto: bool,
}

pub(super) struct Binding {
    pub(super) port: String,
    pub(super) source: &'static str,
    transport: &'static str,
    auto: bool,
}

impl Policy {
    pub(super) fn new(
        env: &Env,
        topology: &Topology,
        devices: &Gpus,
        sys: &Path,
    ) -> io::Result<Option<Self>> {
        let verbose = match env.get("PURR_HCA_BIND") {
            None | Some(b"none") => return Ok(None),
            Some(b"closest") => false,
            Some(b"verbose,closest") => true,
            _ => return Err(io::Error::other("unsupported PURR_HCA_BIND value")),
        };
        let variable = |key| {
            env.get(key)
                .map(std::str::from_utf8)
                .transpose()
                .map_err(io::Error::other)
        };
        let nccl = variable("NCCL_IB_HCA")?;
        let ucx = variable("UCX_NET_DEVICES")?.filter(|s| *s != "all");
        // A batch wrapper without user restrictions may have chosen on a
        // different host. Only release a pair that is still exactly ours.
        let inherited = variable("PURR_HCA_AUTO")?.is_some_and(|id| {
            ucx == Some(id) && nccl.and_then(|v| v.strip_prefix('=')) == Some(id)
        });
        let auto = inherited || (nccl.is_none() && ucx.is_none());
        let mut masks = Vec::new();
        if !inherited {
            if let Some(value) = nccl {
                masks.push(Mask::parse(value, true)?);
            }
            if let Some(value) = ucx {
                masks.push(Mask::parse(value, false)?);
            }
        }
        // Recheck active state and attachment at step start. A recycled
        // interface name cannot stand in for a different registered adapter.
        let active = rdma::ports(sys, topology);
        let assigned = devices.allocated_hcas(sys);
        let mut eligible: BTreeMap<String, BTreeSet<u16>> = BTreeMap::new();
        for port in &topology.io.ports {
            if active.contains(port)
                && masks.iter().all(|m| m.permits(port))
                && assigned.as_ref().is_none_or(|set| set.contains(&port.name))
            {
                eligible
                    .entry(port.name.clone())
                    .or_default()
                    .insert(port.port);
            }
        }
        if eligible.is_empty() {
            return Err(io::Error::other(
                "--hca-bind found no allowed active InfiniBand or RoCE port",
            ));
        }
        Ok(Some(Self {
            verbose,
            eligible,
            auto,
        }))
    }

    pub(super) fn bind(
        &self,
        topology: &Topology,
        files: &[&str],
        cpus: &[usize],
    ) -> io::Result<Binding> {
        let cores: BitSet = topology
            .cores
            .iter()
            .enumerate()
            .filter(|(_, threads)| threads.iter().any(|cpu| cpus.contains(cpu)))
            .map(|(i, _)| i)
            .collect();
        let supported = |port: &Hca| {
            self.eligible
                .get(&port.name)
                .is_some_and(|ports| ports.contains(&port.port))
        };
        let port = topology
            .io
            .nearest(files, &cores, supported)
            .ok_or_else(|| {
                io::Error::other("--hca-bind lacks comparable PCIe or CPU locality evidence")
            })?;
        let measured = files
            .iter()
            .filter_map(|f| topology.io.gpus.get(*f))
            .any(|gpu| gpu.distance(&port.endpoint).known());
        Ok(Binding {
            port: port.id(),
            source: if measured { "gpu" } else { "cpu" },
            transport: port.transport.name(),
            auto: self.auto,
        })
    }
}

impl Binding {
    pub(super) fn apply(&self, env: &mut Env) {
        env.set("PURR_HCA", &self.port);
        env.set("PURR_HCA_TRANSPORT", self.transport);
        env.set("PURR_HCA_SOURCE", self.source);
        env.set("NCCL_IB_HCA", format!("={}", self.port));
        env.set("UCX_NET_DEVICES", &self.port);
        if self.auto {
            env.set("PURR_HCA_AUTO", &self.port);
        } else {
            env.unset("PURR_HCA_AUTO");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hardware::rdma::tests_fixture::fixture;

    #[test]
    fn closest_is_explicit_respects_both_masks_and_rechecks_liveness() {
        let dir = tempfile::tempdir().unwrap();
        let sys = dir.path();
        let t = fixture(sys);
        let devices = Gpus::default();
        let mut env = Env::default();
        assert!(Policy::new(&env, &t, &devices, sys).unwrap().is_none());
        env.set("PURR_HCA_BIND", "closest");
        let policy = Policy::new(&env, &t, &devices, sys).unwrap().unwrap();
        let id = |gpu: &str| policy.bind(&t, &[gpu], &[2, 8]).unwrap().port;
        assert_eq!(id("/dev/nvidia0"), "mlx5_9:1");
        assert_eq!(id("/dev/nvidia1"), "mlx5_0:1");
        let fallback = policy.bind(&t, &[], &[14]).unwrap();
        assert_eq!(
            (fallback.port.as_str(), fallback.source),
            ("mlx5_7:1", "cpu")
        );
        assert!(policy.bind(&t, &[], &[1, 3]).is_err());
        let mut bound = env.clone();
        fallback.apply(&mut bound);
        assert_eq!(bound.get("NCCL_IB_HCA"), Some(&b"=mlx5_7:1"[..]));
        assert_eq!(bound.get("UCX_NET_DEVICES"), Some(&b"mlx5_7:1"[..]));
        let next = Policy::new(&bound, &t, &devices, sys).unwrap().unwrap();
        assert_eq!(
            next.bind(&t, &["/dev/nvidia0"], &[2]).unwrap().port,
            "mlx5_9:1"
        );
        env.set("NCCL_IB_HCA", "^=mlx5_9:1");
        env.set("UCX_NET_DEVICES", "mlx5_0:1,mlx5_9:1");
        let only = Policy::new(&env, &t, &devices, sys).unwrap().unwrap();
        assert_eq!(
            only.bind(&t, &["/dev/nvidia0"], &[2]).unwrap().port,
            "mlx5_0:1"
        );
        std::fs::write(sys.join("class/infiniband/mlx5_0/ports/1/state"), "1: DOWN").unwrap();
        assert!(Policy::new(&env, &t, &devices, sys).is_err());
        env.set("NCCL_IB_HCA", "=mlx5_9:0");
        assert!(Policy::new(&env, &t, &devices, sys).is_err());
        env.set("PURR_HCA_BIND", "none");
        assert!(Policy::new(&env, &t, &devices, sys).unwrap().is_none());
    }
}
