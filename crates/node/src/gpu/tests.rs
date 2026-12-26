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

fn variables(gpus: &Gpus, step: Option<&[Held]>) -> Env {
    let mut env = Env::from_block(b"CUDA_VISIBLE_DEVICES=9\0SLURM_JOB_GPUS=9\0HOME=/h\0");
    gpus.variables(&mut env, step);
    env
}

fn get<'a>(env: &'a Env, name: &str) -> Option<&'a str> {
    env.get(name).map(|v| std::str::from_utf8(v).unwrap())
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
    let part = job.pick(1, &used);
    assert_eq!(part.len(), 1);
    let env = variables(&job, Some(&part));
    assert_eq!(get(&env, "SLURM_JOB_GPUS"), Some("0,1"));
    assert_eq!(get(&env, "SLURM_STEP_GPUS"), Some("1"));
    assert_eq!(get(&env, "CUDA_VISIBLE_DEVICES"), Some("1"));
    assert_eq!(job.pick(0, &used), []);
    let env = variables(&job, Some(&[]));
    assert_eq!(get(&env, "CUDA_VISIBLE_DEVICES"), None);
    assert_eq!(get(&env, "SLURM_GPUS_ON_NODE"), None);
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
