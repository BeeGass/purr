//! Tests of talking to the controller: its start and restart, scopes, and the names of
//! other clusters.

use std::os::fd::OwnedFd;
use std::os::unix::net::UnixListener;

use purr_core::msg::ErrorCode;
use purr_net::Listener;
use rustix::event::{PollFd, PollFlags, poll};

use super::*;

#[test]
fn a_start_and_a_restart_go_unnoticed() {
    let dir = tempfile::tempdir().unwrap();
    let home = Target {
        name: String::new(),
        socket: dir.path().join("ctl.sock"),
    };
    let asked = Instant::now();
    let Err(CtlError::Unreachable(e)) = home.connect() else {
        panic!("there is no controller here");
    };
    assert_eq!(e.kind(), io::ErrorKind::NotFound);
    assert!(asked.elapsed() >= START, "one may be starting");

    // The first controller there is.
    let socket = home.socket.clone();
    let starting = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(50));
        Listener::bind(&socket, 0o600).unwrap()
    });
    let mut ctl = home.connect().unwrap();
    let old = starting.join().unwrap();
    // It stops without looking at what it was sent, and there is another one.
    let asking = std::thread::spawn(move || ctl.ask(Query::Ping));
    let unread = old.accept().unwrap().unwrap();
    poll(&mut [PollFd::new(&unread, PollFlags::IN)], None).unwrap();
    drop((old, unread));
    std::thread::sleep(Duration::from_millis(50));
    let new: OwnedFd = Listener::bind(&home.socket, 0o600).unwrap().into();
    let new = UnixListener::from(new);
    new.set_nonblocking(false).unwrap();
    let mut conn = Conn::new(new.accept().unwrap().0);
    assert!(matches!(conn.recv(), Ok(Some(Hello { .. }))));
    assert!(matches!(
        conn.recv(),
        Ok(Some(ClientMsg::Query(Query::Ping)))
    ));
    conn.send(&ServerMsg::Answer(Answer::Script(None))).unwrap();
    assert!(matches!(asking.join().unwrap(), Ok(Answer::Script(None))));
}

/// A connection that enters a scope, to a listener that the test plays the controller on.
fn entering() -> (tempfile::TempDir, Controller, UnixListener) {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("ctl.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let name = String::new();
    let ctl = Target { name, socket }.enter(Some("a/b")).unwrap();
    (dir, ctl, listener)
}

fn greeted(listener: &UnixListener) -> Conn {
    let mut peer = Conn::new(listener.accept().unwrap().0);
    assert!(matches!(peer.recv(), Ok(Some(Hello { .. }))));
    let entered = peer.recv().unwrap();
    assert!(matches!(entered, Some(ClientMsg::Enter { scope, .. }) if scope == "a/b"));
    peer
}

#[test]
fn an_invalid_greeting_cannot_be_followed_by_a_structured_order() {
    for op in [
        ControlOperation::Reconfigure,
        ControlOperation::ResetStats,
        ControlOperation::Shutdown,
    ] {
        for wrong_version in [true, false] {
            let (_dir, mut ctl, listener) = entering();
            let request = std::thread::spawn(move || ctl.command(&ClientMsg::DetailedControl(op)));
            let mut peer = greeted(&listener);
            peer.stream()
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let bad = if wrong_version {
                ServerMsg::WrongVersion {
                    version: "old".into(),
                    protocol: PROTOCOL - 1,
                }
            } else {
                ServerMsg::Answer(Answer::Script(None))
            };
            peer.send(&bad).unwrap();
            assert!(peer.recv::<ClientMsg>().unwrap().is_none(), "sent {op:?}");
            let answer = request.join().unwrap();
            if wrong_version {
                assert!(matches!(answer, Err(CtlError::Version(_))));
            } else {
                assert!(matches!(answer, Err(CtlError::Unexpected)));
            }
        }
    }

    // Non-guarded mutations (e.g. Request::EndScope) must also reject an invalid greeting rather
    // than transmitting the mutation after `entered()` drained `entering` to 0.
    let (_dir, mut ctl, listener) = entering();
    let request = std::thread::spawn(move || ctl.request(Request::EndScope("x".into())));
    let mut peer = greeted(&listener);
    peer.stream()
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    peer.send(&ServerMsg::WrongVersion {
        version: "old".into(),
        protocol: PROTOCOL - 1,
    })
    .unwrap();
    assert!(peer.recv::<ClientMsg>().unwrap().is_none());
    assert!(matches!(request.join().unwrap(), Err(CtlError::Version(_))));
}

#[test]
fn a_question_goes_out_with_the_scope_and_a_change_after_its_answer() {
    let (_dir, mut ctl, listener) = entering();
    let asking = std::thread::spawn(move || ctl.ask(Query::Ping));
    let mut peer = greeted(&listener);
    // The question is there before anything was answered.
    assert!(matches!(
        peer.recv(),
        Ok(Some(ClientMsg::Query(Query::Ping)))
    ));
    peer.send(&ServerMsg::Done(Ok(()))).unwrap();
    peer.send(&ServerMsg::Answer(Answer::Script(None))).unwrap();
    assert!(matches!(asking.join().unwrap(), Ok(Answer::Script(None))));

    let (_dir, mut ctl, listener) = entering();
    let changing = std::thread::spawn(move || ctl.request(Request::EndScope("x".into())));
    let mut peer = greeted(&listener);
    let wait = Some(Duration::from_millis(100));
    peer.stream().set_read_timeout(wait).unwrap();
    assert!(peer.recv::<ClientMsg>().is_err(), "sent too early");
    peer.stream().set_read_timeout(None).unwrap();
    peer.send(&ServerMsg::Done(Ok(()))).unwrap();
    assert!(matches!(
        peer.recv(),
        Ok(Some(ClientMsg::Request(Request::EndScope(_))))
    ));
    peer.send(&ServerMsg::Reply(Reply::Failed(Vec::new())))
        .unwrap();
    assert!(matches!(changing.join().unwrap(), Ok(Reply::Failed(_))));
}

#[test]
fn nothing_changes_through_a_scope_that_was_not_entered() {
    let (_dir, mut ctl, listener) = entering();
    let asking = std::thread::spawn(move || {
        let first = ctl.request(Request::EndScope("x".into()));
        let second = ctl.request(Request::EndScope("y".into()));
        (first, second)
    });
    let mut peer = greeted(&listener);
    let why = ApiError::from(ErrorCode::ScopeEnded);
    peer.send(&ServerMsg::Reply(Reply::Refused(why))).unwrap();
    let (first, second) = asking.join().unwrap();
    for refused in [first, second] {
        let Err(CtlError::Refused(why)) = refused else {
            panic!("not refused: {refused:?}");
        };
        assert_eq!(why.code, ErrorCode::ScopeEnded);
    }
    // Neither change was sent.
    assert!(matches!(peer.recv::<ClientMsg>(), Ok(None)));
}

#[test]
fn clusters_are_found_by_name_or_all_together() {
    let dir = tempfile::tempdir().unwrap();
    let peers = dir.path().join("clusters");
    std::fs::create_dir(&peers).unwrap();
    for file in ["west.sock", "alpha.sock", "notes.txt"] {
        std::fs::write(peers.join(file), "").unwrap();
    }
    let ask = |list: &str| {
        let found = resolve(list, dir.path(), || Some("home".into()));
        found.map(|t| t.into_iter().map(|t| t.name).collect::<Vec<_>>())
    };
    assert_eq!(ask("all").unwrap(), ["alpha", "home", "west"]);
    assert_eq!(ask("west,home,west").unwrap(), ["west", "home"]);
    assert_eq!(ask("West").unwrap(), ["west"]);
    assert_eq!(ask("W?st,*e*,a*").unwrap(), ["west", "home", "alpha"]);
    assert!(ask("*,missing*").is_err());
    assert!(ask("west,,home").is_err());
    let unknown = "No cluster 'moon' is known here, only: alpha, home, west";
    assert_eq!(ask("home,moon"), Err(unknown.into()));
    let own = resolve("home", dir.path(), || Some("home".into())).unwrap();
    assert_eq!(own[0].socket, paths::controller(dir.path()));
}

#[test]
fn where_the_own_socket_leads_to_another_cluster_that_is_listed_once() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("clusters")).unwrap();
    for name in ["lab", "west"] {
        std::fs::write(paths::cluster(dir.path(), name), "").unwrap();
    }
    paths::lead_to(dir.path(), "lab").unwrap();
    // Also when it cannot be asked what it is called.
    let all = resolve("all", dir.path(), || None).unwrap();
    let names: Vec<&str> = all.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(names, ["lab", "west"]);
    let lab = resolve("lab", dir.path(), || None).unwrap();
    assert_eq!(lab[0].socket, paths::controller(dir.path()));
}

#[test]
fn a_host_without_other_clusters_knows_its_own() {
    let dir = tempfile::tempdir().unwrap();
    let own = resolve("all", dir.path(), || None).unwrap();
    assert_eq!(own.len(), 1);
}
