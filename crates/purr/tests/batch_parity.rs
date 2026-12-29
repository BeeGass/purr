//! Batch commands against a private controller with a disposable spool.

#![cfg(target_os = "linux")]
#![allow(clippy::unwrap_used, clippy::panic)]
mod common;
use common::{Site, free_port, until};
use rustix::process::Signal;

#[test]
fn wait_job_needs_every_nodes_prolog_and_a_live_attempt() {
    let nodes = format!(
        "NodeName=a NodeAddr=127.0.0.1 Port={} CPUs=2 RealMemory=1000\nNodeName=b NodeAddr=127.0.0.1 Port={} CPUs=2 RealMemory=1000",
        free_port(),
        free_port()
    );
    let extra = format!("SlurmctldHost=a(127.0.0.1)\nSlurmctldPort={}", free_port());
    let mut site = Site::new(&nodes, &extra);
    let key = site.path("key").display().to_string();
    Site::binary(&["keygen", &key]);
    std::fs::write(site.path("purr.conf"), format!("KeyFile={key}\n")).unwrap();
    let hook = site.script("slow-prolog",
        "if test \"$SLURMD_NODENAME\" = b; then\n  touch \"$SLURM_JOB_WORK_DIR/in-prolog\"\n  while test ! -e \"$SLURM_JOB_WORK_DIR/release\"; do /bin/sleep 0.03; done\nfi");
    let conf = std::fs::read_to_string(site.conf()).unwrap();
    std::fs::write(site.conf(), format!("Prolog={hook}\n{conf}")).unwrap();
    site.start("ctld", "a", &[]);
    for name in ["a", "b"] {
        site.start("noded", name, &["--name", name]);
    }
    until("both nodes are registered", || {
        let out = site.run("sinfo", &["-N", "-h", "-o", "%T"]);
        (String::from_utf8_lossy(&out.stdout).matches("idle").count() == 2).then_some(())
    });
    site.text(
        "sbatch",
        &[
            "--hold",
            "-N2",
            "--array=3-4%1",
            "--wrap=while test ! -f stop; do sleep 0.03; done",
        ],
    );
    for bad in ["1_*", "1_[3-4]", "1.0", "99"] {
        assert!(
            !site.run("scontrol", &["wait_job", bad]).status.success(),
            "{bad}"
        );
    }
    let mut waiter = site.spawn_on("a", "scontrol", &["wait_job", "1_3"]);
    std::thread::sleep(std::time::Duration::from_millis(100));
    assert!(waiter.try_wait().unwrap().is_none());
    site.text("scontrol", &["release", "1_3"]);
    until("second node entered prolog", || {
        site.path("in-prolog").is_file().then_some(())
    });
    std::thread::sleep(std::time::Duration::from_millis(350));
    assert!(
        waiter.try_wait().unwrap().is_none(),
        "the remote prolog has not finished"
    );
    std::fs::write(site.path("release"), b"").unwrap();
    let result = Site::finished(waiter, "wait_job");
    assert!(result.status.success(), "{result:?}");
    site.text("scontrol", &["wait_job", "1"]);
    let pending = site.spawn_on("a", "scontrol", &["wait_job", "1_4"]);
    site.text("scancel", &["1_4"]);
    assert!(!Site::finished(pending, "wait_job").status.success());
    std::fs::write(site.path("stop"), b"").unwrap();
    site.finish("1_3");
    assert!(!site.run("scontrol", &["wait_job", "1_3"]).status.success());
}

#[test]
fn one_selector_keeps_its_internal_commas_and_renaming_never_releases_siblings() {
    let mut site = Site::one_node("");
    site.start("daemon", "a", &[]);
    site.text(
        "sbatch",
        &[
            "--hold",
            "--array=0-5%1",
            "-J",
            "original",
            "--wrap=echo \"$SLURM_ARRAY_TASK_ID of $SLURM_ARRAY_TASK_COUNT\" >> ran",
        ],
    );
    let selected = site.text("squeue", &["-rh", "-j", "1_[0-4:2,5%1]", "-o", "%K"]);
    let mut tasks = selected.lines().collect::<Vec<_>>();
    tasks.sort_unstable();
    assert_eq!(tasks, ["0", "2", "4", "5"]);
    site.text("scontrol", &["update", "JobId=1_1", "JobName=single"]);
    site.text("scontrol", &["release", "JobName=single"]);
    site.finish("1_1");
    assert_eq!(
        std::fs::read_to_string(site.path("ran")).unwrap(),
        "1 of 6\n"
    );
    for broken in ["1_0,", "1_0,,1_1", "1_[0,1", "1_[1-3:0]"] {
        assert!(!site.run("scancel", &[broken]).status.success(), "{broken}");
        assert!(
            !site.run("scontrol", &["release", broken]).status.success(),
            "{broken}"
        );
    }
    assert_eq!(site.text("squeue", &["-rh", "-o", "%i"]).lines().count(), 5);
    site.text("scancel", &["1_[0,2],1_5"]);
    let mut left = site
        .text("squeue", &["-rh", "-o", "%K"])
        .lines()
        .map(str::to_owned)
        .collect::<Vec<_>>();
    left.sort_unstable();
    assert_eq!(left, ["3", "4"]);
    let jobs = site.text("sacct", &["-XnP", "-j", "1_[0,2],1_5", "-o", "JobID"]);
    assert_eq!(jobs.lines().count(), 3, "{jobs}");
    assert!(!jobs.contains("1_1"), "{jobs}");
    site.text("scancel", &["1"]);
}

#[test]
fn configured_minima_reach_the_scheduler_and_survive_recovery() {
    let mut site = Site::one_node("");
    let conf = std::fs::read_to_string(site.conf()).unwrap().replace(
        "CPUs=4",
        "CPUs=4 Sockets=2 CoresPerSocket=2 ThreadsPerCore=1 TmpDisk=2GiB",
    );
    std::fs::write(site.conf(), conf).unwrap();
    let daemon = site.start("ctld", "a", &[]);
    for option in [
        "--sockets-per-node=3",
        "--cores-per-socket=3",
        "--mincpus=5",
        "--mincpus=0",
        "-B2:3:*",
        "-B2:2:2",
        "-B1:2:1:2",
        "-B2::1",
        "--threads-per-core=2",
        "--tmp=2049M",
        "--cores-per-socket=0",
        "--sockets-per-node=65536",
        "--tmp=bad",
    ] {
        assert!(
            !site
                .run("sbatch", &[option, "--hold", "--wrap=true"])
                .status
                .success(),
            "{option}"
        );
    }
    site.script(
        "ask",
        "#SBATCH --sockets-per-node=2 --cores-per-socket=2 --tmp=1.5GiB\ntrue",
    );
    site.text("sbatch", &["--hold", "--threads-per-core=1", "ask"]);
    site.signal(daemon, Signal::KILL);
    site.reap(daemon);
    site.start("ctld", "a", &[]);
    let shown = site.text("scontrol", &["show", "job", "1"]);
    assert!(
        shown.contains("ReqB:S:C:T=0:2:2:1") && shown.contains("MinTmpDiskNode=1.50G"),
        "{shown}"
    );
    let queue = site.text("squeue", &["-h", "-o", "%H|%I|%J|%z|%d"]);
    assert!(queue.starts_with("2|2|1|2:2:1|1.50G"), "{queue}");
    let json = site.text("squeue", &["--json", "-j", "1"]);
    assert!(
        json.contains("minimum_tmp_disk_per_node") && json.contains("1536"),
        "{json}"
    );
    site.text("scancel", &["1"]);
    for conflict in [
        "--hint=nomultithread",
        "--threads-per-core=1",
        "--ntasks-per-core=1",
    ] {
        assert!(
            !site
                .run("sbatch", &["-B1:1:1", conflict, "--wrap=true"])
                .status
                .success()
        );
    }
    let submit = |flags: &[&str]| {
        let mut args = vec!["--parsable", "--hold", "--wrap=true", "-N1"];
        args.extend_from_slice(flags);
        let id = site.text("sbatch", &args);
        site.text("scontrol", &["show", "job", id.trim()])
    };
    let inferred = submit(&["-B2:2:1"]);
    assert!(inferred.contains("NumTasks=4"), "{inferred}");
    let explicit = submit(&["--extra-node-info=*:2:*", "-n1", "--mincpus=3"]);
    assert!(
        explicit.contains("MinCPUsNode=3") && explicit.contains("NumTasks=1"),
        "{explicit}"
    );
}

#[test]
fn named_live_steps_are_fetched_and_filtered_before_text_or_json_output() {
    let mut site = Site::one_node("");
    site.start("daemon", "a", &[]);
    site.text(
        "sbatch",
        &["--wrap=srun --overlap sh -c 'touch started; while test ! -f stop; do sleep 0.03; done'"],
    );
    until("the step reported its start", || {
        site.path("started").is_file().then_some(())
    });
    let selected = |name| site.text("squeue", &["-h", "--steps", name, "-o", "%i"]);
    assert_eq!(selected("1.0"), "1.0\n");
    assert_eq!(selected("1.batch"), "1.batch\n");
    assert_eq!(selected("1.8"), "");
    let json = site.text("squeue", &["--steps=1.0", "--json"]);
    assert!(
        json.contains("\"steps\"") && json.contains("\"step_id\"") && !json.contains("\"batch\""),
        "{json}"
    );
    assert!(!site.run("squeue", &["--steps=1.0,1.bad"]).status.success());
    assert!(!site.run("squeue", &["--jobs=1.unknown"]).status.success());
    std::fs::write(site.path("stop"), b"").unwrap();
    site.finish("1");
}
