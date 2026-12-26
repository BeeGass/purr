//! What a tunnel does when the descriptors run out, or one user wants them all. A test binary
//! of its own, because it lowers the limits of its process.

// Helpers of tests fail their test by panicking, as the tests themselves may.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::fs::File;
use std::io::Read;
use std::net::TcpListener;
use std::os::unix::net::UnixStream;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use purr_core::spec::Cred;
use purr_net::tunnel::{Key, Tunnel};
use rustix::net::{AddressFamily, SocketType, connect, socket};
use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};

/// Leaves no descriptor for anyone, until what this returns is dropped.
fn take_every_descriptor() -> (Vec<File>, Rlimit) {
    let before = getrlimit(Resource::Nofile);
    let open = std::fs::read_dir("/proc/self/fd").unwrap();
    let highest: u64 = open
        .filter_map(|e| e.unwrap().file_name().to_str()?.parse().ok())
        .max()
        .unwrap();
    let limit = Rlimit {
        current: Some(highest + 1),
        maximum: before.maximum,
    };
    setrlimit(Resource::Nofile, limit).unwrap();
    let mut taken = Vec::new();
    while let Ok(file) = File::open("/dev/null") {
        taken.push(file);
    }
    (taken, before)
}

#[test]
fn running_out_of_descriptors_is_waited_out_and_no_user_takes_them_all() {
    let dir = tempfile::tempdir().unwrap();
    let tcp = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = tcp.local_addr().unwrap();
    let log = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&log);
    let note = move |line| sink.lock().unwrap().push(line);
    let tunnel = Tunnel::start(Key::generate().unwrap(), note).unwrap();
    tunnel.exit(tcp, dir.path().join("ctl.sock"));
    // Sockets made while there is still room to make them.
    let calls: Vec<_> = (0..4)
        .map(|_| socket(AddressFamily::INET, SocketType::STREAM, None).unwrap())
        .collect();
    std::thread::sleep(Duration::from_millis(100));

    let (taken, before) = take_every_descriptor();
    for call in &calls {
        connect(call, &addr).unwrap();
    }
    std::thread::sleep(Duration::from_millis(500));
    let complaints = log.lock().unwrap().len();
    drop(taken);
    setrlimit(Resource::Nofile, before).unwrap();
    // It says so and looks away for a while; it does not try again at once, over and over.
    assert!((1..=3).contains(&complaints), "{complaints} complaints");

    // With room for 448 connections, a user may have a quarter of them.
    let limit = Rlimit {
        current: Some(1024),
        maximum: Some(1024),
    };
    setrlimit(Resource::Nofile, limit).unwrap();
    // A host that answers no handshake, so that every connection stays where it is.
    let silent = TcpListener::bind("127.0.0.1:0").unwrap();
    let host = silent.local_addr().unwrap().to_string();
    let tunnel = Tunnel::start(Key::generate().unwrap(), |_| {}).unwrap();
    let own = rustix::process::geteuid().as_raw();
    let calls: Vec<UnixStream> = (0..150)
        .map(|_| {
            let (mine, theirs) = UnixStream::pair().unwrap();
            let cred = Cred {
                uid: own + 1,
                gid: own + 1,
                groups: Vec::new(),
            };
            tunnel.adopt(theirs, Vec::new(), cred, host.clone(), "n1");
            mine
        })
        .collect();
    std::thread::sleep(Duration::from_millis(500));
    let refused = calls
        .iter()
        .filter(|call| {
            call.set_nonblocking(true).unwrap();
            matches!((&mut &**call).read(&mut [0]), Ok(0))
        })
        .count();
    assert_eq!(refused, 150 - (512 - 64) / 4);
}
