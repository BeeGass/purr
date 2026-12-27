//! Accounts against real daemons: who may submit, what a limit holds back, and that all of it
//! is there again after the controller was killed.

use std::process::Command;

use crate::harness::{Cluster, Plan, can_run};

fn login() -> String {
    let id = Command::new("id").arg("-un").output().unwrap();
    String::from_utf8(id.stdout).unwrap().trim().to_owned()
}

fn waits_for(c: &Cluster, job: u32) -> String {
    let job = job.to_string();
    c.run("squeue", &["-h", "-j", &job, "-o", "%T %r %a %q"])
        .line()
}

#[test]
fn accounts_and_their_limits_hold_jobs_of_real_clusters() {
    if !can_run() {
        return;
    }
    let c = Cluster::new(Plan {
        conf: "AccountingStorageEnforce=associations,limits,qos\n\
               PriorityType=priority/multifactor\nPriorityWeightFairshare=1000\n\
               PriorityWeightQOS=1000"
            .into(),
        ..Plan::default()
    });
    let me = login();
    let refused = c.run_with("sbatch", &[], "#!/bin/sh\n");
    assert_eq!(refused.code, 1);
    let why = "sbatch: error: Batch job submission failed: Invalid account or \
               account/partition combination specified\n";
    assert!(refused.err.starts_with(why), "{}", refused.err);

    let done = |args: &[&str]| c.run("sacctmgr", args).ok();
    done(&["-i", "add", "account", "sci", "description=science"]);
    done(&["-i", "add", "user", &me, "account=sci"]);
    done(&[
        "-i",
        "add",
        "qos",
        "small",
        "maxtrespu=cpu=2",
        "flags=denyonlimit",
    ]);
    done(&[
        "-i",
        "modify",
        "user",
        &me,
        "set",
        "maxjobs=1",
        "qos+=small",
    ]);
    let first = c.sbatch(&[], "sleep 30");
    let second = c.sbatch(&[], "sleep 30");
    c.wait_state(first, &["RUNNING"]);
    c.wait("the second waits for the limit", |c| {
        waits_for(c, second) == "PENDING AssocMaxJobsLimit sci normal"
    });
    let why = c.run("purr", &["why", &second.to_string()]).ok();
    assert!(why.contains("MaxJobs=1 of user"), "{why}");
    assert_eq!(c.shown(second, "Account"), "sci");
    assert_eq!(c.shown(second, "QOS"), "normal");

    // A QOS that denies what breaks its limits, and fair share for what waits.
    let big = c.run_with("sbatch", &["--qos=small", "-c", "4"], "#!/bin/sh\n");
    assert_eq!(big.code, 1);
    let why = "sbatch: error: QOSMaxCpuPerUserLimit\n";
    assert!(big.err.starts_with(why), "{}", big.err);
    let waiting = c.run("sprio", &["-h", "-o", "%i %F"]).ok();
    assert!(waiting.starts_with(&format!("{second} ")), "{waiting}");

    // Everything is still so when the controller comes back.
    c.controller.as_ref().unwrap().crash();
    c.wait("the controller answers", |c| {
        c.run("scontrol", &["ping"]).code == 0
    });
    c.wait("the second waits for the limit again", |c| {
        waits_for(c, second) == "PENDING AssocMaxJobsLimit sci normal"
    });
    let limits = done(&[
        "-n",
        "-P",
        "show",
        "assoc",
        "where",
        &format!("user={me}"),
        "format=maxjobs",
    ]);
    assert_eq!(limits, "1\n");

    // The limit that is lifted lets the job start at once.
    done(&["-i", "modify", "user", &me, "set", "maxjobs=-1"]);
    c.wait_state(second, &["RUNNING"]);
    let shares = c
        .run(
            "sshare",
            &["-n", "-P", "-A", "sci", "-o", "account,rawusage"],
        )
        .ok();
    // The account column is indented by depth, also with -P, as in Slurm.
    assert!(shares.trim_start().starts_with("sci|"), "{shares}");
    for job in [first, second] {
        c.run("scancel", &[&job.to_string()]).ok();
        c.wait_state(job, &["CANCELLED"]);
        assert_eq!(c.sacct(job, "Account,QOS"), "sci|normal");
    }
    let report = [
        "-n",
        "-P",
        "-t",
        "seconds",
        "cluster",
        "AccountUtilizationByUser",
        "start=today",
    ];
    let used = c.run("sreport", &report).ok();
    assert!(used.lines().any(|l| l.contains("|sci|")), "{used}");
}
