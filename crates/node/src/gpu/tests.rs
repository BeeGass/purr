//! Tests of what a job sees and may open of a node's GPUs: whole, shared or divided by MIG.

use super::*;
use purr_core::ids::GresIdx;

/// Four GPUs, the third divided into ten shards, and a device of another kind.
fn gpus(held: &[(u16, u32, u8)], fenced: bool) -> Gpus {
    let device = |kind: &str, file: Option<&str>, units| DeviceConfig {
        kind: kind.into(),
        model: None,
        file: file.map(Into::into),
        units,
        shared_as: None,
    };
    let devices = [
        device("nic", None, 1),
        device("gpu", Some("/dev/nvidia0"), 1),
        device("gpu", Some("/dev/nvidia1"), 1),
        device("gpu", None, 10),
        device("gpu", Some("/dev/nvidia7"), 1),
    ];
    let found: Vec<PathBuf> = [0, 1, 4, 7]
        .iter()
        .map(|n| format!("/dev/nvidia{n}").into())
        .collect();
    let allocated: Vec<DeviceAlloc> = held
        .iter()
        .map(|&(device, units, kind)| DeviceAlloc {
            kind: GresIdx(kind),
            device,
            units,
        })
        .collect();
    let names = ["gpu".to_owned(), "shard".to_owned()];
    Gpus::new(&devices, &found, &[], &allocated, &names, fenced)
}

fn shown(v: &[Visibility]) -> Vec<String> {
    v.iter().map(Visibility::describe).collect()
}

fn variables(gpus: &Gpus, step: Option<&[Held]>) -> Env {
    let mut env = Env::from_block(b"CUDA_VISIBLE_DEVICES=9\0SLURM_JOB_GPUS=9\0HOME=/h\0");
    gpus.variables(&mut env, step);
    env
}

fn get<'a>(env: &'a Env, name: &str) -> Option<&'a str> {
    env.get(name).map(|v| std::str::from_utf8(v).unwrap())
}

#[test]
fn driver_local_zeroes_do_not_alias_in_rank_or_hca_selection() {
    let files = [
        "/dev/nvidia0",
        "/dev/nvidia1",
        "/dev/dri/renderD128",
        "/dev/dri/renderD129",
    ];
    let devices = files.map(|file| DeviceConfig {
        kind: "gpu".into(),
        model: None,
        file: Some(file.into()),
        units: 1,
        shared_as: None,
    });
    let allocated = [1u16, 3].map(|device| DeviceAlloc {
        device,
        kind: GresIdx(0),
        units: 1,
    });
    for fenced in [true, false] {
        let g = Gpus::new(
            &devices,
            &files.map(PathBuf::from),
            &[],
            &allocated,
            &["gpu".into()],
            fenced,
        );
        let mut step = variables(&g, Some(g.held()));
        let ordinal = if fenced { "0" } else { "1" };
        assert_eq!(get(&step, "CUDA_VISIBLE_DEVICES"), Some(ordinal));
        assert_eq!(get(&step, "ROCR_VISIBLE_DEVICES"), Some(ordinal));
        assert_eq!(get(&step, "SLURM_STEP_GPUS"), Some("1,3"));
        let masks = g
            .bindings(
                g.held(),
                &Binding::PerTask(1),
                &Topology::default(),
                &[&[], &[]],
            )
            .unwrap();
        for (i, mask) in masks.iter().enumerate() {
            mask.apply(&mut step);
            assert_eq!(
                get(&step, "CUDA_VISIBLE_DEVICES"),
                Some(if i == 0 { ordinal } else { "" })
            );
            assert_eq!(
                get(&step, "ROCR_VISIBLE_DEVICES"),
                Some(if i == 1 { ordinal } else { "" })
            );
            assert_eq!(g.bound_files(g.held(), Some(mask)), [files[2 * i + 1]]);
        }
    }
}

#[test]
fn a_job_sees_its_gpus_numbered_from_zero_when_fenced() {
    // Positions 2 and 4 of the list are the machine's GPUs 1 and 3.
    let env = variables(&gpus(&[(4, 1, 0), (2, 1, 0)], true), None);
    assert_eq!(get(&env, "CUDA_VISIBLE_DEVICES"), Some("0,1"));
    assert_eq!(get(&env, "SLURM_JOB_GPUS"), Some("1,3"));
    assert_eq!(get(&env, "SLURM_GPUS_ON_NODE"), Some("2"));
    assert_eq!(get(&env, "SLURM_SHARDS_ON_NODE"), None);
    let env = variables(&gpus(&[(4, 1, 0), (2, 1, 0)], false), None);
    assert_eq!(get(&env, "CUDA_VISIBLE_DEVICES"), Some("1,3"));
}

#[test]
fn single_gpu_binding_uses_step_ordinals_and_preserves_the_job() {
    let cards = gpus(&[(4, 1, 0), (2, 1, 0)], true);
    let mut base = variables(&cards, Some(cards.held()));
    let bindings = |kind| {
        cards
            .bindings(cards.held(), &kind, &Topology::default(), &[&[][..]; 4])
            .unwrap()
    };
    let names = bindings(Binding::Single(2));
    assert_eq!(shown(&names), ["0", "0", "1", "1"]);
    for visible in names {
        let mut env = base.clone();
        visible.apply(&mut env);
        assert_eq!(get(&env, "CUDA_VISIBLE_DEVICES"), visible.cuda.as_deref());
        assert_eq!(get(&env, "SLURM_STEP_GPUS"), Some("1,3"));
        assert_eq!(get(&env, "SLURM_JOB_GPUS"), Some("1,3"));
    }
    bindings(Binding::None)[3].apply(&mut base);
    assert_eq!(get(&base, "CUDA_VISIBLE_DEVICES"), Some("0,1"));
}

#[test]
fn maps_address_the_job_with_a_fence_and_physical_devices_without_one() {
    let ask = |fenced, value, only_one| {
        let cards = gpus(&[(4, 1, 0), (2, 1, 0)], fenced);
        let step = if only_one {
            &cards.held()[..1]
        } else {
            cards.held()
        };
        cards.bindings(
            step,
            &Binding::parse(value).unwrap().0,
            &Topology::default(),
            &[&[][..]; 3],
        )
    };
    assert_eq!(
        shown(&ask(true, "map:1*2,0", false).unwrap()),
        ["1", "1", "0"]
    );
    assert_eq!(
        shown(&ask(false, "mask:0xa,2", false).unwrap()),
        ["1,3", "1", "1,3"]
    );
    assert_eq!(shown(&ask(true, "mask_gpu:2", true).unwrap()), ["1"; 3]);
    assert!(
        ask(true, "map:0", true).is_err(),
        "held by a different step"
    );
    assert!(
        ask(false, "mask:3", false).is_err(),
        "partly outside the job"
    );
    assert!(ask(false, "map:0", false).is_err());
    assert!(ask(true, "per_task:1", false).is_err());
    let mig = divided(&[(0, 1, 0), (2, 1, 0)], true);
    let indexed = Binding::parse("map:1,0").unwrap().0;
    let names = mig
        .bindings(mig.held(), &indexed, &Topology::default(), &[&[][..]; 2])
        .unwrap();
    assert_eq!(shown(&names), ["MIG-c", "MIG-a"]);
    assert_eq!(mig.bound_files(mig.held(), Some(&names[0])).len(), 1);
    assert_eq!(
        mig.bound_files(mig.held(), Some(&mig.mask(&[1]))),
        [] as [&str; 0]
    );
}

#[test]
fn configured_verbs_devices_restrict_ports_to_the_job_allocation() {
    let sys = tempfile::tempdir().unwrap();
    let adapter = sys.path().join("class/infiniband_verbs/uverbs0");
    std::fs::create_dir_all(&adapter).unwrap();
    std::fs::write(adapter.join("ibdev"), "mlx5_8\n").unwrap();
    let mut g = Gpus::default();
    assert_eq!(g.allocated_hcas(sys.path()), None);
    g.files = vec![
        "/dev/infiniband/uverbs0".into(),
        "/dev/infiniband/uverbs1".into(),
    ];
    assert_eq!(g.allocated_hcas(sys.path()), Some(BTreeSet::new()));
    g.open.push(g.files[1].clone());
    assert_eq!(g.allocated_hcas(sys.path()), Some(BTreeSet::new()));
    g.open.push(g.files[0].clone());
    assert_eq!(
        g.allocated_hcas(sys.path()),
        Some(["mlx5_8".to_owned()].into())
    );
}

#[test]
fn network_selection_resolves_the_driver_mask_back_to_the_allocated_device() {
    let cards = gpus(&[(4, 1, 0), (2, 1, 0)], true);
    let held = cards.held();
    let names = cards
        .bindings(
            held,
            &Binding::PerTask(1),
            &Topology::default(),
            &[&[], &[]],
        )
        .unwrap();
    assert_eq!(shown(&names), ["0", "1"]);
    assert_eq!(cards.bound_files(held, Some(&names[0])), ["/dev/nvidia1"]);
    assert_eq!(cards.bound_files(held, Some(&names[1])), ["/dev/nvidia7"]);
    assert_eq!(
        cards.bound_files(held, Some(&cards.mask(&[99]))),
        [] as [&str; 0]
    );
    assert_eq!(cards.bound_files(&[], None), [] as [&str; 0]);
}

#[test]
fn a_local_gpu_is_preferred_and_per_task_assignments_do_not_reuse_devices() {
    let cards = gpus(&[(4, 1, 0), (3, 10, 0), (1, 1, 0), (2, 1, 0)], false);
    let topology = Topology {
        near_gpus: [
            ("/dev/nvidia0".into(), vec![4, 8]),
            ("/dev/nvidia1".into(), vec![4, 8]),
            ("/dev/nvidia4".into(), vec![12, 16]),
            ("/dev/nvidia7".into(), vec![12, 16]),
        ]
        .into(),
        ..Topology::default()
    };
    let run = |kind| {
        cards
            .bindings(cards.held(), &kind, &topology, &[&[16], &[12], &[8], &[4]])
            .unwrap()
    };
    assert_eq!(shown(&run(Binding::Closest)), ["2,3", "2,3", "0,1", "0,1"]);
    assert_eq!(shown(&run(Binding::Single(2))), ["2", "2", "0", "0"]);
    assert_eq!(shown(&run(Binding::PerTask(1))), ["2", "3", "0", "1"]);
    let two = cards
        .bindings(
            cards.held(),
            &Binding::PerTask(2),
            &topology,
            &[&[12], &[12]],
        )
        .unwrap();
    assert_eq!(
        shown(&two),
        ["2,3", "0,1"],
        "fall back to remote devices when the local ones are taken"
    );
}

#[test]
fn shards_report_their_count_and_their_gpu() {
    let env = variables(&gpus(&[(3, 4, 1)], false), None);
    assert_eq!(get(&env, "SLURM_SHARDS_ON_NODE"), Some("4"));
    assert_eq!(get(&env, "SLURM_GPUS_ON_NODE"), Some("1"));
    assert_eq!(get(&env, "CUDA_VISIBLE_DEVICES"), Some("2"));
}

#[test]
fn a_job_without_a_gpu_loses_inherited_variables_on_a_gpu_node_only() {
    let env = variables(&gpus(&[], false), None);
    assert_eq!(get(&env, "CUDA_VISIBLE_DEVICES"), None);
    assert_eq!(get(&env, "SLURM_JOB_GPUS"), None);
    assert_eq!(get(&env, "HOME"), Some("/h"));
    let env = variables(&Gpus::default(), None);
    assert_eq!(get(&env, "CUDA_VISIBLE_DEVICES"), Some("9"));
}

#[test]
fn steps_get_their_own_part() {
    let job = gpus(&[(1, 1, 0), (2, 1, 0)], true);
    let used = BTreeSet::from([1]);
    let part = job.pick(1, None, &used).unwrap();
    assert_eq!(part.len(), 1);
    let env = variables(&job, Some(&part));
    assert_eq!(get(&env, "SLURM_JOB_GPUS"), Some("0,1"));
    assert_eq!(get(&env, "SLURM_STEP_GPUS"), Some("1"));
    assert_eq!(get(&env, "CUDA_VISIBLE_DEVICES"), Some("1"));
    assert_eq!(job.pick(2, None, &used), None);
    assert_eq!(job.pick(0, Some(0), &used).unwrap(), []);
    let env = variables(&job, Some(&[]));
    assert_eq!(get(&env, "CUDA_VISIBLE_DEVICES"), Some(""));
    assert_eq!(get(&env, "ROCR_VISIBLE_DEVICES"), Some(""));
    assert_eq!(get(&env, "SLURM_GPUS_ON_NODE"), None);
}

#[test]
fn a_shard_only_job_distinguishes_inheritance_a_subset_and_none() {
    let cards = gpus(&[(3, 4, 1)], false);
    let pick = |wanted| cards.pick(0, wanted, &BTreeSet::new()).unwrap();
    assert_eq!(pick(None), cards.held());
    let part = pick(Some(3));
    assert_eq!(part[0].units, 3);
    assert_eq!(
        get(&variables(&cards, Some(&part)), "CUDA_VISIBLE_DEVICES"),
        Some("2")
    );
    assert_eq!(pick(Some(0)), []);
    assert_eq!(cards.pick(0, Some(5), &BTreeSet::new()), None);
}

#[test]
fn a_gpu_without_a_file_line_is_the_next_one_of_the_machine() {
    let job = gpus(&[(1, 1, 0)], true);
    assert_eq!(
        job.gpu(3).and_then(|g| g.file.clone()),
        Some("/dev/nvidia4".into())
    );
}

/// Character devices that exist everywhere stand for the files of GPUs.
const STAND_INS: [&str; 6] = [
    "/dev/null",
    "/dev/zero",
    "/dev/full",
    "/dev/random",
    "/dev/urandom",
    "/dev/tty",
];

fn closed(gpus: &Gpus) -> Vec<&'static str> {
    let denied = gpus.denied();
    let all = STAND_INS.into_iter();
    all.filter(|f| denied.contains(&numbers(Path::new(f)).unwrap()))
        .collect()
}

/// A card divided into two slices of one GPU instance and one of another, a whole card,
/// an FPGA and a resource whose file is no device.
fn divided(held: &[(u16, u32, u8)], fenced: bool) -> Gpus {
    let [card, gi1, ci1, ci2, gi2, ci3] = STAND_INS.map(PathBuf::from);
    let slice = |file: &Path, instance: &Path, uuid: &str| Slice {
        file: file.into(),
        card: card.clone(),
        instance: instance.into(),
        uuid: uuid.into(),
    };
    let slices = [
        slice(&ci1, &gi1, "MIG-a"),
        slice(&ci2, &gi1, "MIG-b"),
        slice(&ci3, &gi2, "MIG-c"),
    ];
    let device = |kind: &str, file: &str| DeviceConfig {
        kind: kind.into(),
        model: None,
        file: Some(file.into()),
        units: 1,
        shared_as: None,
    };
    let whole = "/dev/ptmx";
    let devices = [
        device("gpu", "/dev/full"),
        device("gpu", "/dev/random"),
        device("gpu", "/dev/tty"),
        device("gpu", whole),
        device("fpga", "/dev/kmsg"),
        device("disk", "/etc/hostname"),
    ];
    let found: Vec<PathBuf> = [ci1, ci2, ci3, whole.into()].into();
    let allocated: Vec<DeviceAlloc> = held
        .iter()
        .map(|&(device, units, kind)| DeviceAlloc {
            kind: GresIdx(kind),
            device,
            units,
        })
        .collect();
    let names = ["gpu".to_owned()];
    Gpus::new(&devices, &found, &slices, &allocated, &names, fenced)
}

#[test]
fn a_job_opens_what_its_slices_need_and_nothing_more() {
    let denied = |held: &[(u16, u32, u8)]| {
        let gpus = divided(held, true);
        let fpga = numbers(Path::new("/dev/kmsg")).unwrap();
        let whole = numbers(Path::new("/dev/ptmx")).unwrap();
        let denied = gpus.denied();
        (
            closed(&gpus),
            denied.contains(&fpga),
            denied.contains(&whole),
        )
    };
    // The first slice of the first instance: the card, the instance and its own file.
    let (files, fpga, whole) = denied(&[(0, 1, 0)]);
    assert_eq!(files, ["/dev/random", "/dev/urandom", "/dev/tty"]);
    assert!(fpga && whole);
    // The second instance alone.
    let (files, ..) = denied(&[(2, 1, 0)]);
    assert_eq!(files, ["/dev/zero", "/dev/full", "/dev/random"]);
    // Nothing of the divided card: not even the card.
    let (files, fpga, whole) = denied(&[(3, 1, 0), (4, 1, 0)]);
    assert_eq!(files, STAND_INS);
    assert!(!fpga && !whole, "what it holds");
}

#[test]
fn slices_are_named_by_their_uuid_and_numbered_apart() {
    let env = variables(&divided(&[(0, 1, 0), (2, 1, 0)], true), None);
    assert_eq!(get(&env, "CUDA_VISIBLE_DEVICES"), Some("MIG-a,MIG-c"));
    assert_eq!(get(&env, "SLURM_JOB_GPUS"), Some("0,2"));
    assert_eq!(get(&env, "SLURM_GPUS_ON_NODE"), Some("2"));
    // The whole card is the second of the machine: the first that such a job can open.
    let env = variables(&divided(&[(3, 1, 0)], true), None);
    assert_eq!(get(&env, "CUDA_VISIBLE_DEVICES"), Some("0"));
    assert_eq!(get(&env, "SLURM_JOB_GPUS"), Some("3"));
    let env = variables(&divided(&[(3, 1, 0)], false), None);
    assert_eq!(get(&env, "CUDA_VISIBLE_DEVICES"), Some("1"));
}

#[test]
fn socket_gpu_visibility_requires_complete_measured_and_fenced_groups() {
    use purr_core::spec::{GresReq, Per, Resources, SocketPlacement};
    let mut topo = Topology {
        verified_packages: true,
        sockets: 2,
        cores_per_socket: 2,
        threads: 1,
        packages: [(2, vec![1, 3]), (7, vec![6, 9])].into(),
        near_gpus: [
            ("/fixture/card0".into(), vec![1]),
            ("/fixture/card1".into(), vec![9]),
        ]
        .into(),
        ..Topology::default()
    };
    let devices = [0, 1].map(|i| DeviceConfig {
        kind: "gpu".into(),
        file: Some(format!("/fixture/card{i}")),
        units: 1,
        model: Some("large".into()),
        shared_as: None,
    });
    let allocated = [0, 1].map(|device| DeviceAlloc {
        device,
        kind: GresIdx(0),
        units: 1,
    });
    let make = |fenced| {
        Gpus::new(
            &devices,
            &["/fixture/card1".into(), "/fixture/card0".into()],
            &[],
            &allocated,
            &["gpu".into()],
            fenced,
        )
    };
    let mut res = Resources::default();
    res.gres.push(GresReq {
        kind: "gpu".into(),
        model: Some("large".into()),
        count: 2,
        per: Per::Node,
    });
    res.set_extras(|e| {
        e.node_minimum.sockets = 2;
        e.socket = Some(SocketPlacement {
            tasks: 1,
            gpu_sockets: 2,
            bind_cores: false,
        });
    });
    let cards = make(true);
    let groups = cards.socket_groups(&topo, &devices, &res, &[3, 6]).unwrap();
    assert_eq!(groups[&2], [1]);
    assert_eq!(groups[&7], [0]);
    let views = cards
        .on_packages(&groups, &topo, cards.held(), &[vec![3], vec![6]])
        .unwrap();
    assert_eq!(
        cards.bound_files(cards.held(), Some(&views[0])),
        ["/fixture/card0"]
    );
    assert_eq!(
        cards.bound_files(cards.held(), Some(&views[1])),
        ["/fixture/card1"]
    );
    assert!(
        cards
            .on_packages(&groups, &topo, &cards.held()[..1], &[vec![6]])
            .is_err()
    );
    assert!(
        cards
            .on_packages(&groups, &topo, cards.held(), &[vec![3, 6]])
            .is_err()
    );
    assert!(
        make(false)
            .socket_groups(&topo, &devices, &res, &[3, 6])
            .is_err()
    );
    assert!(cards.socket_groups(&topo, &devices, &res, &[1, 3]).is_err());
    topo.near_gpus.insert("/fixture/card1".into(), vec![1, 9]);
    assert!(cards.socket_groups(&topo, &devices, &res, &[3, 6]).is_err());
}
