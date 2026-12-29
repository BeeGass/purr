use super::*;
use purr_core::gpu_mode::{Backend, Rule, Workload};

const MPS: &str = "GpuPacking=mps GpuWorkload=eval MpsUid=1001 MpsPercent=40 MpsMemory=4G MpsMaxBusy=45 MpsBroker=/run/site/gpu.sock MpsPipes=/run/site/pipes";
const MIG: &str = "GpuPacking=mig GpuWorkload=inference";

fn site(first: &str, second: &str, extra: &str, devices: bool) -> Result<Loaded, ConfError> {
    let cfg = format!(
        "ClusterName=site\nSlurmctldHost=h\nGresTypes=gpu,mps\nNodeName=train CPUs=4 RealMemory=8000 Gres=gpu:1\nNodeName=packed CPUs=4 RealMemory=8000 Gres=gpu:1,mps:100\nNodeName=slices CPUs=4 RealMemory=8000 Gres=gpu:2\nPartitionName=main Nodes=train Default=YES\nPartitionName=share Nodes=packed\nPartitionName=ci Nodes=slices\n{extra}\n"
    );
    let gres = "NodeName=train Name=gpu File=/dev/nvidia0\nNodeName=packed Name=gpu File=/dev/nvidia0\nNodeName=packed Name=mps File=/dev/nvidia0 Count=100\nNodeName=slices Name=gpu MultipleFiles=/dev/nvidia0,/dev/nvidia-caps/n1,/dev/nvidia-caps/n2\nNodeName=slices Name=gpu MultipleFiles=/dev/nvidia0,/dev/nvidia-caps/n3,/dev/nvidia-caps/n4\n";
    let own = format!("Partition=share {first}\nPartition=ci {second}\n");
    from(&[
        ("slurm.conf", &cfg),
        ("gres.conf", gres),
        ("purr.conf", &own),
        (
            "cgroup.conf",
            if devices {
                "ConstrainDevices=yes\n"
            } else {
                ""
            },
        ),
    ])
}

#[test]
fn managed_pools_require_disjoint_explicit_fenced_devices() {
    let cfg = site(MPS, MIG, "", true).unwrap().cluster;
    assert_eq!(cfg.partitions[0].gpu_mode, Rule::Whole);
    let pools = cfg.params.node.gpu_pools;
    assert_eq!(pools.len(), 2);
    assert_eq!(pools["ci"].class, Workload::Inference);
    assert_eq!(pools["ci"].backend, Backend::Mig);
    let Backend::Mps(m) = &pools["share"].backend else {
        panic!("expected mps")
    };
    assert_eq!(
        (m.uid, m.percent, m.memory_mb, m.max_busy),
        (1001, 40, 4096, 45)
    );
    assert!(site(MPS, MIG, "", false).is_err());
    assert!(site(MPS, MIG, "PartitionName=bypass Nodes=slices", true).is_err());
    assert!(site(MPS, MIG, "PartitionName=bypass Nodes=packed", true).is_err());
    assert!(site(MIG, MPS, "", true).is_err());
    for wrong in [
        MPS.replace("=40 ", "=100 "),
        MPS.replace("1001", "0"),
        MPS.replace("eval", "training"),
        MPS.replace("=45 ", "=100 "),
        MPS.replace("4G", "0"),
        MPS.replace("/run/site/gpu.sock", "bad"),
        format!("{MPS} Lend=yes"),
        format!("{MPS} Spare=yes"),
        format!("{MPS} MpsPercent=20"),
        "GpuPacking=mps GpuWorkload=dev".into(),
    ] {
        assert!(site(&wrong, MIG, "", true).is_err(), "{wrong}");
    }
}
