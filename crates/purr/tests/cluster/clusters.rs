//! Several clusters that know each other.

use crate::harness::{Cluster, Plan, can_run, keygen, reserve_port};

/// Two clusters that let each other in, with one and with two nodes.
fn neighbours() -> (Cluster, Cluster) {
    let shared = tempfile::tempdir().unwrap();
    let key = shared.keep().join("pair.key");
    keygen(&key);
    let (alpha_port, beta_port) = (reserve_port(), reserve_port());
    let peer = |name: &str, port: u16| {
        let key = key.display();
        format!("PeerCluster={name} Controller=127.0.0.1:{port} KeyFile={key}\n")
    };
    let alpha = Plan {
        own: peer("beta", beta_port.local_addr().unwrap().port()),
        ..Plan::default()
    };
    let beta = Plan {
        name: "beta".into(),
        nodes: vec![2, 2],
        own: peer("alpha", alpha_port.local_addr().unwrap().port()),
        conf: "FirstJobId=500\n".into(),
        ..Plan::default()
    };
    let alpha = Cluster::prepared(alpha, alpha_port).started();
    (alpha, Cluster::prepared(beta, beta_port).started())
}

#[test]
fn commands_reach_other_clusters() {
    if !can_run() {
        return;
    }
    let (alpha, beta) = neighbours();
    let here = alpha.sbatch(&["-H"], "true");
    let said = alpha
        .run("sbatch", &["-M", "beta", "-H", "--wrap=true"])
        .ok();
    assert_eq!(said, "Submitted batch job 500 on cluster beta\n");
    assert_eq!(
        beta.run("squeue", &["-h", "-o", "%i %T"]).ok(),
        "500 PENDING\n"
    );

    let both = alpha.run("squeue", &["-M", "all", "-o", "%i"]).ok();
    let want = format!("CLUSTER: alpha\nJOBID\n{here}\n\nCLUSTER: beta\nJOBID\n500\n");
    assert_eq!(both, want);
    let unknown = alpha.run("squeue", &["-M", "gamma"]);
    assert_eq!(unknown.code, 1);
    assert!(
        unknown.err.contains("gamma") && unknown.err.contains("beta"),
        "{unknown:?}"
    );

    alpha.run("scancel", &["-M", "beta", "500"]).ok();
    assert!(beta.sacct(500, "State").starts_with("CANCELLED"));
    assert_eq!(alpha.shown(here, "JobState"), "PENDING");
}

#[test]
fn srun_runs_on_another_cluster() {
    if !can_run() {
        return;
    }
    let (alpha, _beta) = neighbours();
    let show = "echo $SLURM_CLUSTER_NAME $SLURMD_NODENAME; cat; exit $SLURM_PROCID";
    let args = ["-M", "beta", "-N2", "sh", "-c", show];
    let said = alpha.run_with("srun", &args, "");
    let mut lines: Vec<&str> = said.out.lines().collect();
    lines.sort_unstable();
    assert_eq!(lines, ["beta n0", "beta n1"], "{said:?}");
    assert_eq!(said.code, 1);

    let shell = "srun sh -c 'echo $SLURMD_NODENAME'; squeue -h -o %i; echo $SLURM_JOB_ID";
    let said = alpha.run("salloc", &["-M", "beta", "-w", "n1", "sh", "-c", shell]);
    let lines: Vec<&str> = said.out.lines().collect();
    assert_eq!(lines[0], "n1", "{said:?}");
    assert_eq!(lines.last(), lines.get(lines.len() - 2), "{said:?}");
}

#[test]
fn a_cluster_that_is_away_is_named() {
    if !can_run() {
        return;
    }
    let (alpha, beta) = neighbours();
    alpha.sbatch(&["-H"], "true");
    drop(beta);
    let said = alpha.run("squeue", &["-M", "all", "-h", "-o", "%i"]);
    assert_eq!((said.code, said.out.lines().count()), (1, 1), "{said:?}");
    assert!(said.err.contains("beta"), "{said:?}");
}

/// A host that belongs to no cluster, such as a laptop, has a `purr.conf` that names one, and
/// nothing else.
#[test]
fn a_laptop_needs_only_a_purr_conf() {
    if !can_run() {
        return;
    }
    let laptop = tempfile::tempdir().unwrap();
    let at = |name: &str| laptop.path().join(name);
    keygen(&at("lab.key"));
    let listener = reserve_port();
    let port = listener.local_addr().unwrap().port();
    let lab = Plan {
        name: "lab".into(),
        own: format!("PeerCluster=laptop KeyFile={}\n", at("lab.key").display()),
        ..Plan::default()
    };
    let mut lab = Cluster::prepared(lab, listener).started();
    let line = format!("PeerCluster=lab Controller=127.0.0.1:{port} KeyFile=lab.key\n");
    std::fs::write(at("purr.conf"), line).unwrap();
    // From here on the commands are typed on the laptop.
    let _login = lab.log_in(&at("purr.conf"), &at("run"));
    lab.wait("the laptop reaches the cluster", |lab| {
        lab.run("sinfo", &["-h"]).code == 0
    });

    let job = lab.sbatch(&[], "echo from the laptop");
    lab.wait_state(job, &["COMPLETED"]);
    lab.wait_file(&format!("slurm-{job}.out"), "from the laptop\n");
    let held = lab.sbatch(&["-H"], "true");
    let listed = lab.run("squeue", &["-h", "-o", "%i %T"]).ok();
    assert_eq!(listed, format!("{held} PENDING\n"));
    lab.run("scancel", &[&held.to_string()]).ok();
    assert!(lab.sacct(held, "State").starts_with("CANCELLED"));

    let said = lab.run("srun", &["sh", "-c", "echo $SLURM_CLUSTER_NAME; exit 7"]);
    assert_eq!((said.code, said.out.as_str()), (7, "lab\n"), "{said:?}");
    // Named or not, it is the one cluster, and listed once.
    let all = lab.run("squeue", &["-M", "all", "-o", "%i"]).ok();
    assert_eq!(all, "CLUSTER: lab\nJOBID\n");
    let said = lab.run("srun", &["-M", "lab", "echo", "by name"]);
    assert_eq!((said.code, said.out.as_str()), (0, "by name\n"), "{said:?}");

    // What is not on the laptop says nothing about the job.
    let nowhere = [
        "-D",
        "/not/on/the/laptop",
        "-o",
        "/dev/null",
        "--wrap",
        "true",
    ];
    let said = lab.run("sbatch", &nowhere);
    assert_eq!((said.code, said.err.as_str()), (0, ""), "{said:?}");

    let inside = "srun sh -c 'echo $SLURMD_NODENAME'; echo $SLURM_CLUSTER_NAME";
    let said = lab.run("salloc", &["sh", "-c", inside]);
    assert_eq!((said.code, said.out.as_str()), (0, "n0\nlab\n"), "{said:?}");

    let running = lab.sbatch(&[], "sleep 60");
    lab.wait_state(running, &["RUNNING"]);
    let id = running.to_string();
    let said = lab.run("purr", &["shell", &id, "sh", "-c", "echo $SLURM_JOB_ID"]);
    assert_eq!(said.out, format!("{id}\n"), "{said:?}");
    lab.run("scancel", &[&id]).ok();

    // A program on the laptop, held to a scope on the cluster.
    lab.run("purr", &["agent", "start", "bot", "--jobs", "2"])
        .ok();
    let mut run = lab.command("purr", &["agent", "run", "--", "echo", "done"]);
    run.env("PURR_SCOPE", "bot");
    let said = lab.finish(run, "");
    assert_eq!((said.code, said.err.as_str()), (0, ""), "{}", said.out);
    assert!(said.out.contains(r#""scope":"bot""#), "{}", said.out);
    assert!(said.out.contains(r#""tail":"done\n""#), "{}", said.out);
}
