//! A synthetic two-switch PCI tree, with two active IB ports and one RoCE
//! port. Other Ethernet or down ports must never become candidates.
use std::path::{Path, PathBuf};

use super::super::{Topology, found_in};
use crate::meter::Described;

fn write(file: &Path, text: &[u8]) {
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(file, text).unwrap();
}

fn device(sys: &Path, address: &str, bridges: &[(&str, u8)], numa: &str, cpus: &str) -> PathBuf {
    let mut dir = sys.join("devices/pci0000:00");
    for &(bridge, kind) in bridges {
        dir.push(bridge);
        let mut cfg = [0_u8; 256];
        cfg[6] = 16;
        cfg[14] = 1;
        cfg[0x34] = 0x40;
        cfg[0x40] = 0x10;
        cfg[0x42] = kind << 4;
        write(&dir.join("config"), &cfg);
    }
    dir.push(address);
    write(&dir.join("numa_node"), numa.as_bytes());
    write(&dir.join("local_cpulist"), cpus.as_bytes());
    write(
        &dir.join("uevent"),
        format!("PCI_SLOT_NAME={address}\n").as_bytes(),
    );
    let listed = sys.join("bus/pci/devices");
    std::fs::create_dir_all(&listed).unwrap();
    std::os::unix::fs::symlink(&dir, listed.join(address)).unwrap();
    dir
}

fn adapter(sys: &Path, name: &str, dir: &Path, ethernet: bool) {
    let adapter = sys.join("class/infiniband").join(name);
    let port = adapter.join("ports/1");
    write(&port.join("state"), b"4: ACTIVE");
    write(
        &port.join("link_layer"),
        if ethernet { b"Ethernet" } else { b"InfiniBand" },
    );
    std::os::unix::fs::symlink(dir, adapter.join("device")).unwrap();
    if ethernet {
        write(&port.join("gid_attrs/types/3"), b"RoCE v2");
        write(&port.join("gids/3"), b"fe80::4");
    }
    write(&adapter.join("ports/2/state"), b"2: INIT");
    write(&adapter.join("ports/2/link_layer"), b"InfiniBand");
    write(&adapter.join("ports/3/state"), b"4: ACTIVE");
    write(&adapter.join("ports/3/link_layer"), b"Ethernet");
    write(&adapter.join("ports/3/gid_attrs/types/0"), b"RoCE v2");
    write(&adapter.join("ports/3/gids/0"), b"::");
}

/// Physical core positions 0 and 1 have discontiguous CPU numbers.
pub(crate) fn fixture(sys: &Path) -> Topology {
    let mut topology = Topology {
        cores: vec![vec![2, 8], vec![5, 14]],
        domains: [(3, vec![2, 8]), (9, vec![5, 14])].into(),
        ..Topology::default()
    };
    let root = ("0000:00:01.0", 4);
    let first = ("0000:01:00.0", 5);
    let down = ("0000:02:02.0", 6);
    let second = ("0000:04:00.0", 5);
    let beneath = &[root, first, ("0000:02:01.0", 6)];
    device(sys, "0000:03:00.0", beneath, "3", "2,8");
    let far = &[root, first, down, second, ("0000:05:01.0", 6)];
    device(sys, "0000:06:00.0", far, "3", "2,8");
    let a = device(
        sys,
        "0000:07:00.0",
        &[root, first, ("0000:02:03.0", 6)],
        "3",
        "2,8",
    );
    let b = device(
        sys,
        "0000:08:00.0",
        &[root, first, down, second, ("0000:05:02.0", 6)],
        "3",
        "2,8",
    );
    adapter(sys, "mlx5_9", &a, false);
    adapter(sys, "mlx5_0", &b, true);
    let remote = device(sys, "0000:09:00.0", &[("0000:00:07.0", 4)], "9", "5,14");
    adapter(sys, "mlx5_7", &remote, false);
    let files: Vec<PathBuf> = ["/dev/nvidia0", "/dev/nvidia1"].map(PathBuf::from).into();
    let descriptions: Vec<_> = files
        .iter()
        .zip(["0000:03:00.0", "0000:06:00.0"])
        .map(|(file, pci)| Described {
            file: file.clone(),
            pci: pci.to_owned(),
            ..Described::default()
        })
        .collect();
    let (found, _, io) = found_in(sys, &files, &descriptions, &topology);
    topology.note_gpus(&found);
    topology.io = std::sync::Arc::new(io);
    topology
}
