//! Real unprivileged private daemons. Only the test's control socket,
//! spool, peer gates and processes are used here.
#![cfg(target_os = "linux")]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod common;

use common::{Site, free_port, until};
use purr_core::ids::{JobId, Run};
use purr_core::msg::CancelOpening;
use purr_core::step::{FromStep, Knock};
use purr_net::Conn;
use rustix::process::Signal;
use std::fs;
use std::time::Duration;

fn configured(width: u8) -> Site {
    let nodes = (0..3)
        .map(|i| {
            format!(
                "NodeName=n{i} NodeAddr=127.0.0.1 Port={} CPUs=2 RealMemory=1000",
                free_port()
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    let extra = format!(
        "SlurmctldHost=control(127.0.0.1)\nSlurmctldPort={}\nSlurmdTimeout=45\nKillWait=1",
        free_port()
    );
    let site = Site::new(&nodes, &extra);
    let key = site.path("key").display().to_string();
    Site::binary(&["keygen", &key]);
    fs::write(
        site.path("purr.conf"),
        format!("KeyFile={key}\nLaunchTree={width}\n"),
    )
    .unwrap();
    site
}

fn cluster(width: u8) -> (Site, usize, [usize; 2]) {
    let mut site = configured(width);
    let master = site.start("ctld", "a", &[]);
    let nodes = ["n0", "n1"].map(|node| site.start("noded", node, &["--name", node]));
    (site, master, nodes)
}

fn log(site: &Site, machine: &str) -> String {
    let role = if machine == "a" { "ctld" } else { "noded" };
    fs::read_to_string(site.path(&format!("{machine}/{role}.log"))).unwrap_or_default()
}

fn ready(site: &Site) {
    until("all private nodes have registered", || {
        let out = site.run("sinfo", &["-Nh", "-o", "%T"]);
        (String::from_utf8_lossy(&out.stdout).matches("idle").count() == 3).then_some(())
    });
}

fn launch(site: &Site) -> String {
    ready(site);
    let id = site.text(
        "sbatch",
        &[
            "--parsable",
            "-N3",
            "-n3",
            "-t2",
            "--wrap=exec /bin/sleep 60",
        ],
    );
    let id = id.trim().to_owned();
    site.text("scontrol", &["wait_job", &id]);
    id
}

fn finish(site: &Site, id: &str) {
    until("cancellation recorded", || {
        let out = site.run("sacct", &["-X", "-n", "-P", "-j", id, "-o", "State"]);
        (out.status.success() && String::from_utf8_lossy(&out.stdout).starts_with("CANCELLED"))
            .then_some(())
    });
    ready(site);
}

fn cut(site: &Site, node: &str) {
    let run = site.path(&format!("{node}/run"));
    fs::rename(run.join("gate.sock"), run.join("away.sock")).unwrap();
}

#[test]
fn only_a_committed_owner_cancel_can_traverse_two_hops() {
    let (mut site, _, _) = cluster(1);
    site.start("noded", "n2", &["--name", "n2"]);
    let id = launch(&site);
    let run = Run {
        job: JobId(id.parse().unwrap()),
        attempt: 0,
    };
    // The test and the daemons have the same Unix uid. A client speaking
    // a relay message on the local user socket still has no such authority.
    let forged = Knock::CancelRelay(run, CancelOpening([0; 32]));
    let mut local = Conn::connect(&site.path("n2/run/node.sock")).unwrap();
    local
        .stream()
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    local.send(&forged).unwrap();
    assert!(matches!(
        local.recv::<FromStep>().unwrap(),
        Some(FromStep::Refused(_))
    ));
    // Even a real, authenticated cluster tunnel is insufficient by itself.
    let mut peer = Conn::connect(&site.path("n1/run/gate.sock")).unwrap();
    peer.stream()
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    peer.send("n2").unwrap();
    peer.send(&forged).unwrap();
    let _ = peer.recv::<FromStep>();
    site.text("scontrol", &["wait_job", &id]);
    site.text("scancel", &[&id]);
    finish(&site, &id);
    for (node, rank) in [("n1", 1), ("n2", 2)] {
        let messages = log(&site, node);
        let receipt = format!("received owner cancellation {run} from a relay for rank {rank}");
        assert_eq!(messages.matches(&receipt).count(), 1, "{messages}");
    }
    assert!(!log(&site, "a").contains("direct cancellation retry"));
}

#[test]
fn lost_middle_hop_retries_the_leaf_directly() {
    let (mut site, _, _) = cluster(1);
    site.start("noded", "n2", &["--name", "n2"]);
    let id = launch(&site);
    cut(&site, "n1");
    site.text("scancel", &[&id]);
    finish(&site, &id);
    assert!(log(&site, "n1").contains("received owner cancellation"));
    let master = log(&site, "a");
    assert!(
        master.contains(&format!("direct cancellation retry for {id}.0 rank 2")),
        "{master}"
    );
    assert!(!log(&site, "n2").contains("received owner cancellation"));
}

#[test]
fn committed_cancel_survives_a_controller_crash_with_unreachable_leaf() {
    let (mut site, master, _) = cluster(1);
    let leaf = site.start("noded", "n2", &["--name", "n2"]);
    let id = launch(&site);
    cut(&site, "n1");
    site.signal(leaf, Signal::STOP);
    let response = site.run("scancel", &[&id]);
    site.signal(master, Signal::KILL);
    site.reap(master);
    site.signal(leaf, Signal::CONT);
    assert!(response.status.success(), "{response:?}");
    site.start("ctld", "a", &[]);
    finish(&site, &id);
    assert!(!log(&site, "n2").contains("received owner cancellation"));
}

#[test]
fn changed_daemon_connection_reverts_the_whole_run_to_direct_control() {
    let (mut site, _, _) = cluster(1);
    let leaf = site.start("noded", "n2", &["--name", "n2"]);
    let id = launch(&site);
    site.signal(leaf, Signal::KILL);
    site.reap(leaf);
    site.start("noded", "n2", &["--name", "n2"]);
    until("the new leaf registered", || {
        (log(&site, "a").matches("node n2 registered").count() >= 2).then_some(())
    });
    site.text("scontrol", &["wait_job", &id]);
    site.text("scancel", &[&id]);
    finish(&site, &id);
    assert!(!log(&site, "n1").contains("received owner cancellation"));
    assert!(!log(&site, "a").contains("direct cancellation retry"));
}

#[test]
fn a_stalled_sibling_does_not_delay_other_branches_or_release_the_allocation() {
    let (mut site, _, nodes) = cluster(2);
    site.start("noded", "n2", &["--name", "n2"]);
    let id = launch(&site);
    site.signal(nodes[1], Signal::STOP);
    site.text("scancel", &[&id]);
    until("other sibling received its order", || {
        log(&site, "n2")
            .contains("received owner cancellation")
            .then_some(())
    });
    let held = site.run("squeue", &["-h", "-j", &id, "-o", "%i"]);
    site.signal(nodes[1], Signal::CONT);
    assert!(held.status.success() && String::from_utf8_lossy(&held.stdout).contains(&id));
    finish(&site, &id);
}

#[test]
fn restart_without_a_durable_cancellation_does_not_revoke_a_live_job() {
    let (mut site, master, _) = cluster(1);
    site.start("noded", "n2", &["--name", "n2"]);
    let id = launch(&site);
    site.signal(master, Signal::KILL);
    site.reap(master);
    site.start("ctld", "a", &[]);
    until("all three nodes registered again", || {
        (log(&site, "a").matches(" registered").count() >= 6).then_some(())
    });
    site.text("scontrol", &["wait_job", &id]);
    site.text("scancel", &[&id]);
    finish(&site, &id);
    assert!(!log(&site, "n1").contains("received owner cancellation"));
    assert!(!log(&site, "a").contains("direct cancellation retry"));
}

#[test]
fn disabled_tree_keeps_direct_delivery() {
    let (mut site, _, _) = cluster(0);
    site.start("noded", "n2", &["--name", "n2"]);
    let id = launch(&site);
    cut(&site, "n0");
    site.text("scancel", &[&id]);
    finish(&site, &id);
    assert!(!log(&site, "a").contains("direct cancellation retry"));
    assert!(!log(&site, "n2").contains("from a relay"));
}

#[test]
#[ignore = "set PURR_OLD_NODE to the prior protocol-4 purr binary"]
fn a_new_daemon_can_cancel_a_shepherd_launched_by_an_older_daemon() {
    // New work requires matching daemon protocols. Launch on the old
    // controller first, then leave all three supervisors alive during upgrade.
    let old =
        std::path::PathBuf::from(std::env::var_os("PURR_OLD_NODE").expect("set PURR_OLD_NODE"));
    let mut site = configured(1);
    let previous = site.start_with(&old, "ctld", "a", &[]);
    let names = ["n0", "n1", "n2"];
    let workers = names.map(|n| site.start_with(&old, "noded", n, &["--name", n]));
    let id = launch(&site);
    for process in std::iter::once(previous).chain(workers) {
        site.signal(process, Signal::KILL);
        site.reap(process);
    }
    site.start("ctld", "a", &[]);
    for n in names {
        site.start("noded", n, &["--name", n]);
    }
    until("new daemon reattached to old supervisor", || {
        (log(&site, "a").matches("node n2 registered").count() >= 2).then_some(())
    });
    site.text("scontrol", &["wait_job", &id]);
    site.text("scancel", &[&id]);
    finish(&site, &id);
    assert!(!log(&site, "n1").contains("received owner cancellation"));
}
