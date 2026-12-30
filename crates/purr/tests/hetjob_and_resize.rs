//! End-to-end tests for standard Slurm heterogeneous jobs (`sbatch`, `salloc`, `srun`) and live
//! job resize (`scontrol update JobId=<id> NumNodes=...`) across a 3-node live cluster.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
#![cfg(target_os = "linux")]

mod common;

use common::{Site, free_port, until};
use rustix::process::Signal;

fn three_node_cluster() -> (Site, usize) {
    let (ctl_port, pa, pb, pc) = (free_port(), free_port(), free_port(), free_port());
    let nodes = format!(
        "NodeName=alpha NodeAddr=127.0.0.1 Port={pa} CPUs=2 RealMemory=1000\n\
         NodeName=beta NodeAddr=127.0.0.1 Port={pb} CPUs=2 RealMemory=1000\n\
         NodeName=gamma NodeAddr=127.0.0.1 Port={pc} CPUs=2 RealMemory=1000"
    );
    let extra = format!("SlurmctldHost=ctl(127.0.0.1)\nSlurmctldPort={ctl_port}");
    let mut site = Site::new(&nodes, &extra);
    let key = site.path("key").display().to_string();
    Site::binary(&["keygen", &key]);
    std::fs::write(site.path("purr.conf"), format!("KeyFile={key}\n")).unwrap();
    let ctld = site.start("ctld", "a", &["--name", "ctl"]);
    site.start("noded", "alpha", &["--name", "alpha"]);
    site.start("noded", "beta", &["--name", "beta"]);
    site.start("noded", "gamma", &["--name", "gamma"]);
    until("all three nodes are idle", || {
        let out = site.run("sinfo", &["-h", "-N", "-o", "%N %T"]);
        let text = String::from_utf8_lossy(&out.stdout);
        let ready = ["alpha idle", "beta idle", "gamma idle"]
            .into_iter()
            .all(|line| text.lines().any(|seen| seen == line));
        ready.then_some(())
    });
    (site, ctld)
}

fn wait_for_state(site: &Site, job: &str, wanted: &str) {
    until(&format!("job {job} reaches {wanted}"), || {
        let out = site.run("squeue", &["-h", "-j", job, "-o", "%T"]);
        let state = String::from_utf8_lossy(&out.stdout);
        (state.trim() == wanted).then_some(())
    });
}

fn wait_for_idle_nodes(site: &Site, wanted: &[&str]) {
    until(&format!("nodes {wanted:?} are idle"), || {
        let out = site.run("sinfo", &["-h", "-N", "-o", "%N %T"]);
        let text = String::from_utf8_lossy(&out.stdout);
        let ok = wanted
            .iter()
            .all(|node| text.lines().any(|line| line == format!("{node} idle")));
        ok.then_some(())
    });
}

#[test]
fn sbatch_hetjob_cli_and_directive_stanzas_run_atomically() {
    let (site, _ctld) = three_node_cluster();
    let dir = site.dir.path().display().to_string();

    // 1. CLI `:` separator with shared batch script.
    let cli_script = site.script(
        "het_cli.sh",
        &format!(
            "echo \"$SLURM_HET_SIZE:$SLURM_HET_GROUP:$SLURMD_NODENAME\" > {dir}/cli-$SLURM_HET_GROUP.out"
        ),
    );
    let out = site.text(
        "sbatch",
        &["-N1", "-w", "alpha", ":", "-N1", "-w", "beta", &cli_script],
    );
    let first: u32 = out
        .trim()
        .strip_prefix("Submitted batch job ")
        .expect("standard sbatch submission message")
        .parse()
        .unwrap();
    let second = first + 1;
    site.finish(&first.to_string());
    site.finish(&second.to_string());
    assert_eq!(
        std::fs::read_to_string(site.path("cli-0.out")).unwrap(),
        "2:0:alpha\n"
    );
    assert_eq!(
        std::fs::read_to_string(site.path("cli-1.out")).unwrap(),
        "2:1:beta\n"
    );

    // 2. `#SBATCH hetjob` stanzas inside a single script.
    let stanza_script = site.script(
        "het_stanza.sh",
        &format!(
            "#SBATCH -N1\n\
             #SBATCH -w beta\n\
             #SBATCH hetjob\n\
             #SBATCH -N1\n\
             #SBATCH -w gamma\n\
             echo \"$SLURM_HET_SIZE:$SLURM_HET_GROUP:$SLURMD_NODENAME\" > {dir}/stanza-$SLURM_HET_GROUP.out"
        ),
    );
    let parsable = site.text("sbatch", &["--parsable", &stanza_script]);
    let s_first: u32 = parsable.trim().parse().unwrap();
    let s_second = s_first + 1;
    site.finish(&s_first.to_string());
    site.finish(&s_second.to_string());
    assert_eq!(
        std::fs::read_to_string(site.path("stanza-0.out")).unwrap(),
        "2:0:beta\n"
    );
    assert_eq!(
        std::fs::read_to_string(site.path("stanza-1.out")).unwrap(),
        "2:1:gamma\n"
    );
}

#[test]
fn salloc_hetjob_and_srun_components_run_concurrently() {
    let (site, _ctld) = three_node_cluster();
    let script = "\
        echo env:$SLURM_HET_SIZE:$SLURM_JOB_ID_HET_GROUP_0:$SLURM_JOB_ID_HET_GROUP_1\n\
        echo nodes:$SLURM_JOB_NUM_NODES_HET_GROUP_0:$SLURM_JOB_NODELIST_HET_GROUP_0:$SLURM_JOB_NUM_NODES_HET_GROUP_1:$SLURM_JOB_NODELIST_HET_GROUP_1\n\
        srun --het-group=0 -- sh -c 'echo g0:$SLURM_HET_SIZE:$SLURM_HET_GROUP:$SLURMD_NODENAME'\n\
        srun --het-group=1 -- sh -c 'echo g1:$SLURM_HET_SIZE:$SLURM_HET_GROUP:$SLURMD_NODENAME'\n\
        srun -N1 -- sh -c 'echo m0:$SLURM_HET_GROUP:$SLURMD_NODENAME' : -N1 -- sh -c 'echo m1:$SLURM_HET_GROUP:$SLURMD_NODENAME'\n\
        srun -N1 -n1 : -N1 -n1 sh -c 'echo shared:$SLURM_HET_GROUP:$SLURMD_NODENAME'\n";
    let output = site.text(
        "salloc",
        &[
            "-Q", "-N1", "-w", "alpha", ":", "-N1", "-w", "beta", "--", "sh", "-c", script,
        ],
    );
    let lines: Vec<&str> = output.lines().collect();
    let env_line = lines
        .iter()
        .find(|line| line.starts_with("env:"))
        .expect("missing env line");
    let parts: Vec<&str> = env_line.split(':').collect();
    assert_eq!(parts[1], "2", "{output}");
    let id0: u32 = parts[2].parse().unwrap();
    let id1: u32 = parts[3].parse().unwrap();
    assert_eq!(id1, id0 + 1, "{output}");

    assert!(lines.contains(&"nodes:1:alpha:1:beta"), "{output}");
    assert!(lines.contains(&"g0:2:0:alpha"), "{output}");
    assert!(lines.contains(&"g1:2:1:beta"), "{output}");
    assert!(lines.contains(&"m0:0:alpha"), "{output}");
    assert!(lines.contains(&"m1:1:beta"), "{output}");
    assert!(lines.contains(&"shared:0:alpha"), "{output}");
    assert!(lines.contains(&"shared:1:beta"), "{output}");

    // Allocation must be cleanly relinquished on exit.
    wait_for_idle_nodes(&site, &["alpha", "beta", "gamma"]);
}

#[test]
fn live_job_resize_pending_shrink_expand_and_restart_survival() {
    let (mut site, ctld) = three_node_cluster();
    let gate = site.path("release_resize_job");
    let gate_str = gate.display().to_string();

    // 1. Pending job resize: hold `-N3`, shrink to `2`, release, verify it runs on 2 nodes.
    let pending_id = site
        .text("sbatch", &["--parsable", "--hold", "-N3", "--wrap", "true"])
        .trim()
        .to_owned();
    let update_pending = format!("JobId={pending_id}");
    site.text("scontrol", &["update", &update_pending, "NumNodes=2"]);
    let pending_nodes = site.text("squeue", &["-h", "-j", &pending_id, "-o", "%D"]);
    assert_eq!(pending_nodes, "2\n");
    site.text("scontrol", &["release", &pending_id]);
    site.finish(&pending_id);
    assert_eq!(
        site.text("sacct", &["-XnP", "-j", &pending_id, "-o", "State"]),
        "COMPLETED\n"
    );

    // 2. Running job shrink: start `-N3`, shrink to `1`, verify 2 nodes return to idle and run
    //    a new `-N2` job while the original job remains running.
    let live_script = site.script(
        "hold_until_gate.sh",
        &format!("while [ ! -f {gate_str} ]; do sleep 0.1; done"),
    );
    let live_id = site
        .text("sbatch", &["--parsable", "-N3", &live_script])
        .trim()
        .to_owned();
    wait_for_state(&site, &live_id, "RUNNING");
    assert_eq!(
        site.text("squeue", &["-h", "-j", &live_id, "-o", "%D"]),
        "3\n"
    );

    let update_live = format!("JobId={live_id}");
    site.text("scontrol", &["update", &update_live, "NumNodes=1"]);
    until("live job shrinks to 1 node", || {
        let out = site.run("squeue", &["-h", "-j", &live_id, "-o", "%D"]);
        (String::from_utf8_lossy(&out.stdout).trim() == "1").then_some(())
    });

    until("two nodes become idle after shrink", || {
        let out = site.run("sinfo", &["-h", "-N", "-o", "%N %T"]);
        let text = String::from_utf8_lossy(&out.stdout);
        let idle_count = text.lines().filter(|l| l.ends_with(" idle")).count();
        (idle_count == 2).then_some(())
    });

    let filler_id = site
        .text("sbatch", &["--parsable", "-N2", "--wrap", "true"])
        .trim()
        .to_owned();
    site.finish(&filler_id);
    assert_eq!(
        site.text("sacct", &["-XnP", "-j", &filler_id, "-o", "State"]),
        "COMPLETED\n"
    );
    assert_eq!(
        site.text("squeue", &["-h", "-j", &live_id, "-o", "%T"]),
        "RUNNING\n"
    );

    // 3. Running job expand: grow from `1` to `2` nodes and verify survival across WAL restart.
    until("two nodes are idle before expand", || {
        let out = site.run("sinfo", &["-h", "-N", "-o", "%N %T"]);
        let text = String::from_utf8_lossy(&out.stdout);
        let idle_count = text.lines().filter(|l| l.ends_with(" idle")).count();
        (idle_count == 2).then_some(())
    });
    site.text("scontrol", &["update", &update_live, "NumNodes=2"]);
    until("live job expands to 2 nodes", || {
        let out = site.run("squeue", &["-h", "-j", &live_id, "-o", "%D"]);
        (String::from_utf8_lossy(&out.stdout).trim() == "2").then_some(())
    });

    site.signal(ctld, Signal::KILL);
    site.reap(ctld);
    site.start("ctld", "a", &["--name", "ctl"]);
    wait_for_state(&site, &live_id, "RUNNING");
    assert_eq!(
        site.text("squeue", &["-h", "-j", &live_id, "-o", "%D"]),
        "2\n"
    );

    std::fs::write(&gate, "done\n").unwrap();
    site.finish(&live_id);
    assert_eq!(
        site.text("sacct", &["-XnP", "-j", &live_id, "-o", "State"]),
        "COMPLETED\n"
    );
}
