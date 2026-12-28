//! Direct and inherited task binding on two real guest CPU packages.
use crate::harness::{Cluster, Plan, can_run, reserve_port};

const READ_PACKAGE: &str = r#"cpu=$(awk '/^Cpus_allowed_list:/ {print $2}' /proc/self/status)
case "$cpu" in ''|*[!0-9]*) exit 27;; esac
test "$SLURM_NTASKS_PER_SOCKET" = 1 || exit 28
cat "/sys/devices/system/cpu/cpu$cpu/topology/physical_package_id""#;

#[test]
#[ignore = "tests/vm/run-sockets.sh provides two CPU packages"]
fn socket_masks_pin_direct_tasks_and_nested_steps() {
    assert_eq!(std::env::var("PURR_VM").as_deref(), Ok("1"));
    assert!(can_run());
    let c = Cluster::prepared(Plan::default(), reserve_port());
    let conf = c.read("slurm.conf").replace(
        "CPUs=4 ",
        "CPUs=4 Sockets=2 CoresPerSocket=2 ThreadsPerCore=1 ",
    );
    std::fs::write(c.path("slurm.conf"), conf).unwrap();
    let c = c.started();
    let confirm = |text: &str| {
        let mut packages = text.lines().collect::<Vec<_>>();
        packages.sort_unstable();
        assert_eq!(packages, ["0", "1"], "{text}");
    };
    let direct = c
        .run(
            "srun",
            &[
                "-N1",
                "-n2",
                "--ntasks-per-socket=1",
                "--cpu-bind=threads",
                "sh",
                "-c",
                READ_PACKAGE,
            ],
        )
        .ok();
    confirm(&direct);
    let over = c.run(
        "srun",
        &["-N1", "-n3", "--ntasks-per-socket=1", "touch", "over"],
    );
    assert_ne!(over.code, 0);
    assert!(!c.path("over").exists());
    std::fs::write(c.path("read.sh"), READ_PACKAGE).unwrap();
    let id = c.sbatch(
        &["-N1", "-n2", "--mincpus=4", "--ntasks-per-socket=1"],
        r"
srun --cpu-bind=threads sh read.sh > packages || exit 29
unset SLURM_NTASKS_PER_SOCKET
if srun -n3 touch widened; then exit 30; fi
if srun -n2 --cpu-bind=none touch detached; then exit 31; fi
exit 0",
    );
    assert_eq!(c.wait_state(id, &["COMPLETED", "FAILED"]), "COMPLETED");
    confirm(&c.read("packages"));
    assert!(!c.path("widened").exists() && !c.path("detached").exists());
}
