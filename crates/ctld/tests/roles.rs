//! Connections that are neither a plain client's nor a node's: the holder of an interactive
//! job, a client passed on to a node, and other versions.

// Helpers of tests fail their test by panicking, as the tests themselves may.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use std::io::Write;
use std::net::TcpListener;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

use common::{Cluster, PATIENCE, batch, until};
use purr_core::ids::JobId;
use purr_core::job::JobState;
use purr_core::msg::{CtlMsg, JobEvent, PROTOCOL, Reply};
use purr_core::spec::{JobKind, JobSpec};
use purr_core::time::Span;
use purr_net::tunnel::{Key, Tunnel};
use purr_net::{ClientMsg, Conn, Hello, Listener, Role, ServerMsg, paths};

/// A connection to the controller that has said what it is, in the given version.
fn say_hello(cluster: &Cluster, protocol: u32, role: Role) -> Conn {
    let mut conn = Conn::connect(&paths::controller(&cluster.run_dir())).unwrap();
    conn.stream().set_read_timeout(Some(PATIENCE)).unwrap();
    conn.send(&Hello { protocol, role }).unwrap();
    conn
}

/// Submits an `srun`-like job and returns it once it runs on `node`.
fn interactive(cluster: &Cluster) -> (common::Node, common::Client, purr_core::ids::Run) {
    let mut node = cluster.node();
    let mut client = cluster.client();
    let spec = JobSpec {
        kind: JobKind::Run,
        argv: vec!["true".into()],
        ..batch("held")
    };
    client.queue_job(spec);
    let Reply::Event(JobEvent::Started(info)) = client.reply() else {
        panic!("it starts at once");
    };
    assert_eq!(node.launch().info.run, info.run);
    (node, client, info.run)
}

#[test]
fn a_holder_of_another_version_keeps_an_interactive_job() {
    let cluster = Cluster::start();
    let (mut node, client, run) = interactive(&cluster);
    let mut holder = say_hello(&cluster, PROTOCOL + 1, Role::Holder(run.job));
    assert_eq!(holder.recv::<bool>().unwrap(), Some(true));
    // The client that submitted it goes; the job stays with its holder.
    drop(client);
    assert!(node.quiet(Duration::from_millis(200)));
    node.report(run, 0);
    assert_eq!(holder.recv::<bool>().unwrap(), Some(false));
    assert_eq!(holder.recv::<bool>().unwrap(), None);
}

#[test]
fn a_job_ends_when_its_holder_goes() {
    let cluster = Cluster::start();
    let (mut node, client, run) = interactive(&cluster);
    let mut holder = say_hello(&cluster, PROTOCOL, Role::Holder(run.job));
    assert_eq!(holder.recv::<bool>().unwrap(), Some(true));
    drop(client);
    assert!(node.quiet(Duration::from_millis(200)));
    drop(holder);
    assert!(matches!(node.recv(), CtlMsg::End { run: ended, .. } if ended == run));
}

#[test]
fn a_holder_of_nothing_is_told_so() {
    let cluster = Cluster::start();
    let mut holder = say_hello(&cluster, PROTOCOL + 1, Role::Holder(JobId(99)));
    assert_eq!(holder.recv::<bool>().unwrap(), Some(false));
    assert_eq!(holder.recv::<bool>().unwrap(), None);
}

#[test]
fn an_outdated_node_daemon_keeps_its_jobs() {
    let cluster = Cluster::with(|s| s.cluster.params.node_timeout = Span::from_secs(2));
    let mut node = cluster.node();
    let mut client = cluster.client();
    let id = client.queue_job(batch("upgrade"));
    node.launch();
    drop(node);
    // The node has been upgraded before the controller: it is turned away, and that it
    // knocks keeps it from counting as silent.
    for _ in 0..3 {
        std::thread::sleep(Duration::from_millis(900));
        let mut outdated = say_hello(&cluster, PROTOCOL + 1, Role::Node);
        // Another version's hello, which begins with the name like every version's.
        outdated.send(&("n1", [0xff_u8; 4])).unwrap();
        assert!(matches!(
            outdated.recv::<CtlMsg>().unwrap(),
            Some(CtlMsg::Refused(_))
        ));
        assert!(outdated.recv::<CtlMsg>().unwrap().is_none());
    }
    let job = client.job(id);
    assert_eq!((job.state, job.attempt), (JobState::Running, 0));
}

#[test]
fn a_newer_client_with_a_role_of_its_own_learns_the_version() {
    let cluster = Cluster::start();
    let mut stream = UnixStream::connect(paths::controller(&cluster.run_dir())).unwrap();
    stream.set_read_timeout(Some(PATIENCE)).unwrap();
    // `Hello` of the next version with a tenth role.
    let newer = u8::try_from(PROTOCOL + 1).unwrap();
    stream.write_all(&[2, 0, 0, 0, newer, 9]).unwrap();
    let mut conn = Conn::new(stream);
    let answer = conn.recv::<ServerMsg>().unwrap();
    assert!(
        matches!(answer, Some(ServerMsg::WrongVersion { protocol, .. }) if protocol == PROTOCOL)
    );
    assert!(conn.recv::<ServerMsg>().unwrap().is_none());
}

#[test]
fn a_local_client_of_an_earlier_protocol_can_use_unchanged_requests() {
    let cluster = Cluster::start();
    for protocol in 1..PROTOCOL {
        let mut older = say_hello(&cluster, protocol, Role::Client);
        older.send(&ClientMsg::ResetStats).unwrap();
        assert!(matches!(
            older.recv::<ServerMsg>().unwrap(),
            Some(ServerMsg::Done(Ok(())))
        ));
    }
}

#[test]
fn a_client_is_passed_on_to_the_daemon_of_a_node() {
    // The node daemon's socket, behind the tunnel of its host.
    let host = tempfile::tempdir().unwrap();
    let door = node_door(host.path());
    let key = Key::generate().unwrap();
    let tcp = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = tcp.local_addr().unwrap().port();
    let far = Tunnel::start(key.clone(), |line| eprintln!("{line}")).unwrap();
    far.exit(tcp, host.path().join("node.sock"));

    let cluster = Cluster::new(Some(key), |s| {
        s.cluster.nodes[0].addr = "127.0.0.1".into();
        s.cluster.nodes[0].port = port;
    });
    let mut client = say_hello(&cluster, PROTOCOL, Role::Step);
    // What follows the name is for the node, also what came with the same read.
    client.queue(&"n1");
    client.send(&"knock").unwrap();
    let mut end = until("the daemon is reached", || door.accept().unwrap());
    let knock = until("the knock arrives", || {
        assert!(end.fill().unwrap());
        end.take::<String>().unwrap()
    });
    assert_eq!(knock, "knock");
    let own = rustix::process::geteuid().as_raw();
    assert_eq!((end.cred().uid, end.is_guest()), (own, false));
    end.queue(&"welcome");
    assert!(end.flush().unwrap());
    assert_eq!(client.recv::<String>().unwrap().as_deref(), Some("welcome"));

    // A node that is not configured is nowhere to go.
    let mut client = say_hello(&cluster, PROTOCOL, Role::Step);
    client.send(&"elsewhere").unwrap();
    assert!(client.recv::<String>().unwrap().is_none());

    // The gate of the controller's tunnel knows the nodes from the controller.
    let gate = cluster.path("gate.sock");
    let tunnel = cluster.tunnel.as_ref().unwrap();
    tunnel.gate(Listener::bind(&gate, 0o600).unwrap());
    goes_through(&gate, &door);

    // And where they are after the configuration has been read again.
    let new_host = tempfile::tempdir().unwrap();
    let moved = node_door(new_host.path());
    let tcp = TcpListener::bind("127.0.0.1:0").unwrap();
    cluster.settings.lock().unwrap().cluster.nodes[0].port = tcp.local_addr().unwrap().port();
    far.exit(tcp, new_host.path().join("node.sock"));
    let mut operator = cluster.client();
    operator.send(&ClientMsg::Reconfigure);
    assert!(matches!(operator.recv(), ServerMsg::Done(Ok(()))));
    goes_through(&gate, &moved);
}

/// The socket of the daemon of `n1` in this directory, which says whose it is.
fn node_door(dir: &Path) -> Listener {
    paths::set_local_node(dir, "n1").unwrap();
    Listener::bind(&paths::node(dir), 0o600).unwrap()
}

/// Names `n1` at the gate and finds what is said next at the node's door. The tunnel hears
/// that a node has moved a moment after the controller says so, so this tries again.
fn goes_through(gate: &Path, door: &Listener) {
    let (_client, mut end) = until("the daemon is reached", || {
        let mut client = Conn::connect(gate).unwrap();
        client.send(&"n1").unwrap();
        client.send(&"knock").unwrap();
        std::thread::sleep(Duration::from_millis(50));
        door.accept().unwrap().map(|end| (client, end))
    });
    let knock = until("the knock arrives", || {
        assert!(end.fill().unwrap());
        end.take::<String>().unwrap()
    });
    assert_eq!(knock, "knock");
}

#[test]
fn without_a_cluster_key_nobody_is_passed_on() {
    let cluster = Cluster::start();
    let mut client = say_hello(&cluster, PROTOCOL, Role::Step);
    client.send(&"n1").unwrap();
    assert!(client.recv::<String>().unwrap().is_none());
}

#[test]
fn a_made_up_node_name_stays_on_its_line_of_the_log() {
    let logs = tempfile::tempdir().unwrap();
    let file = logs.path().join("ctld.log");
    let cluster = Cluster::with(|s| s.log_file = Some(file.clone()));
    let mut client = say_hello(&cluster, PROTOCOL, Role::Step);
    let forged = "2026-01-01T00:00:00.000 ctld: user 0 asked the controller to stop";
    let name = format!("n1\n{forged}{}", "x".repeat(10_000));
    client.send(&name).unwrap();
    assert!(client.recv::<String>().unwrap().is_none());
    let log = until("it is noted", || {
        let log = std::fs::read_to_string(&file).unwrap_or_default();
        log.contains("not configured").then_some(log)
    });
    assert!(!log.contains("\n2026-01-01"), "{log}");
    assert!(log.lines().all(|line| line.len() < 500), "{log}");
}
