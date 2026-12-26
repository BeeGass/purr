//! What happens to a connection whose turn is over. A test binary of its own, because it
//! counts the sockets of the process.

// Helpers of tests fail their test by panicking, as the tests themselves may.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use std::io::Write;
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

use common::{Cluster, batch, until, vouched};
use purr_core::ids::JobId;
use purr_core::msg::{JobSel, PROTOCOL, Request};
use purr_core::spec::{ArraySpec, Cred, TaskRange};
use purr_net::{ClientMsg, Role, paths};

/// The sockets this process holds, on both ends.
fn sockets() -> usize {
    let open = std::fs::read_dir("/proc/self/fd").unwrap();
    let links = open.filter_map(|fd| std::fs::read_link(fd.ok()?.path()).ok());
    links
        .filter(|to| to.to_string_lossy().starts_with("socket:"))
        .count()
}

/// A user's turn is over once another of their connections has been given all of it. One that
/// waits then, and turns out to speak another version, is still given up once it has gone.
#[test]
fn a_connection_that_waited_for_its_turn_is_closed_once_it_has_gone() {
    let cluster = Cluster::start();
    let mut client = cluster.client();
    let every = TaskRange {
        first: 0,
        last: 999,
        step: 1,
    };
    let mut spec = batch("many");
    spec.hold = true;
    spec.array = Some(ArraySpec {
        ranges: vec![every],
        max_running: None,
    });
    let array = client.queue_job(spec);
    let before = sockets();

    // Something that keeps the controller busy while the other two arrive, so that it finds
    // both when it looks next: eight times over, a thousand tasks, each compared with forty
    // thousand ranges.
    let first = TaskRange {
        first: 0,
        last: 0,
        step: 1,
    };
    let wide = JobSel {
        job: array,
        tasks: Some(vec![first; 1000]),
    };
    let hold = ClientMsg::Request(Request::Hold {
        jobs: vec![wide; 40],
        as_user: false,
    });
    let mut holds = Vec::new();
    purr_net::encode(&hold, &mut holds);
    client
        .conn
        .stream()
        .try_clone()
        .unwrap()
        .write_all(&holds.repeat(8))
        .unwrap();
    std::thread::sleep(Duration::from_millis(50));

    let own = rustix::process::geteuid().as_raw();
    // A guest matched with the controller's own user is served as that user, and takes turns.
    let mut busy = vouched(&cluster, Role::Client, own, true);
    let nothing = vec![JobSel::job(JobId(999_999))];
    let mut request = Vec::new();
    purr_net::encode(&ClientMsg::Request(Request::Release(nothing)), &mut request);
    busy.write_all(&request.repeat(1000)).unwrap();
    // The same user by another connection, which says it is of the next version and leaves.
    let mut newer = UnixStream::connect(paths::controller(&cluster.run_dir())).unwrap();
    let mut bytes = Vec::new();
    let cred = Cred {
        uid: own,
        gid: own,
        groups: Vec::new(),
    };
    purr_net::encode(&(cred, true), &mut bytes);
    bytes[3] |= 0x80;
    let next = u8::try_from(PROTOCOL + 1).unwrap();
    bytes.extend_from_slice(&[2, 0, 0, 0, next, 9]);
    newer.write_all(&bytes).unwrap();
    drop(newer);

    for _ in 0..8 {
        client.reply();
    }
    let since = Instant::now();
    drop(busy);
    until("both are closed", || (sockets() <= before).then_some(()));
    // At once, not when the time to say what it is for has run out.
    let took = since.elapsed();
    assert!(took < Duration::from_secs(5), "{took:?}");
    client.ping();
}
