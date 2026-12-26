//! A reservation against real daemons: others wait for it, its own job runs and is cut where
//! it ends, and then the others start.

use crate::harness::{Cluster, can_run};

#[test]
fn a_reservation_keeps_its_node_and_ends_its_jobs_with_it() {
    if !can_run() {
        return;
    }
    let c = Cluster::single();
    let me = rustix::process::getuid().as_raw().to_string();
    let users = format!("users={me}");
    // One for later, without a name: made, changed, shown and gone again.
    let later = [
        "create",
        "reservation",
        &users,
        "nodes=ALL",
        "starttime=now+1hour",
        "duration=10",
    ];
    let name = format!("resv_{me}_1");
    let made = c.run("scontrol", &later).ok();
    assert_eq!(made, format!("Reservation created: {name}\n"));
    let which = format!("ReservationName={name}");
    let change = ["update", &which, "duration=20", "flags+=daily"];
    assert_eq!(c.run("scontrol", &change).ok(), "Reservation updated.\n");
    let shown = c
        .run("scontrol", &["show", "-o", "reservation", &name])
        .ok();
    assert!(shown.contains(" Duration=00:20:00 Nodes=n0 "), "{shown}");
    assert!(shown.contains(" Flags=DAILY "), "{shown}");
    assert_eq!(c.run("scontrol", &["delete", &which]).ok(), "");
    let gone = c.run("scontrol", &["delete", "reservation", &name]);
    let why = "delete_reservation reservation: Requested reservation is invalid\n";
    assert_eq!((gone.code, gone.err.as_str()), (1, why));
    // A program reads one line for each thing it does.
    let asked = |args: &[&str]| {
        let mut command = c.command("scontrol", args);
        command.env("PURR_AGENT", "1");
        c.finish(command, "")
    };
    let made = format!("{{\"ok\":true,\"reservation\":\"{name}\"}}\n");
    assert_eq!(asked(&later).ok(), made);
    let shown = asked(&["show", "reservation"]).ok();
    assert!(shown.contains("\"state\":\"INACTIVE\""), "{shown}");
    assert_eq!(asked(&["delete", &which]).ok(), "{\"ok\":true}\n");
    let gone = asked(&["delete", &which]);
    assert_eq!((gone.code, gone.err.as_str()), (1, ""), "{}", gone.out);
    assert!(
        gone.out.contains("\"code\":\"RESERVATION\""),
        "{}",
        gone.out
    );
    let create = [
        "create",
        "reservationname=course",
        "nodes=n0",
        &users,
        "starttime=now+2",
        "endtime=now+8",
    ];
    assert_eq!(
        c.run("scontrol", &create).ok(),
        "Reservation created: course\n"
    );
    // Submitted before it begins, both wait: one for it, the other because it could not be
    // over by then.
    let inside = c.sbatch(
        &["--reservation=course", "-o", "in"],
        "echo inside; sleep 60",
    );
    let outside = c.sbatch(&["-o", "out"], "echo outside");
    let moved = c.sbatch(&["--reservation=course", "-o", "moved"], "echo moved");
    let take_out = ["update", &format!("JobId={moved}"), "ReservationName="];
    c.run("scontrol", &take_out).ok();
    assert!(
        !c.run("squeue", &["-h", "-o", "%i %v"])
            .ok()
            .contains(&format!("{moved} course"))
    );
    assert_eq!(c.shown(inside, "Reservation"), "course");
    let why = c.run("purr", &["why", &inside.to_string()]).ok();
    assert!(
        why.contains("its reservation course, which begins at"),
        "{why}"
    );
    let why = c.run("purr", &["why", &outside.to_string()]).ok();
    assert!(why.contains("Reservation course keeps n0 from it"), "{why}");
    let listed = c.run("squeue", &["-h", "-j", &outside.to_string(), "-o", "%r"]);
    let kept = "ReqNodeNotAvail, May be reserved for other job\n";
    assert_eq!(listed.ok(), kept);

    c.wait_state(inside, &["RUNNING"]);
    let limit = c.shown(inside, "TimeLimit");
    assert!(limit.starts_with("00:00:0"), "not cut: {limit}");
    let listed = c.run("sinfo", &["-h", "-T"]).ok();
    assert!(listed.starts_with("course "), "{listed}");
    assert!(listed.contains(" ACTIVE "), "{listed}");
    // With a `-` while room is planned there for the job that waits.
    let nodes = c.run("sinfo", &["-h", "-N", "-o", "%t %i"]).ok();
    assert!(
        nodes.starts_with("mix") && nodes.ends_with(" course\n"),
        "{nodes}"
    );
    let queued = c.run("squeue", &["-h", "-R", "course", "-o", "%i %v"]).ok();
    assert_eq!(queued, format!("{inside} course\n"));
    assert_eq!(c.sacct(outside, "State"), "PENDING");

    // Its end is that of its job; then the node is free for the other.
    c.wait_state(inside, &["TIMEOUT"]);
    c.wait_state(outside, &["COMPLETED"]);
    c.wait_state(moved, &["COMPLETED"]);
    assert_eq!(c.sacct(inside, "Reservation"), "course");
    assert_eq!(c.read("out"), "outside\n");
    let shown = c.run("scontrol", &["show", "reservation"]).ok();
    assert_eq!(shown, "No reservations in the system\n");
}

#[test]
fn a_maintenance_lets_in_only_whom_it_is_for() {
    if !can_run() {
        return;
    }
    let c = Cluster::single();
    let users = format!("users={}", rustix::process::getuid().as_raw());
    let create = [
        "create",
        "reservationname=repair",
        "nodes=ALL",
        &users,
        "starttime=now",
        "duration=60",
        "flags=maint,daily",
    ];
    let made = c.run("scontrol", &create).ok();
    assert_eq!(made, "Reservation created: repair\n");
    assert_eq!(c.run("sinfo", &["-h", "-o", "%T"]).ok(), "maint\n");
    let outside = c.sbatch(&["-t1", "-o", "out"], "echo outside");
    let why = "ReqNodeNotAvail, Reserved for maintenance\n";
    assert_eq!(c.run("squeue", &["-h", "-o", "%r"]).ok(), why);

    let inside = "--reservation=repair";
    let said = c.run("salloc", &["-Q", inside, "srun", "echo", "repairs"]);
    let said = (said.code, said.out.as_str(), said.err.as_str());
    assert_eq!(said, (0, "repairs\n", ""));
    assert_eq!(c.run("srun", &[inside, "echo", "tests"]).ok(), "tests\n");
    let tested = c.sbatch(&[inside, "-o", "in"], "echo $SLURM_JOB_RESERVATION");
    c.wait_state(tested, &["COMPLETED"]);
    assert_eq!(c.read("in"), "repair\n");
    assert_eq!(c.shown(outside, "JobState"), "PENDING");

    c.run("scontrol", &["delete", "reservation", "repair"]).ok();
    c.wait_state(outside, &["COMPLETED"]);
    assert_eq!(c.read("out"), "outside\n");
}
