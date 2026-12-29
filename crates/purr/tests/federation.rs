//! Two private, authenticated controllers with distinct schedulers and logs.

#![cfg(target_os = "linux")]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod common;

use common::{Site, free_port, hostname, until};
use purr_net::json::{Value, parse};
use rustix::process::Signal;
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::{Duration, Instant};

fn site(
    name: &str,
    tag: &str,
    controller: TcpListener,
    other: &str,
    peer: u16,
    keys: &Path,
) -> Site {
    let host = hostname();
    let port = controller.local_addr().unwrap().port();
    let node_port = TcpListener::bind("127.0.0.1:0").unwrap();
    let conf =
        format!("ClusterName={name}\nSlurmctldHost={host}\nSlurmctldPort={port}\nMinJobAge=1");
    let node = format!(
        "NodeName={host} Port={} RealMemory=2000 CPUs=4 Feature={tag}",
        node_port.local_addr().unwrap().port()
    );
    let mut site = Site::new(&node, &conf);
    site.reserve(controller);
    site.reserve(node_port);
    let path = keys.display();
    let own = format!(
        "PeerCluster={other} Controller=127.0.0.1:{peer} KeyFile={path}/peer\nFederation=lab Home=alpha Sites=alpha,beta KeyFile={path}/dispatch\n"
    );
    std::fs::write(site.path("purr.conf"), own).unwrap();
    site
}

fn pair() -> (tempfile::TempDir, Site, Site) {
    let keys = tempfile::tempdir().unwrap();
    for name in ["peer", "dispatch"] {
        let path = keys.path().join(name);
        Site::binary(&["keygen", path.to_str().unwrap()]);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    let a = TcpListener::bind("127.0.0.1:0").unwrap();
    let b = TcpListener::bind("127.0.0.1:0").unwrap();
    let alpha_port = a.local_addr().unwrap().port();
    let beta_port = b.local_addr().unwrap().port();
    let alpha = site("alpha", "fabric_fast", a, "beta", beta_port, keys.path());
    let beta = site(
        "beta",
        "fabric_fast,data_model",
        b,
        "alpha",
        alpha_port,
        keys.path(),
    );
    (keys, alpha, beta)
}

fn ready(site: &Site) {
    until("both sites advertise their nodes", || {
        let output = site.run("sinfo", &["-M", "all", "-h", "-o", "%T"]);
        let text = String::from_utf8_lossy(&output.stdout);
        (output.status.success() && text.matches("idle").count() == 2).then_some(())
    });
}

fn summary(site: &Site, name: &str) -> Value {
    let text = site.text("federation", &["sites"]);
    assert!(!text.contains("seal") && !text.contains("KeyFile") && !text.contains("hostname"));
    let rows: Vec<_> = text
        .lines()
        .map(|line| parse(line.as_bytes()).unwrap())
        .collect();
    assert_eq!(rows.len(), 2);
    rows.into_iter()
        .find(|row| row.get("site").and_then(Value::as_str) == Some(name))
        .unwrap()
}

fn profile(site: &Site, name: &str, tag: &str) -> Value {
    until("a fresh aggregate profile from the other site", || {
        std::thread::sleep(Duration::from_millis(100));
        let item = summary(site, name);
        let row = item.get("capacity")?.as_array()?.first()?;
        let tags = row.get("datasets")?.as_array()?;
        if !tag.is_empty() && !tags.iter().any(|value| value.as_str() == Some(tag)) {
            return None;
        }
        (row.get("online")?.as_i64() == Some(1)).then(|| row.clone())
    })
}

#[test]
fn controllers_exchange_only_aggregates_and_strictly_recheck_a_reloaded_destination() {
    let (_keys, mut home, mut peer) = pair();
    home.start("daemon", "a", &[]);
    peer.start("daemon", "a", &[]);
    ready(&home);
    let row = profile(&home, "beta", "model");
    assert_eq!(row.get("cpus").unwrap().as_i64(), Some(4));
    assert_eq!(row.get("memory_mib").unwrap().as_i64(), Some(2000));
    assert_eq!(row.get("gpus").unwrap().as_i64(), Some(0));
    assert_eq!(row.get("idle").unwrap().as_i64(), Some(1));
    assert_eq!(
        row.get("fabrics").unwrap().as_array().unwrap()[0].as_str(),
        Some("fast")
    );
    let other = profile(&peer, "alpha", "");
    assert_eq!(other.get("datasets").unwrap().as_array().unwrap().len(), 0);

    // Controller-to-controller observations keep advancing without a submit.
    let active = home.text("sbatch", &["--parsable", "-c4", "-t1", "--wrap=sleep 60"]);
    let waiting = home.text("sbatch", &["--parsable", "-c4", "-t1", "--wrap=true"]);
    until("peer sees the occupied site and its queue", || {
        std::thread::sleep(Duration::from_millis(100));
        let a = summary(&peer, "alpha");
        let shape = a.get("capacity")?.as_array()?.first()?;
        (a.get("queued")?.as_i64()? > 0 && shape.get("idle")?.as_i64()? == 0).then_some(())
    });
    home.text("scancel", &[waiting.trim(), active.trim()]);

    // Old hints cannot supply an estimate, and new locality can win before
    // a fresh observation of a formerly ineligible site arrives.
    let old = std::fs::read_to_string(peer.conf()).unwrap();
    std::fs::write(peer.conf(), old.replace("data_model", "data_new")).unwrap();
    peer.text("scontrol", &["reconfigure"]);
    let args = |tag: &'static str| {
        [
            "submit",
            "--key=reload",
            tag,
            "--fabric=fast",
            "--",
            "--hold",
            "-t1",
            "--wrap=true",
        ]
    };
    assert!(
        !home
            .run("federation", &args("--dataset=model"))
            .status
            .success()
    );
    assert_eq!(home.text("federation", &["queue"]).trim(), "");
    assert!(
        home.text("federation", &args("--dataset=new"))
            .contains("\"site\":\"beta\"")
    );
    let _ = profile(&home, "beta", "new");
    let wrapped = home.text("--json", &["federation", "sites"]);
    assert!(
        wrapped.contains("\"method\":\"site_directory\"") && wrapped.contains("\"summaries\":2"),
        "{wrapped}"
    );
}

struct Paused<'a>(&'a Site, usize);

impl Drop for Paused<'_> {
    fn drop(&mut self) {
        self.0.signal(self.1, Signal::CONT);
    }
}

#[test]
fn a_stalled_peer_expires_without_blocking_an_unbound_job_or_authorizing_an_ineligible_site() {
    let (_keys, mut home, mut peer) = pair();
    home.start("daemon", "a", &[]);
    let remote = peer.start("daemon", "a", &[]);
    ready(&home);
    let _ = profile(&home, "beta", "model");
    peer.signal(remote, Signal::STOP);
    let paused = Paused(&peer, remote);
    let before = Instant::now();
    let own = home.run(
        "federation",
        &[
            "submit",
            "--key=fallback",
            "--fabric=fast",
            "--",
            "--hold",
            "-t1",
            "--wrap=true",
        ],
    );
    let elapsed = before.elapsed();
    let needs_beta = [
        "submit",
        "--key=mustwait",
        "--dataset=model",
        "--",
        "--hold",
        "-t1",
        "--wrap=true",
    ];
    let denied = home.run("federation", &needs_beta);
    let isolated = until("failed poll and expired hint", || {
        std::thread::sleep(Duration::from_millis(100));
        let row = summary(&home, "beta");
        (row.get("fresh")?.as_bool() == Some(false)
            && row.get("reachable")?.as_bool() == Some(false))
        .then_some(row)
    });
    home.text("scontrol", &["reconfigure"]);
    let forgotten = summary(&home, "beta");
    drop(paused);
    assert!(
        own.status.success() && String::from_utf8_lossy(&own.stdout).contains("\"site\":\"alpha\""),
        "{own:?}"
    );
    assert!(
        elapsed < Duration::from_secs(3),
        "healthy estimate waited for {elapsed:?}"
    );
    assert!(!denied.status.success(), "{denied:?}");
    assert!(isolated.get("capacity").is_none() && forgotten.get("capacity").is_none());
    assert_eq!(home.text("federation", &["queue"]).lines().count(), 1);
    let _ = profile(&home, "beta", "model");
    assert!(
        home.text("federation", &needs_beta)
            .contains("\"site\":\"beta\"")
    );
    assert_eq!(peer.text("squeue", &["-h", "-o", "%i"]), "1\n");
}

#[test]
fn scope_and_token_denials_cover_the_directory_and_do_not_leak_peer_state() {
    use purr_core::msg::{ErrorCode, PROTOCOL, Reply};
    use purr_net::{ClientMsg, Conn, Hello, Role, ServerMsg};
    let (_keys, mut home, _peer) = pair();
    home.start("daemon", "a", &[]);
    home.text("agent", &["start", "limited"]);
    for (request, expected) in [
        (
            ClientMsg::Enter {
                scope: "limited".into(),
                job: None,
            },
            ErrorCode::AccessDenied,
        ),
        (
            ClientMsg::Token {
                token: "invalid".into(),
                user: None,
            },
            ErrorCode::Authentication,
        ),
    ] {
        let mut conn = Conn::connect(&home.path("a/run/ctl.sock")).unwrap();
        conn.queue(&Hello {
            protocol: PROTOCOL,
            role: Role::Client,
        });
        conn.queue(&request);
        conn.send(&ClientMsg::SiteDirectory { summaries: true })
            .unwrap();
        let _ = conn.recv::<ServerMsg>().unwrap().unwrap();
        let reply = conn.recv::<ServerMsg>().unwrap().unwrap();
        assert!(matches!(reply, ServerMsg::Reply(Reply::Refused(e)) if e.code == expected));
    }
}

#[test]
fn the_job_survives_a_lost_site_and_a_racing_retry_never_runs_twice() {
    let (_keys, mut home, mut peer) = pair();
    let home_pid = home.start("daemon", "a", &[]);
    let peer_pid = peer.start("daemon", "a", &[]);
    ready(&home);
    let args = [
        "submit",
        "--key",
        "train",
        "--dataset",
        "model",
        "--fabric",
        "fast",
        "--",
        "--hold",
        "--partition=ma*",
        "-t1",
        "--wrap=echo ran >> runs",
    ];
    let callers: Vec<_> = (0..3)
        .map(|_| home.spawn_on("a", "federation", &args))
        .collect();
    for caller in callers {
        let said = Site::finished(caller, "federation");
        let answer = String::from_utf8_lossy(&said.stdout);
        assert!(
            said.status.success()
                && answer.contains("\"site\":\"beta\"")
                && answer.contains("\"job\":1"),
            "{said:?}"
        );
        assert!(!answer.contains("seal"));
    }
    assert_eq!(home.text("squeue", &["-h"]), "");
    assert_eq!(peer.text("squeue", &["-h", "-o", "%i"]), "1\n");
    home.signal(home_pid, Signal::KILL);
    home.reap(home_pid);
    let unavailable = peer.run("federation", &args);
    assert!(!unavailable.status.success(), "{unavailable:?}");
    home.start("daemon", "a", &[]);
    ready(&home);
    peer.signal(peer_pid, Signal::KILL);
    peer.reap(peer_pid);
    let missing = home.run("federation", &args);
    assert!(!missing.status.success(), "{missing:?}");
    assert_eq!(home.text("squeue", &["-h"]), "");
    peer.start("daemon", "a", &[]);
    ready(&home);
    let reused = home.text("federation", &args);
    assert!(reused.contains("\"job\":1"), "{reused}");
    peer.text("scontrol", &["release", "1"]);
    peer.finish("1");
    assert_eq!(std::fs::read_to_string(home.path("runs")).unwrap(), "ran\n");
    let again = home.text("federation", &args);
    assert!(again.contains("COMPLETED"), "{again}");
    assert_eq!(peer.text("federation", &["queue"]), again);
    assert_eq!(std::fs::read_to_string(home.path("runs")).unwrap(), "ran\n");
}

#[test]
fn a_broken_route_does_not_move_the_key_while_the_destination_is_alive() {
    let (_keys, mut home, mut peer) = pair();
    let first = home.start("daemon", "a", &[]);
    peer.start("daemon", "a", &[]);
    ready(&home);
    let args = [
        "submit",
        "--key=partition",
        "--dataset=model",
        "--",
        "--hold",
        "-t1",
        "--wrap=true",
    ];
    home.text("federation", &args);
    home.signal(first, Signal::KILL);
    home.reap(first);
    let path = home.path("purr.conf");
    let original = std::fs::read_to_string(&path).unwrap();
    let port = original
        .split_once("127.0.0.1:")
        .unwrap()
        .1
        .split_whitespace()
        .next()
        .unwrap();
    let broken = original.replace(
        &format!("127.0.0.1:{port}"),
        &format!("127.0.0.1:{}", free_port()),
    );
    std::fs::write(&path, broken).unwrap();
    let isolated = home.start("daemon", "a", &[]);
    let disconnected = home.run("federation", &args);
    assert!(!disconnected.status.success(), "{disconnected:?}");
    assert_eq!(peer.text("squeue", &["-h", "-o", "%i"]), "1\n");
    assert_eq!(home.text("squeue", &["-h"]), "");
    let stop = home.run("federation", &["cancel", "partition"]);
    assert!(!stop.status.success());
    let queue = home.run("federation", &["queue"]);
    assert!(
        String::from_utf8_lossy(&queue.stdout).contains("CANCEL_UNCONFIRMED"),
        "{queue:?}"
    );
    home.signal(isolated, Signal::KILL);
    home.reap(isolated);
    std::fs::write(&path, original).unwrap();
    home.start("daemon", "a", &[]);
    ready(&home);
    let stopped = home.text("federation", &["cancel", "partition"]);
    assert!(stopped.contains("CANCELLED"), "{stopped}");
    assert_eq!(peer.text("squeue", &["-h"]), "");
}

#[test]
fn stage_binary_input_then_fence_another_key_while_its_site_is_down() {
    let (_keys, mut home, mut peer) = pair();
    home.start("daemon", "a", &[]);
    let peer_pid = peer.start("daemon", "a", &[]);
    ready(&home);
    let input: Vec<_> = (0_u8..=255).collect();
    std::fs::write(home.path("input"), &input).unwrap();
    let stage = [
        "submit",
        "--key=copy",
        "--dataset",
        "cold",
        "--stage",
        "input",
        "--",
        "--hold",
        "-t1",
        "--wrap=cat \"$PURR_STAGED_INPUT\" > copy",
    ];
    let chosen = home.text("federation", &stage);
    assert!(chosen.contains("\"staged\":true"), "{chosen}");
    std::fs::rename(home.path("input"), home.path("moved-after-admission")).unwrap();
    let selected = if chosen.contains("\"site\":\"beta\"") {
        &peer
    } else {
        &home
    };
    selected.text("scontrol", &["release", "1"]);
    until("exact input materialized by the selected job", || {
        (std::fs::read(home.path("copy")).ok()? == input).then_some(())
    });
    let job = [
        "submit",
        "--key=cancel",
        "--dataset=model",
        "--",
        "--hold",
        "-t1",
        "--wrap=true",
    ];
    home.text("federation", &job);
    peer.signal(peer_pid, Signal::KILL);
    peer.reap(peer_pid);
    let pending = home.run("federation", &["cancel", "cancel"]);
    assert!(!pending.status.success(), "{pending:?}");
    assert!(!home.run("federation", &job).status.success());
    peer.start("daemon", "a", &[]);
    ready(&home);
    let closed = home.text("federation", &["cancel", "cancel"]);
    assert!(closed.contains("CANCELLED"), "{closed}");
    assert!(!home.run("federation", &job).status.success());
    assert!(
        !home
            .run(
                "federation",
                &[
                    "submit",
                    "--key=bad",
                    "--fabric=unknown",
                    "--",
                    "-t1",
                    "--wrap=true"
                ]
            )
            .status
            .success()
    );
    assert!(
        !home
            .run(
                "federation",
                &[
                    "submit",
                    "--key=array",
                    "--",
                    "--array=1-2",
                    "-t1",
                    "--wrap=true"
                ]
            )
            .status
            .success()
    );
}
