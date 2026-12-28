//! Licences against real daemons: what holds them, what waits for them, and what each command
//! says about them.

use crate::harness::{Cluster, Plan, can_run};

#[test]
fn site_budgets_reserve_once_per_job_and_replay_while_the_owner_runs() {
    if !can_run() {
        return;
    }
    let c = Cluster::new(Plan {
        nodes: vec![2, 2],
        own: "Budget=row Partitions=ALL Watts=600 DefaultWatts=100 IoMiBps=100 NetworkMbps=500\n"
            .into(),
        ..Plan::default()
    });
    let holder = c.sbatch(
        &[
            "-N2",
            "-n2",
            "--power-watts=500",
            "--io-mibps=90",
            "--network-mbps=200",
            "-o",
            "reserved",
        ],
        "echo ready; sleep 90",
    );
    c.wait_file("reserved", "ready");
    let blocked = c.sbatch(&["--power-watts=200"], "true");
    let name = "purr.budget.row.watts";
    let check = |c: &Cluster| {
        let held = c.run("scontrol", &["show", "licenses", name]).ok();
        assert!(held.contains("Total=600 Used=500 Free=100"), "{held}");
        let config = c.run("scontrol", &["show", "config"]).ok();
        assert!(
            config.contains("row Partitions=main Watts=600 DefaultWatts=100"),
            "{config}"
        );
        assert_eq!(c.shown(holder, "PowerWatts"), "500");
        assert_eq!(c.shown(blocked, "JobState"), "PENDING");
        let why = c.run("purr", &["why", &blocked.to_string()]).ok();
        assert!(why.contains(name), "{why}");
    };
    check(&c);
    c.controller.as_ref().unwrap().restart();
    c.wait("the nodes rejoined the controller", |c| {
        c.run("sinfo", &["-h", "-o", "%t"]).out.contains("mix")
    });
    check(&c);
    c.run("scancel", &[&holder.to_string()]).ok();
    c.wait_state(blocked, &["COMPLETED"]);
    let over = c.run("sbatch", &["--network-mbps=501", "--wrap=true"]);
    assert_ne!(over.code, 0);
}

#[test]
fn jobs_wait_for_licences_and_every_command_says_so() {
    if !can_run() {
        return;
    }
    let c = Cluster::new(Plan {
        conf: "Licenses=tool:2,disk".into(),
        ..Plan::default()
    });
    let shown = c.run("scontrol", &["show", "licenses"]).ok();
    let free = "LicenseName=disk\n    Total=1 Used=0 Free=1 Reserved=0 Remote=no\n\
                LicenseName=tool\n    Total=2 Used=0 Free=2 Reserved=0 Remote=no\n";
    assert_eq!(shown, free);
    let held = c.sbatch(
        &["-L", "tool:2", "-o", "held"],
        "echo has $SLURM_JOB_LICENSES; sleep 60",
    );
    c.wait_file("held", "has tool:2\n");
    let waits = c.sbatch(&["--licenses=tool", "-o", "waited"], "echo ran");
    let (held_id, waits_id) = (held.to_string(), waits.to_string());
    let listed = ["-h", "-j", &waits_id, "-o", "%r %W"];
    c.wait("it says what it waits for", |c| {
        c.run("squeue", &listed).ok() == "Licenses tool\n"
    });
    let by_licence = c.run(
        "squeue",
        &["-h", "-L", "tool,nosuch", "-o", "%i", "-S", "i"],
    );
    assert_eq!(by_licence.ok(), format!("{held_id}\n{waits_id}\n"));
    assert_eq!(c.run("squeue", &["-h", "-L", "disk"]).ok(), "");
    assert_eq!(c.shown(held, "LicensesAlloc"), "tool:2");
    assert_eq!(c.shown(waits, "Licenses"), "tool");
    assert_eq!(c.shown(waits, "LicensesAlloc"), "(null)");
    let why = c.run("purr", &["why", &waits_id]).ok();
    let short = "It waits for licenses: 1 of license tool (0 of 2 free now).";
    assert!(why.contains(short), "{why}");
    let shown = c.run("scontrol", &["show", "licenses", "tool"]).ok();
    let taken = "LicenseName=tool\n    Total=2 Used=2 Free=0 Reserved=0 Remote=no\n";
    assert_eq!(shown, taken);
    let wrong = c.run("srun", &["-L", "tool:3", "true"]);
    assert_eq!(wrong.code, 1);
    assert!(
        wrong.err.contains("Invalid license specification"),
        "{}",
        wrong.err
    );
    // One job's licences go to the next when it asks for others.
    let update = ["update", &format!("JobId={held}"), "Licenses=disk"];
    assert_eq!(c.run("scontrol", &update).ok(), "");
    c.wait_state(waits, &["COMPLETED"]);
    assert_eq!(c.sacct(waits, "Licenses"), "tool");
    let tres = c.sacct(waits, "AllocTRES");
    assert!(tres.contains("license/tool=1"), "{tres}");
    c.run("scancel", &[&held_id]).ok();
    c.wait_state(held, &["CANCELLED"]);
}

#[test]
fn a_reservation_of_licences_alone_keeps_them_for_its_jobs() {
    if !can_run() {
        return;
    }
    let c = Cluster::new(Plan {
        conf: "Licenses=tool:2".into(),
        ..Plan::default()
    });
    let me = rustix::process::getuid().as_raw().to_string();
    let create = [
        "create",
        "reservationname=seats",
        &format!("users={me}"),
        "starttime=now",
        "duration=10",
        "licenses=tool:2",
        "flags=license_only",
    ];
    let made = c.run("scontrol", &create).ok();
    assert_eq!(made, "Reservation created: seats\n");
    let shown = c
        .run("scontrol", &["show", "-o", "reservation", "seats"])
        .ok();
    for part in [" Nodes=(null) ", " Flags=ANY_NODES ", " Licenses=tool:2 "] {
        assert!(shown.contains(part), "{shown}");
    }
    let listed = c.run("scontrol", &["show", "licenses"]).ok();
    assert!(listed.contains(" Reserved=2 "), "{listed}");
    let outside = c.sbatch(&["-L", "tool", "-o", "outside"], "echo ran");
    let inside = c.sbatch(
        &["--reservation=seats", "-L", "tool:2", "-o", "inside"],
        "echo ran; sleep 2",
    );
    c.wait_state(inside, &["COMPLETED"]);
    assert_eq!(c.shown(outside, "Reason"), "Licenses");
    c.run("scontrol", &["delete", "ReservationName=seats"]).ok();
    c.wait_state(outside, &["COMPLETED"]);
}
