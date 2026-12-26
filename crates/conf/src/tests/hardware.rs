//! Processors and generic resources, as node lines and `gres.conf` describe them.

use purr_core::cluster::CountConfig;

use super::*;

#[test]
fn processors_in_all_their_spellings() {
    let shape = |line: &str| {
        let l = minimal(&format!("NodeName=n RealMemory=100 {line}"));
        let n = &l.cluster.nodes[0];
        let shape = (n.sockets, n.cores_per_socket, n.threads_per_core);
        (shape, severe(&l).contains("CPUs"))
    };
    let good = |s| (s, false);
    assert_eq!(shape(""), good((1, 1, 1)));
    assert_eq!(shape("CPUs=8"), good((1, 8, 1)));
    assert_eq!(shape("Procs=8"), good((1, 8, 1)));
    assert_eq!(shape("CPUs=64 ThreadsPerCore=2"), good((1, 32, 2)));
    assert_eq!(
        shape("CPUs=64 Sockets=2 ThreadsPerCore=2"),
        good((2, 16, 2))
    );
    assert_eq!(
        shape("CPUs=64 CoresPerSocket=16 ThreadsPerCore=2"),
        good((2, 16, 2))
    );
    let full = "Sockets=2 CoresPerSocket=16 ThreadsPerCore=2";
    assert_eq!(shape(&format!("CPUs=64 {full}")), good((2, 16, 2)));
    // As many CPUs as cores: whole cores are handed out.
    assert_eq!(shape(&format!("CPUs=32 {full}")), good((2, 16, 1)));
    assert_eq!(shape(full), good((2, 16, 2)));
    assert_eq!(
        shape("Boards=2 SocketsPerBoard=2 CoresPerSocket=4 ThreadsPerCore=2"),
        good((4, 4, 2))
    );
    assert_eq!(shape(&format!("CPUs=10 {full}")), ((2, 16, 2), true));
}

#[test]
fn resources_with_and_without_device_files() {
    let l = from(&[
        (
            "slurm.conf",
            "SlurmctldHost=h\nGresTypes=gpu,shard,nic,bandwidth,license\n\
             NodeName=DEFAULT RealMemory=10\n\
             NodeName=n1 Gres=gpu:a100:2,gpu:v100:1,shard:96,nic:2,bandwidth:4G\n\
             NodeName=n2 Gres=gpu:2,shard:11,license:no_consume:1\n\
             NodeName=n3 Gres=shard:4\n\
             PartitionName=p Nodes=ALL\n",
        ),
        (
            "gres.conf",
            "NodeName=n1 Name=gpu Type=v100 File=/dev/nvidia0\n\
             NodeName=n1 Name=gpu Type=a100 File=/dev/nvidia[1-2]\n\
             NodeName=n1 Name=shard Count=64 File=/dev/nvidia1\n\
             NodeName=n1 Name=shard Count=32 File=/dev/nvidia2\n\
             NodeName=n1 Name=nic File=/dev/infiniband/uverbs[0-1] Cores=0-7\n\
             NodeName=n1 Name=bandwidth Count=4G Flags=CountOnly\n",
        ),
    ])
    .unwrap();
    let n1 = &l.cluster.nodes[0];
    let nic = |i| DeviceConfig {
        kind: "nic".into(),
        model: None,
        file: Some(format!("/dev/infiniband/uverbs{i}")),
        units: 1,
        shared_as: None,
    };
    let mut want = vec![gpu(1, Some("a100"), 64), gpu(2, Some("a100"), 32)];
    want.extend([gpu(0, Some("v100"), 1), nic(0), nic(1)]);
    assert_eq!(n1.devices, want);
    let count = |kind: &str, count| CountConfig {
        kind: kind.into(),
        model: None,
        count,
    };
    assert_eq!(n1.counts, [count("bandwidth", u32::MAX)]);
    let n2 = &l.cluster.nodes[1];
    assert_eq!(n2.devices, [gpu(0, None, 6), gpu(1, None, 5)]);
    assert_eq!(n2.counts, [count("license", u32::MAX)]);
    assert_eq!(l.cluster.nodes[2].devices, []);
    assert_eq!(severe(&l), BTreeSet::from(["shard"]), "{:#?}", l.notices);
}

#[test]
fn slices_of_a_gpu_are_known_by_their_own_file() {
    let caps = "/dev/nvidia-caps/nvidia-cap";
    let l = from(&[
        (
            "slurm.conf",
            "SlurmctldHost=h\nGresTypes=gpu\n\
             NodeName=n1 RealMemory=10 Gres=gpu:1g.10gb:2,gpu:a100:1\n\
             PartitionName=p Nodes=ALL\n",
        ),
        (
            "gres.conf",
            &format!(
                "Name=gpu Type=1g.10gb MultipleFiles=/dev/nvidia0,{caps}21,{caps}22\n\
                 Name=gpu Type=1g.10gb MultipleFiles=/dev/nvidia0,{caps}[30-31]\n\
                 Name=gpu Type=a100 File=/dev/nvidia1\n"
            ),
        ),
    ])
    .unwrap();
    let slice = |cap: u32| DeviceConfig {
        file: Some(format!("{caps}{cap}")),
        ..gpu(0, Some("1g.10gb"), 1)
    };
    let devices = &l.cluster.nodes[0].devices;
    assert_eq!(*devices, [slice(22), slice(31), gpu(1, Some("a100"), 1)]);
    assert_eq!(severe(&l), BTreeSet::new(), "{:#?}", l.notices);
}
