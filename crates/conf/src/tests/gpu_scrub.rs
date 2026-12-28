use super::*;

const MAIN: &str = "GresTypes=gpu\nNodeName=n NodeHostname=host Gres=gpu:1\nPartitionName=p Nodes=n OverSubscribe=EXCLUSIVE";
const SITE: &str = "GpuScrub=p Program=/opt/erase Verify=/opt/readback TimeoutSeconds=3s";
const DEV: &str = "Name=gpu File=/dev/nvidia0";

fn read(main: &str, site: &str, dev: &str, guard: &str) -> Result<Loaded, ConfError> {
    from(&[
        ("slurm.conf", main),
        ("purr.conf", site),
        ("gres.conf", dev),
        ("cgroup.conf", guard),
    ])
}

#[test]
fn dedicated_whole_devices_require_two_distinct_cleanup_programs() {
    let guard = "ConstrainDevices=yes";
    let loaded = read(MAIN, SITE, DEV, guard).unwrap();
    let mut policy = loaded.cluster.params.node.gpu_scrub["n"].clone();
    assert_eq!(
        (policy.seconds, policy.files.as_slice()),
        (3, &["/dev/nvidia0".to_owned()][..])
    );
    assert!(policy.valid());
    policy.redact();
    assert!(policy.program.is_empty() && policy.verify.is_empty() && policy.files.is_empty());
    assert!(
        read(MAIN, "", DEV, "")
            .unwrap()
            .cluster
            .params
            .node
            .gpu_scrub
            .is_empty()
    );
    assert!(read(MAIN, SITE, DEV, "").is_err());
    assert!(read(MAIN, SITE, "", guard).is_err());
    assert!(read(MAIN, SITE, "Name=gpu MultipleFiles=/dev/nvidia0", guard).is_err());
    for bad in [
        format!("{SITE} Extra=no"),
        SITE.replace("=3s", "=0"),
        SITE.replace("=3s", "=31s"),
        SITE.replace("/opt/readback", "/opt/erase"),
        SITE.replace("/opt/readback", "../readback"),
        SITE.replace("/opt/erase", "/opt/../erase"),
        SITE.replace("GpuScrub=p", "GpuScrub=missing"),
        format!("{SITE}\n{SITE}"),
        format!("{SITE} Verify=/other"),
    ] {
        assert!(read(MAIN, &bad, DEV, guard).is_err(), "{bad}");
    }
    for bad in [
        MAIN.replace(" OverSubscribe=EXCLUSIVE", ""),
        format!("{MAIN}\nPartitionName=alias Nodes=n"),
        format!("{MAIN}\nNodeName=alias NodeHostname=host\nPartitionName=other Nodes=alias"),
        format!("{MAIN}\nNodeName=alias NodeAddr=host\nPartitionName=other Nodes=alias"),
    ] {
        assert!(read(&bad, SITE, DEV, guard).is_err(), "{bad}");
    }
}

#[test]
fn typed_gpu_scrub_keeps_the_same_enrollment() {
    let doc = r#"
schema = 1
[cluster]
ClusterName = "fixture"
SlurmctldHost = "host"
GresTypes = ["gpu"]
[[nodes]]
NodeName = "n"
NodeHostname = "host"
CPUs = 1
RealMemory = 512
Gres = ["gpu:1"]
[[gres]]
Name = "gpu"
File = "/dev/nvidia0"
[[partitions]]
PartitionName = "p"
Nodes = "n"
OverSubscribe = "EXCLUSIVE"
[cgroup]
ConstrainDevices = true
[[gpu_scrubs]]
GpuScrub = "p"
Program = "/opt/erase"
Verify = "/opt/readback"
TimeoutSeconds = 3
"#;
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("cluster.toml");
    std::fs::write(&file, doc).unwrap();
    let typed = load(&file).unwrap();
    let ordinary = read(MAIN, SITE, DEV, "ConstrainDevices=yes").unwrap();
    assert_eq!(
        typed.cluster.params.node.gpu_scrub,
        ordinary.cluster.params.node.gpu_scrub
    );
}
