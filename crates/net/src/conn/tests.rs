//! Tests of framing, vouching, the bounds on strangers and the making of sockets.

use super::*;
use proptest::prelude::*;
use std::io::{Read, Write};

#[test]
fn messages_and_descriptors_arrive_together() {
    let (a, b) = UnixStream::pair().unwrap();
    let mut conn = Conn::new(a);
    let mut end = Endpoint::new(b).unwrap();
    let (mut reader, writer) = std::io::pipe().unwrap();
    conn.queue(&"first");
    conn.send_with(&"second", &[writer.as_fd()]).unwrap();
    drop(writer);
    assert!(end.fill().unwrap());
    assert_eq!(end.take::<String>().unwrap().as_deref(), Some("first"));
    assert_eq!(end.take::<String>().unwrap().as_deref(), Some("second"));
    assert_eq!(end.take::<String>().unwrap(), None);
    let fd = end.take_fds().pop().unwrap();
    std::fs::File::from(fd).write_all(b"hello").unwrap();
    let mut text = String::new();
    reader.read_to_string(&mut text).unwrap();
    assert_eq!(text, "hello");
    let me = rustix::process::getuid().as_raw();
    assert_eq!(end.cred().uid, me);
}

#[test]
fn the_last_message_can_be_taken_after_the_sender_closes() {
    let (a, b) = UnixStream::pair().unwrap();
    let mut end = Endpoint::new(b).unwrap();
    Conn::new(a).send(&"last").unwrap();
    assert!(!end.fill().unwrap());
    assert_eq!(end.take::<String>().unwrap().as_deref(), Some("last"));
    assert_eq!(end.take::<String>().unwrap(), None);
}

#[test]
fn a_large_message_survives_a_slow_reader() {
    let (a, b) = UnixStream::pair().unwrap();
    let mut end = Endpoint::new(a).unwrap();
    let big = vec![7_u8; 20 << 20];
    end.queue(&big);
    assert!(!end.flush().unwrap(), "does not fit into the socket");
    let reader = std::thread::spawn(move || Conn::new(b).recv::<Vec<u8>>().unwrap());
    while !end.flush().unwrap() {
        std::thread::yield_now();
    }
    assert_eq!(end.backlog(), 0);
    assert_eq!(reader.join().unwrap(), Some(big));
}

#[test]
fn a_bounded_fill_leaves_the_rest_for_later() {
    let (mut a, b) = UnixStream::pair().unwrap();
    let mut frames = Vec::new();
    for _ in 0..10_000 {
        encode(&"x".repeat(100), &mut frames);
    }
    // Not every system lets a socket hold as much as one call takes.
    rustix::net::sockopt::set_socket_send_buffer_size(&a, 4 * CHUNK).unwrap();
    rustix::net::sockopt::set_socket_recv_buffer_size(&b, 4 * CHUNK).unwrap();
    a.set_nonblocking(true).unwrap();
    let mut sent = 0;
    while let Ok(n) = a.write(&frames[sent..]) {
        sent += n;
    }
    let mut end = Endpoint::new(b).unwrap();
    assert!(end.fill_up_to(1000).unwrap());
    assert!(end.buffered() > 0 && end.buffered() <= CHUNK + 1000);
    assert!(
        sent > 2 * CHUNK,
        "the socket holds more than one call takes"
    );
}

#[test]
fn garbage_is_an_error_and_not_a_panic() {
    let (mut a, b) = UnixStream::pair().unwrap();
    a.write_all(&u32::MAX.to_le_bytes()).unwrap();
    let e = Conn::new(b).recv::<String>().unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::InvalidData);
    let (mut a, b) = UnixStream::pair().unwrap();
    a.write_all(&[5, 0, 0, 0, 1]).unwrap();
    drop(a);
    let e = Conn::new(b).recv::<String>().unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::UnexpectedEof);
}

/// A connection on which whom we trust vouches for someone we do not.
fn stranger() -> (UnixStream, Endpoint) {
    let (mut a, b) = UnixStream::pair().unwrap();
    let uid = rustix::process::geteuid().as_raw() + 1;
    let cred = Cred {
        uid,
        gid: uid,
        groups: Vec::new(),
    };
    a.write_all(&vouch_frame(&Vouch { cred, guest: false }))
        .unwrap();
    let mut end = Endpoint::new(b).unwrap();
    assert!(end.fill().unwrap());
    assert_eq!(end.cred().uid, uid);
    (a, end)
}

#[test]
fn a_stranger_cannot_leave_us_holding_their_descriptors() {
    let (a, mut end) = stranger();
    let (_reader, writer) = std::io::pipe().unwrap();
    // A message that never gets complete, a byte at a time, each with a full load.
    for byte in 0..3 {
        let fds = [writer.as_fd(); MAX_FDS];
        transmit(&a, &[byte], &fds, SendFlags::empty()).unwrap();
    }
    let e = end.fill().unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::InvalidData);
}

#[test]
fn a_stranger_cannot_announce_a_huge_message() {
    let length = ((16_u32 << 20) + 1).to_le_bytes();
    let (mut a, mut end) = stranger();
    a.write_all(&length).unwrap();
    assert_eq!(end.fill().unwrap_err().kind(), io::ErrorKind::InvalidData);
    // Who is trusted may: a node says all it has to say at once.
    let (mut a, b) = UnixStream::pair().unwrap();
    a.write_all(&length).unwrap();
    assert!(Endpoint::new(b).unwrap().fill().unwrap());
}

#[test]
fn what_a_stranger_sends_and_is_not_taken_stays_bounded() {
    let (mut a, mut end) = stranger();
    let mut frames = Vec::new();
    while frames.len() < 48 << 20 {
        encode(&vec![0_u8; 1000], &mut frames);
    }
    let writer = std::thread::spawn(move || a.write_all(&frames));
    let started = std::time::Instant::now();
    while started.elapsed() < std::time::Duration::from_millis(500) {
        assert!(end.fill().unwrap());
        assert!(end.buffered() <= (32 << 20) + CHUNK, "{}", end.buffered());
    }
    drop(end);
    assert!(writer.join().unwrap().is_err(), "it was all taken in");
}

#[test]
fn a_socket_is_not_made_where_anyone_can_put_their_own() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let open = std::fs::Permissions::from_mode(0o777);
    std::fs::set_permissions(dir.path(), open).unwrap();
    let e = Listener::bind(&dir.path().join("s"), 0o666).unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::PermissionDenied);
}

#[test]
fn a_socket_gets_the_mode_asked_for_whatever_the_umask_is() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    for (name, mode) in [("own", 0o600), ("all", 0o666), ("read", 0o400)] {
        let path = dir.path().join(name);
        let _listener = Listener::bind(&path, mode).unwrap();
        let made = std::fs::symlink_metadata(&path).unwrap();
        assert_eq!(made.permissions().mode() & 0o777, mode, "{name}");
    }
}

#[test]
fn a_stale_socket_is_replaced_and_a_live_one_is_not() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("s");
    let first = Listener::bind(&path, 0o600).unwrap();
    let second = Listener::bind(&path, 0o600).unwrap_err();
    assert_eq!(second.kind(), io::ErrorKind::AddrInUse);
    drop(first);
    assert!(path.exists(), "clients see that there was a daemon");
    let third = Listener::bind(&path, 0o600).unwrap();
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    let _conn = Conn::connect(&path).unwrap();
    assert!(third.accept().unwrap().is_some());
    assert!(third.accept().unwrap().is_none());
}

proptest! {
    #[test]
    fn frames_survive_any_split(
        msgs in proptest::collection::vec(proptest::collection::vec(any::<u8>(), 0..200), 1..20),
        cuts in proptest::collection::vec(1..64_usize, 1..50),
    ) {
        let mut bytes = Vec::new();
        for m in &msgs { encode(m, &mut bytes); }
        let mut inbox = Inbox::default();
        let mut got: Vec<Vec<u8>> = Vec::new();
        let mut cuts = cuts.iter().cycle();
        let mut rest = &bytes[..];
        while !rest.is_empty() {
            let n = (*cuts.next().unwrap()).min(rest.len());
            inbox.space(100)[..n].copy_from_slice(&rest[..n]);
            inbox.filled(n);
            rest = &rest[n..];
            while let Some(m) = inbox.next().unwrap() { got.push(m); }
        }
        prop_assert_eq!(got, msgs);
    }
}
