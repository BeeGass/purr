//! Several clusters that know each other.

use crate::harness::{Cluster, Plan, can_run, free_port, keygen};

/// Two clusters that let each other in, with one and with two nodes.
fn neighbours() -> (Cluster, Cluster) {
    let shared = tempfile::tempdir().unwrap();
    let key = shared.keep().join("pair.key");
    keygen(&key);
    let ports = [free_port(), free_port()];
    let peer = |name: &str, port: u16| {
        let key = key.display();
        format!("PeerCluster={name} Controller=127.0.0.1:{port} KeyFile={key}\n")
    };
    let alpha = Plan {
        own: peer("beta", ports[1]),
        ..Plan::default()
    };
    let beta = Plan {
        name: "beta".into(),
        nodes: vec![2, 2],
        own: peer("alpha", ports[0]),
        conf: "FirstJobId=500\n".into(),
        ..Plan::default()
    };
    let alpha = Cluster::prepared(alpha, ports[0]).started();
    (alpha, Cluster::prepared(beta, ports[1]).started())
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
