//! Local PCI ancestry and active RDMA ports. Only kernel files describe
//! physical paths. Site-provided addresses must resolve to real PCI devices.
//! This discovery is read-only and never configures a link or opens a verbs device.

use std::io::Read;
use std::net::Ipv6Addr;
use std::path::Path;

use purr_core::affinity::{Endpoint, Hca, Transport};
use purr_core::bits::BitSet;

use super::{Topology, is_pci_address, pci_of, place, text};

/// Upper bound on ports advertised per node. Beyond it, fail closed.
const MAX_PORTS: usize = 256;

/// Read the type in the PCI Express Capability of a bridge. Configuration
/// space beyond the fixed header can be unreadable to an unprivileged
/// daemon. A truncated, cyclic or unsupported capability list is unknown.
fn bridge_type(config: &[u8]) -> Option<u8> {
    if config.get(6)? & 0x10 == 0 || config.get(0x0e)? & 0x7f != 1 {
        return None;
    }
    let mut at = usize::from(*config.get(0x34)?);
    let mut visited = 0_u64;
    while (0x40..=0xfc).contains(&at) && at % 4 == 0 {
        let bit = 1_u64 << (at / 4);
        if visited & bit != 0 {
            return None;
        }
        visited |= bit;
        if *config.get(at)? == 0x10 {
            return Some((config.get(at + 2)? >> 4) & 15);
        }
        at = usize::from(*config.get(at + 1)?);
    }
    None
}

fn switches(root: &Path, path: &[String]) -> Option<Vec<String>> {
    let mut location = root.to_owned();
    let mut switches = Vec::new();
    let mut upstream = false;
    for (i, bridge) in path.iter().take(path.len().saturating_sub(1)).enumerate() {
        location.push(bridge);
        let mut config = Vec::new();
        let file = std::fs::File::open(location.join("config")).ok()?;
        file.take(256).read_to_end(&mut config).ok()?;
        match bridge_type(&config)? {
            4 if i == 0 => {} // root port
            5 if !upstream => {
                switches.push(bridge.clone());
                upstream = true;
            }
            6 if upstream => upstream = false,
            _ => return None,
        }
    }
    (!upstream).then_some(switches)
}

fn host_bridge(s: &str) -> bool {
    let Some((domain, bus)) = s.strip_prefix("pci").and_then(|s| s.split_once(':')) else {
        return false;
    };
    (4..=8).contains(&domain.len())
        && bus.len() == 2
        && domain
            .bytes()
            .chain(bus.bytes())
            .all(|b| b.is_ascii_hexdigit())
}

pub(super) fn endpoint(sys: &Path, device: &Path, address: &str, numa: Option<u32>) -> Endpoint {
    let unknown = Endpoint {
        numa,
        ..Endpoint::default()
    };
    let Ok(real) = device.canonicalize() else {
        return unknown;
    };
    let Ok(devices) = sys.join("devices").canonicalize() else {
        return unknown;
    };
    if !real.starts_with(&devices) {
        return unknown;
    }
    let Some(base) = real.ancestors().take_while(|p| *p != devices).find(|p| {
        p.file_name()
            .and_then(|n| n.to_str())
            .is_some_and(host_bridge)
    }) else {
        return unknown;
    };
    let Some(root) = base.file_name().and_then(|s| s.to_str()) else {
        return unknown;
    };
    let Ok(parts) = real.strip_prefix(base) else {
        return unknown;
    };
    let path: Vec<_> = parts
        .iter()
        .map(|s| s.to_string_lossy().into_owned())
        .collect();
    if path.len() > 32
        || path.last().is_none_or(|s| s != address)
        || path.iter().any(|p| !is_pci_address(p))
    {
        return unknown;
    }
    let switches = switches(base, &path);
    Endpoint {
        numa,
        root: Some(root.to_owned()),
        path,
        switches,
    }
}

fn entries(path: &Path) -> impl Iterator<Item = std::fs::DirEntry> {
    std::fs::read_dir(path).into_iter().flatten().flatten()
}

/// Ethernet can also be iWARP. Require an assigned nonzero RoCE GID.
fn roce(port: &Path) -> bool {
    entries(&port.join("gid_attrs/types"))
        .take(4096)
        .any(|kind| {
            let Some(index) = kind
                .file_name()
                .to_str()
                .and_then(|s| s.parse::<u32>().ok())
            else {
                return false;
            };
            let Some(name) = text(&kind.path()) else {
                return false;
            };
            if !matches!(name.as_str(), "RoCE v1" | "RoCE v2" | "IB/RoCE v1") {
                return false;
            }
            let gid = text(&port.join("gids").join(index.to_string()));
            gid.and_then(|s| s.parse::<Ipv6Addr>().ok())
                .is_some_and(|addr| !addr.is_unspecified())
        })
}

fn transport(port: &Path) -> Option<Transport> {
    let state = text(&port.join("state"))?;
    if !matches!(state.split_once(':'),Some((n,name)) if n.trim()=="4" && name.trim()=="ACTIVE") {
        return None;
    }
    match text(&port.join("link_layer"))?.as_str() {
        "InfiniBand" => Some(Transport::InfiniBand),
        "Ethernet" if roce(port) => Some(Transport::Roce),
        _ => None,
    }
}

/// Active ports ordered by verbs name and port, independent of directory order.
pub(crate) fn ports(sys: &Path, topology: &Topology) -> Vec<Hca> {
    let mut ports = Vec::new();
    for adapter in entries(&sys.join("class/infiniband")) {
        let Ok(name) = adapter.file_name().into_string() else {
            continue;
        };
        if name.is_empty()
            || name.len() > 63
            || name.starts_with('.')
            || !name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        {
            continue;
        }
        let device = adapter.path().join("device");
        let address = pci_of(&device).or_else(|| {
            Some(
                device
                    .canonicalize()
                    .ok()?
                    .file_name()?
                    .to_str()?
                    .to_owned(),
            )
        });
        let Some(address) = address.filter(|a| is_pci_address(a)) else {
            continue;
        };
        let location = place(sys, &address);
        let cores: BitSet = location.cores(topology);
        if location.endpoint.path.is_empty() && cores.is_empty() {
            continue;
        }
        for entry in entries(&adapter.path().join("ports")) {
            let Some(port) = entry
                .file_name()
                .to_str()
                .and_then(|s| s.parse::<u16>().ok())
                .filter(|n| *n > 0)
            else {
                continue;
            };
            if entry.file_name() != port.to_string().as_str() {
                continue;
            }
            let Some(transport) = transport(&entry.path()) else {
                continue;
            };
            if ports.len() == MAX_PORTS {
                return Vec::new();
            }
            ports.push(Hca {
                name: name.clone(),
                port,
                transport,
                endpoint: location.endpoint.clone(),
                cores: cores.clone(),
            });
        }
    }
    ports.sort_unstable_by(|a, b| (&a.name, a.port).cmp(&(&b.name, b.port)));
    ports
}

#[cfg(test)]
pub(crate) mod tests_fixture;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn active_rdma_and_exact_switch_paths_are_discovered() {
        let dir = tempfile::tempdir().unwrap();
        let t = super::tests_fixture::fixture(dir.path());
        let io = &t.io;
        assert_eq!(
            io.ports.iter().map(Hca::id).collect::<Vec<_>>(),
            ["mlx5_0:1", "mlx5_7:1", "mlx5_9:1"]
        );
        assert_eq!(io.ports[0].transport, Transport::Roce);
        assert_eq!(io.ports[1].transport, Transport::InfiniBand);
        let first = &io.gpus["/dev/nvidia0"];
        let close = first.distance(&io.ports[2].endpoint);
        assert_eq!(
            (close.switches, close.edges, close.same_numa),
            (Some(1), Some(4), Some(true))
        );
        let far = first.distance(&io.ports[0].endpoint);
        assert_eq!((far.switches, far.edges), (Some(2), Some(6)));
        assert!(close.cost() < far.cost());
        let selected = io
            .nearest(&["/dev/nvidia0"], &BitSet::first(2), |_| true)
            .unwrap();
        assert_eq!(selected.name, "mlx5_9");
        let config = dir.path().join("devices/pci0000:00/0000:00:01.0/config");
        std::fs::write(config, [0_u8; 64]).unwrap();
        let partial = place(dir.path(), "0000:03:00.0");
        let got = partial.endpoint.distance(&io.ports[2].endpoint);
        assert_eq!((got.switches, got.edges), (None, Some(4)));
        std::fs::write(
            dir.path().join("class/infiniband/mlx5_0/ports/1/gids/3"),
            "::",
        )
        .unwrap();
        assert_eq!(ports(dir.path(), &t).len(), 2);
    }

    #[test]
    fn malformed_or_truncated_capabilities_give_no_switch_count() {
        let mut config = [0_u8; 256];
        config[6] = 0x10;
        config[0xe] = 1;
        config[0x34] = 0x40;
        config[0x40] = 1;
        config[0x41] = 0x44;
        config[0x44] = 0x10;
        config[0x46] = 0x51;
        assert_eq!(bridge_type(&config), Some(5));
        assert_eq!(bridge_type(&config[..64]), None);
        config[0x44] = 1;
        config[0x45] = 0x40;
        assert_eq!(bridge_type(&config), None);
    }
}
