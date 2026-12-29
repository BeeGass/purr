//! Tests of how CPUs and GPUs are read from made-up trees of sysfs, and from this machine.

use super::*;

fn write(path: PathBuf, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, format!("{text}\n")).unwrap();
}

fn list(cpus: &[usize]) -> String {
    cpus.iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(",")
}

/// An invented machine: the CPUs of each core, and for every socket and cache group the
/// cores in it.
struct Machine {
    sockets: Vec<Vec<Vec<usize>>>,
    caches: Vec<Vec<usize>>,
    online: String,
}

impl Machine {
    fn sys(&self) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("devices/system/cpu");
        write(base.join("online"), &self.online);
        for (socket, cores) in self.sockets.iter().enumerate() {
            for core in cores {
                for &cpu in core {
                    let at = base.join(format!("cpu{cpu}"));
                    write(at.join("topology/physical_package_id"), &socket.to_string());
                    write(at.join("topology/thread_siblings_list"), &list(core));
                }
            }
        }
        for group in &self.caches {
            for &cpu in group {
                let at = base.join(format!("cpu{cpu}/cache"));
                write(at.join("index0/level"), "1");
                write(at.join("index0/type"), "Instruction");
                write(at.join("index0/shared_cpu_list"), &cpu.to_string());
                write(at.join("index3/level"), "3");
                write(at.join("index3/type"), "Unified");
                write(at.join("index3/shared_cpu_list"), &list(group));
            }
        }
        dir
    }

    fn read(&self, allowed: &[usize]) -> Topology {
        topology(self.sys().path(), allowed)
    }
}

fn set(of: &[usize]) -> BitSet {
    of.iter().copied().collect()
}

/// Two sockets of four cores with two threads; siblings are numbered far apart.
fn two_sockets() -> Machine {
    let socket = |first: usize| {
        (first..first + 4)
            .map(|c| vec![c, c + 8])
            .collect::<Vec<_>>()
    };
    Machine {
        sockets: vec![socket(0), socket(4)],
        caches: vec![
            vec![0, 1, 2, 3, 8, 9, 10, 11],
            vec![4, 5, 6, 7, 12, 13, 14, 15],
        ],
        online: "0-15".into(),
    }
}

#[test]
fn sockets_siblings_and_caches_are_read() {
    let t = two_sockets().read(&[]);
    assert_eq!((t.sockets, t.cores_per_socket, t.threads), (2, 4, 2));
    assert_eq!(t.cores[1], [1, 9]);
    assert_eq!(t.cores[5], [5, 13]);
    assert_eq!(t.caches, [set(&[0, 1, 2, 3]), set(&[4, 5, 6, 7])]);
    assert_eq!(t.cpus_of(&set(&[1, 5]), 4, SelectBy::Core), [1, 5, 9, 13]);
    // Fewer threads per core configured than there are: different cores first.
    assert_eq!(t.cpus_of(&set(&[0, 1, 9]), 3, SelectBy::Core), [0, 1, 9]);
    // Threads as positions, numbered core by core.
    assert_eq!(t.cpus_of(&set(&[0, 1, 2]), 3, SelectBy::Cpu), [0, 1, 8]);
}

#[test]
fn kernel_numa_ids_and_package_ids_survive_an_asymmetric_cpuset() {
    let dir = two_sockets().sys();
    let nodes = dir.path().join("devices/system/node");
    write(nodes.join("node2/cpulist"), "0,1,8,9");
    write(nodes.join("node7/cpulist"), "2,3,10,11");
    write(nodes.join("node9/cpulist"), "4-7,12-15");
    let topo = topology(dir.path(), &[1, 3, 4, 5, 12]);
    assert_eq!(topo.sockets, 1);
    assert_eq!(topo.packages, [(0, vec![1, 3]), (1, vec![4, 12, 5])].into());
    assert_eq!(
        topo.domains,
        [(2, vec![1]), (7, vec![3]), (9, vec![4, 5, 12])].into()
    );
    let flat = two_sockets().read(&[2, 4]);
    assert_eq!(flat.domains, flat.packages, "sockets without NUMA");
}

#[test]
fn more_than_64_cores_without_smt_or_cache_information() {
    let cores = (0..192).map(|c| vec![c]).collect();
    let machine = Machine {
        sockets: vec![cores],
        caches: Vec::new(),
        online: "0-191".into(),
    };
    let t = machine.read(&[]);
    assert_eq!((t.sockets, t.cores_per_socket, t.threads), (1, 192, 1));
    assert_eq!(t.caches, []);
    assert_eq!(t.cpus_of(&set(&[70, 191]), 2, SelectBy::Core), [70, 191]);
}

#[test]
fn offline_and_forbidden_cpus_are_left_out() {
    let mut machine = two_sockets();
    machine.online = "0-3,5-11,13-15".into();
    let t = machine.read(&[]);
    // Core 4 lost both threads; the second socket is now smaller than the first.
    assert_eq!((t.sockets, t.cores_per_socket, t.threads), (1, 7, 2));
    assert_eq!(t.cores[4], [5, 13]);
    assert_eq!(t.caches, [set(&[0, 1, 2, 3]), set(&[4, 5, 6])]);
    // A container that may use two threads of one core and one of another.
    let t = two_sockets().read(&[2, 10, 3]);
    assert_eq!((t.sockets, t.cores_per_socket, t.threads), (1, 3, 1));
    assert_eq!(t.cores, [vec![2], vec![10], vec![3]]);
    assert_eq!(t.caches, [set(&[0, 1, 2])]);
}

#[test]
fn cores_of_different_sizes_are_counted_by_cpu() {
    // Two cores with two threads and four without.
    let mut cores = vec![vec![0, 1], vec![2, 3]];
    cores.extend((4..8).map(|c| vec![c]));
    let machine = Machine {
        sockets: vec![cores],
        caches: vec![vec![0, 1, 2, 3], vec![4, 5, 6, 7]],
        online: "0-7".into(),
    };
    let t = machine.read(&[]);
    let cpus = u32::from(t.sockets) * u32::from(t.cores_per_socket) * u32::from(t.threads);
    assert_eq!(cpus, 8, "what is reported is what there is");
    assert_eq!(t.caches, [set(&[0, 1, 2, 3]), set(&[4, 5, 6, 7])]);
    assert_eq!(t.cpus_of(&set(&[1, 6]), 2, SelectBy::Core), [1, 6]);
    // A configuration with two threads per core still gets two CPUs per position.
    assert_eq!(t.cpus_of(&set(&[1, 3]), 4, SelectBy::Core), [2, 3, 6, 7]);
}

#[test]
fn gpu_files_are_found_by_kind() {
    let dir = tempfile::tempdir().unwrap();
    let (dev, sys) = (dir.path().join("dev"), dir.path().join("sys"));
    for name in ["nvidia10", "nvidia2", "nvidiactl", "nvidia-uvm", "null"] {
        write(dev.join(name), "");
    }
    let found = gpus_in(&dev, &sys);
    assert_eq!(found, [dev.join("nvidia2"), dev.join("nvidia10")]);

    let dev = dir.path().join("dev2");
    write(dev.join("null"), "");
    assert_eq!(gpus_in(&dev, &sys), Vec::<PathBuf>::new());
    for (node, vendor) in [("renderD128", "0x8086"), ("renderD129", "0x1002")] {
        write(
            sys.join("class/drm").join(node).join("device/vendor"),
            vendor,
        );
    }
    assert_eq!(gpus_in(&dev, &sys), [dev.join("dri/renderD129")]);
    write(dev.join("nvidia0"), "");
    assert_eq!(
        gpus_in(&dev, &sys),
        [dev.join("nvidia0"), dev.join("dri/renderD129")]
    );
}

/// A PCI device below these bridges of a root complex, on a node and next to CPUs.
fn pci(sys: &Path, root: &str, bridges: &[&str], node: &str, cpus: &str) {
    let real = bridges
        .iter()
        .fold(sys.join("devices").join(root), |path, b| path.join(b));
    write(real.join("numa_node"), node);
    write(real.join("local_cpulist"), cpus);
    let listed = sys.join("bus/pci/devices");
    std::fs::create_dir_all(&listed).unwrap();
    std::os::unix::fs::symlink(&real, listed.join(bridges.last().unwrap())).unwrap();
}

#[test]
fn gpus_are_placed_by_links_bridges_and_nodes() {
    let dir = tempfile::tempdir().unwrap();
    let sys = dir.path();
    let near = ("pci0000:00", "0", "0-3,8-11");
    // Two behind one switch, one more on their node, one on the other node.
    for port in [
        ["0000:02:00.0", "0000:03:00.0"],
        ["0000:02:01.0", "0000:04:00.0"],
    ] {
        let chain = ["0000:00:01.1", "0000:01:00.0", port[0], port[1]];
        pci(sys, near.0, &chain, near.1, near.2);
    }
    pci(
        sys,
        near.0,
        &["0000:00:02.0", "0000:05:00.0"],
        near.1,
        near.2,
    );
    let far = ["0000:80:01.1", "0000:81:00.0"];
    pci(sys, "pci0000:80", &far, "1", "4-7,12-15");
    let files: Vec<PathBuf> = (0..5).map(|n| format!("/dev/nvidia{n}").into()).collect();
    let gpu = |n: usize, address: &str| Described {
        file: files[n].clone(),
        model: "A100".into(),
        mem_mb: 40_960,
        pci: address.into(),
        nvlinks: Vec::new(),
        slice: None,
    };
    // Nobody describes the fifth.
    let mut described = [
        gpu(0, "0000:03:00.0"),
        gpu(1, "0000:04:00.0"),
        gpu(2, "0000:05:00.0"),
        gpu(3, "0000:81:00.0"),
    ];
    described[2].nvlinks = vec![(files[3].clone(), 4)];
    described[3].nvlinks = vec![(files[2].clone(), 4)];
    let mut topology = two_sockets().read(&[]);
    let (found, slices, _) = found_in(sys, &files, &described, &topology);
    topology.note_gpus(&found);
    assert_eq!(topology.near_gpus[&files[3]], [4, 12, 5, 13, 6, 14, 7, 15]);
    assert_eq!(topology.near_gpus[&files[4]], [] as [usize; 0]);
    assert_eq!(slices, []);
    let links: Vec<&[u8]> = found.iter().map(|g| &g.links[..]).collect();
    assert_eq!(
        links,
        [
            [0, 2, 1, 0, 0],
            [2, 0, 1, 0, 0],
            [1, 1, 0, 6, 0],
            [0, 0, 6, 0, 0],
            [0, 0, 0, 0, 0],
        ]
    );
    let cores: Vec<BitSet> = found.iter().map(|g| g.cores.clone()).collect();
    let (first, second) = (set(&[0, 1, 2, 3]), set(&[4, 5, 6, 7]));
    let expected = [first.clone(), first.clone(), first, second, set(&[])];
    assert_eq!(cores, expected);
    assert_eq!(
        (
            found[0].model.as_str(),
            found[0].mem_mb,
            found[0].file.as_str()
        ),
        ("A100", 40_960, "/dev/nvidia0")
    );
    assert_eq!((found[4].model.as_str(), found[4].mem_mb), ("", 0));
}

#[test]
fn a_divided_card_gives_its_place_to_its_slices() {
    let dir = tempfile::tempdir().unwrap();
    let sys = dir.path();
    pci(
        sys,
        "pci0000:00",
        &["0000:00:01.1", "0000:01:00.0"],
        "0",
        "0-3,8-11",
    );
    pci(
        sys,
        "pci0000:80",
        &["0000:80:01.1", "0000:81:00.0"],
        "1",
        "4-7,12-15",
    );
    let files = ["/dev/nvidia0", "/dev/nvidia1"].map(PathBuf::from);
    let card = |n: usize, address: &str| Described {
        file: files[n].clone(),
        model: "A100".into(),
        mem_mb: 40_960,
        pci: address.into(),
        ..Described::default()
    };
    let slice = |file: &str, instance: &str, uuid: &str| Described {
        file: file.into(),
        model: "1g.5gb".into(),
        mem_mb: 4864,
        slice: Some(crate::meter::SliceOf {
            card: files[0].clone(),
            instance: instance.into(),
            uuid: uuid.into(),
        }),
        ..Described::default()
    };
    let described = [
        card(0, "0000:01:00.0"),
        slice(
            "/dev/nvidia-caps/nvidia-cap4",
            "/dev/nvidia-caps/nvidia-cap3",
            "MIG-a",
        ),
        slice(
            "/dev/nvidia-caps/nvidia-cap6",
            "/dev/nvidia-caps/nvidia-cap5",
            "MIG-b",
        ),
        card(1, "0000:81:00.0"),
    ];
    let topology = two_sockets().read(&[]);
    let (found, slices, io) = found_in(sys, &files, &described, &topology);
    let listed: Vec<_> = found
        .iter()
        .map(|g| (g.file.as_str(), g.model.as_str(), g.mem_mb, &g.links[..]))
        .collect();
    let (a, b) = (
        "/dev/nvidia-caps/nvidia-cap4",
        "/dev/nvidia-caps/nvidia-cap6",
    );
    assert_eq!(
        listed,
        [
            (a, "1g.5gb", 4864, &[0, 2, 0][..]),
            (b, "1g.5gb", 4864, &[2, 0, 0][..]),
            ("/dev/nvidia1", "A100", 40_960, &[0, 0, 0][..]),
        ]
    );
    // Their cores are those next to their card.
    let route = io.gpus[a].distance(&io.gpus[b]);
    assert_eq!((route.edges, route.switches), (Some(0), Some(0)));
    assert_eq!(found[1].cores, set(&[0, 1, 2, 3]));
    assert_eq!(found[2].cores, set(&[4, 5, 6, 7]));
    let uuids: Vec<&str> = slices.iter().map(|s| s.uuid.as_str()).collect();
    assert_eq!(uuids, ["MIG-a", "MIG-b"]);
    assert_eq!(slices[1].card, files[0]);
    assert_eq!(
        gres_lines(&found, &slices),
        "Name=gpu Type=1g.5gb MultipleFiles=/dev/nvidia0,/dev/nvidia-caps/nvidia-cap3,\
         /dev/nvidia-caps/nvidia-cap4\n\
         Name=gpu Type=1g.5gb MultipleFiles=/dev/nvidia0,/dev/nvidia-caps/nvidia-cap5,\
         /dev/nvidia-caps/nvidia-cap6\n"
    );
}

#[test]
fn a_render_node_is_placed_without_a_description() {
    let dir = tempfile::tempdir().unwrap();
    let sys = dir.path();
    // The machine does not number its nodes, but both are next to the same CPUs.
    let cards = [("renderD128", "0000:03:00.0", "0000:00:01.1")];
    let more = [("renderD129", "0000:04:00.0", "0000:00:01.2")];
    for (node, address, port) in cards.into_iter().chain(more) {
        pci(sys, "pci0000:00", &[port, address], "-1", "0-3");
        let uevent = sys.join("class/drm").join(node).join("device/uevent");
        write(uevent, &format!("DRIVER=amdgpu\nPCI_SLOT_NAME={address}"));
    }
    let files = ["/dev/dri/renderD128", "/dev/dri/renderD129"].map(PathBuf::from);
    let topology = two_sockets().read(&[]);
    let (found, _, _) = found_in(sys, &files, &[], &topology);
    assert_eq!(found[0].cores, set(&[0, 1, 2, 3]));
    assert_eq!(
        (&found[0].links[..], &found[1].links[..]),
        (&[0, 1][..], &[1, 0][..])
    );
}

#[test]
fn only_an_address_is_looked_up() {
    assert!(is_pci_address("0000:01:00.0") && is_pci_address("10000:e1:1f.7"));
    for bad in [
        "",
        "..",
        "pci0000:00",
        "0000:01:00",
        "../../../etc:x.0",
        "0:1:2.3/x",
    ] {
        assert!(!is_pci_address(bad), "{bad}");
    }
}

#[test]
fn every_pci_device_of_this_machine_can_be_placed() {
    let listed = std::fs::read_dir("/sys/bus/pci/devices");
    for device in listed.into_iter().flatten().flatten() {
        let name = device.file_name().into_string().unwrap();
        let found = place(Path::new("/sys"), &name);
        assert_eq!(found.endpoint.path.last(), Some(&name));
        assert!(!found.cpus.is_empty(), "{name}");
    }
}

#[test]
fn the_tightest_cgroup_limit_binds() {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path().join("a/memory.max"), "1073741824");
    write(dir.path().join("a/b/memory.max"), "max");
    let limit = cgroup_limit(dir.path(), "0::/a/b\n");
    assert_eq!(limit, Some(1024));
    assert_eq!(cgroup_limit(dir.path(), "0::/c\n"), None);
}

#[test]
fn processors_are_named_on_every_architecture() {
    let x86 = "processor\t: 0\ncpu family\t: 26\nmodel\t\t: 68\nmodel name\t: AMD Ryzen 9 \
               9950X3D 16-Core Processor\ncpu MHz\t\t: 3000.000\n";
    assert_eq!(
        cpu_model(x86).as_deref(),
        Some("AMD Ryzen 9 9950X3D 16-Core Processor")
    );
    let arm = "processor\t: 0\nBogoMIPS\t: 50.00\nCPU implementer\t: 0x41\n\
               CPU architecture: 8\nCPU part\t: 0xd0c\n";
    assert_eq!(
        cpu_model(arm).as_deref(),
        Some("ARM implementer 0x41 part 0xd0c")
    );
    let power = "processor\t: 0\ncpu\t\t: POWER9, altivec supported\n";
    assert_eq!(
        cpu_model(power).as_deref(),
        Some("POWER9, altivec supported")
    );
    assert_eq!(cpu_model("processor\t: 0\ncpu MHz\t: 1\n"), None);
    assert_ne!(detect().cpu, "");
}

#[test]
fn a_gpu_driver_says_its_version_if_it_has_one() {
    let dir = tempfile::tempdir().unwrap();
    let sys = dir.path();
    write(sys.join("module/nvidia/version"), "595.112.07");
    write(
        sys.join("class/drm/renderD129/device/driver/module/version"),
        "6.14.2",
    );
    write(
        sys.join("class/drm/renderD128/device/driver/module/refcnt"),
        "3",
    );
    let gpu = |file: &str| FoundGpu {
        file: file.into(),
        ..FoundGpu::default()
    };
    assert_eq!(gpu_driver(sys, &[gpu("/dev/nvidia0")]), "595.112.07");
    let amd = [gpu("/dev/dri/renderD128"), gpu("/dev/dri/renderD129")];
    assert_eq!(gpu_driver(sys, &amd), "6.14.2", "the first that says");
    assert_eq!(gpu_driver(sys, &amd[..1]), "");
    assert_eq!(gpu_driver(sys, &[]), "");
}

#[test]
fn this_machine_adds_up() {
    let t = own_topology();
    let cpus: usize = t.cores.iter().map(Vec::len).sum();
    assert_eq!(cpus, purr_sys::process::affinity().len());
    let hw = detect();
    assert!(hw.mem_mb > 0 && hw.booted.secs() > 0);
}

#[test]
fn socket_evidence_cannot_be_synthesized_from_a_flat_fallback() {
    let machine = two_sockets();
    let dir = machine.sys();
    assert!(topology(dir.path(), &[]).verified_packages);
    assert!(!topology(dir.path(), &[0, 1, 4]).verified_packages);
    let file = dir
        .path()
        .join("devices/system/cpu/cpu0/topology/physical_package_id");
    std::fs::remove_file(file).unwrap();
    assert!(!topology(dir.path(), &[]).verified_packages);
}

#[test]
fn specialization_nonsibling_ids_and_corrupt_masks_are_checked_on_the_node() {
    use purr_core::job::NodeAlloc;
    use purr_core::specialization::{Policy, Request};
    let t = two_sockets().read(&[]);
    let policy = Policy {
        geometry: [2, 4, 2],
        site: vec![0, 5],
        allow: true,
        first: false,
    };
    for by in [SelectBy::Core, SelectBy::Cpu] {
        let request = Request::Threads(1);
        let (mask, billed) = policy.grant(request).unwrap();
        let mut a = NodeAlloc {
            cores: policy.available(by).unwrap(),
            cpus: billed,
            application: Some(mask),
            ..NodeAlloc::default()
        };
        let selected = t
            .application_cpus(&a, by, Some(request), Some(&policy))
            .unwrap();
        assert_eq!(selected, (0..16).filter(|i| *i != 8).collect::<Vec<_>>());
        assert_eq!(a.cpus, 12);
        assert!(t.application_cpus(&a, by, None, Some(&policy)).is_err());
        assert!(t.application_cpus(&a, by, Some(request), None).is_err());
        let different = Policy {
            site: vec![1, 5],
            ..policy.clone()
        };
        assert!(
            t.application_cpus(&a, by, Some(request), Some(&different))
                .is_err()
        );
        a.application.as_mut().unwrap().insert(1);
        assert!(
            t.application_cpus(&a, by, Some(request), Some(&policy))
                .is_err()
        );
        a.application = None;
        let allowed = t.application_cpus(&a, by, None, Some(&policy)).unwrap();
        assert_eq!(
            allowed,
            (0..16)
                .filter(|i| ![0, 5, 8, 13].contains(i))
                .collect::<Vec<_>>()
        );
        a.cores.insert(0);
        assert!(t.application_cpus(&a, by, None, Some(&policy)).is_err());
    }
}
