use std::io::{Read, Write};
use std::sync::Arc;
use std::time::{Duration, Instant};

use purr_core::step::FromStep;

use super::pair::{Voucher, admit};
use super::*;
use crate::Endpoint;
use crate::conn::NOBODY;

struct Net {
    addr: String,
    dir: tempfile::TempDir,
    _here: Tunnel,
    _there: Tunnel,
    service: Listener,
    log: Arc<Mutex<Vec<String>>>,
}

/// A service on one "host" and a door to it on another.
fn net(same_key: bool) -> Net {
    let dir = tempfile::tempdir().unwrap();
    let service = Listener::bind(&dir.path().join("service"), 0o600).unwrap();
    let tcp = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = tcp.local_addr().unwrap().to_string();
    let log = Arc::new(Mutex::new(Vec::new()));
    let key = Key::generate().unwrap();
    let other = if same_key {
        key.clone()
    } else {
        Key::generate().unwrap()
    };
    let sink = Arc::clone(&log);
    let there = Tunnel::start(other, move |l| {
        println!("leaving side: {l}");
        sink.lock().unwrap().push(l);
    })
    .unwrap();
    there.exit(tcp, dir.path().join("service"));
    let here = Tunnel::start(key, |l| println!("entering side: {l}")).unwrap();
    let door = Listener::bind(&dir.path().join("door"), 0o600).unwrap();
    here.enter(door, addr.clone());
    Net {
        addr,
        dir,
        _here: here,
        _there: there,
        service,
        log,
    }
}

impl Net {
    fn call(&self) -> Conn {
        Conn::connect(&self.dir.path().join("door")).unwrap()
    }

    fn answer(&self) -> Endpoint {
        wait(|| self.service.accept().unwrap())
    }
}

#[track_caller]
fn wait<T>(mut f: impl FnMut() -> Option<T>) -> T {
    let start = Instant::now();
    loop {
        if let Some(x) = f() {
            return x;
        }
        assert!(start.elapsed() < Duration::from_secs(3), "took too long");
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[track_caller]
fn receive(end: &mut Endpoint) -> String {
    wait(|| {
        end.fill().unwrap();
        end.take().unwrap()
    })
}

#[test]
fn a_connection_crosses_hosts_with_its_identity() {
    let net = net(true);
    let mut client = net.call();
    client.send(&"hello").unwrap();
    let mut end = net.answer();
    assert_eq!(receive(&mut end), "hello");
    assert_eq!(end.cred().uid, rustix::process::getuid().as_raw());
    assert!(end.is_vouched());
    end.queue(&"welcome");
    assert!(end.flush().unwrap());
    assert_eq!(client.recv::<String>().unwrap().as_deref(), Some("welcome"));
    // What was sent last still arrives when a side closes.
    end.queue(&"bye");
    assert!(end.flush().unwrap());
    drop(end);
    assert_eq!(client.recv::<String>().unwrap().as_deref(), Some("bye"));
    assert_eq!(client.recv::<String>().unwrap(), None);
}

/// A tunnel in its process mode, with a thread in place of the process.
fn detached(key: &Key) -> (Tunnel, JoinHandle<io::Result<()>>) {
    let (ours, theirs) = UnixStream::pair().unwrap();
    let served = std::thread::spawn(|| serve(theirs.into(), |l| println!("process: {l}")));
    let mut conn = Conn::new(ours);
    process::introduce(&mut conn, key).unwrap();
    let way = Way::Process(Mutex::new(conn));
    (Tunnel { way }, served)
}

#[test]
fn connections_outlive_the_daemon() {
    let dir = tempfile::tempdir().unwrap();
    let at = |name: &str| dir.path().join(name);
    let service = Listener::bind(&at("service"), 0o600).unwrap();
    let key = Key::generate().unwrap();
    let (there, there_served) = detached(&key);
    let (here, here_served) = detached(&key);
    let tcp = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = tcp.local_addr().unwrap().to_string();
    there.exit(tcp, at("service"));
    here.enter(Listener::bind(&at("door"), 0o600).unwrap(), addr);
    let mut client = Conn::connect(&at("door")).unwrap();
    client.send(&"hello").unwrap();
    let mut end = wait(|| service.accept().unwrap());
    assert_eq!(receive(&mut end), "hello");

    // Both daemons are gone. Their doors close, but what is under way goes on.
    drop((here, there));
    wait(|| Conn::connect(&at("door")).is_err().then_some(()));
    client.send(&"still here").unwrap();
    assert_eq!(receive(&mut end), "still here");
    assert!(!here_served.is_finished() && !there_served.is_finished());
    // The next daemons open the same doors again.
    let _door = Listener::bind(&at("door"), 0o600).unwrap();
    drop(client);
    here_served.join().unwrap().unwrap();
    there_served.join().unwrap().unwrap();
}

// On macOS each descriptor is waited for before the next is sent.
#[cfg(target_os = "linux")]
#[test]
fn orders_that_arrive_together_keep_their_descriptors() {
    let dir = tempfile::tempdir().unwrap();
    let at = |name: &str| dir.path().join(name);
    let (socket, node) = node_at(dir.path(), "n1");
    let key = Key::generate().unwrap();
    let tcp = TcpListener::bind("127.0.0.1:0").unwrap();
    let hosts = BTreeMap::from([("n1".to_owned(), tcp.local_addr().unwrap().to_string())]);
    let (ours, theirs) = UnixStream::pair().unwrap();
    let mut conn = Conn::new(ours);
    process::introduce(&mut conn, &key).unwrap();
    let way = Way::Process(Mutex::new(conn));
    let tunnel = Tunnel { way };
    // All of them are there before the first is read, so one read brings several.
    tunnel.guests(Vec::new());
    tunnel.nodes(hosts);
    tunnel.gate(Listener::bind(&at("gate"), 0o600).unwrap());
    tunnel.exit(tcp, socket);
    let served = std::thread::spawn(|| serve(theirs.into(), |l| println!("process: {l}")));

    let mut client = Conn::connect(&at("gate")).unwrap();
    client.queue(&"n1");
    client.send(&"knock").unwrap();
    let mut end = wait(|| node.accept().unwrap());
    assert_eq!(receive(&mut end), "knock");
    drop((tunnel, client, end));
    served.join().unwrap().unwrap();
}

#[test]
fn a_gate_leads_to_the_node_that_is_named() {
    let dir = tempfile::tempdir().unwrap();
    let at = |name: &str| dir.path().join(name);
    let key = Key::generate().unwrap();
    let tunnel = Tunnel::start(key, |l| println!("{l}")).unwrap();
    let mut hosts = BTreeMap::new();
    let nodes = ["n1", "n2"].map(|name| {
        let tcp = TcpListener::bind("127.0.0.1:0").unwrap();
        hosts.insert(name.to_owned(), tcp.local_addr().unwrap().to_string());
        let (socket, listener) = node_at(dir.path(), name);
        tunnel.exit(tcp, socket);
        listener
    });
    tunnel.nodes(hosts);
    tunnel.gate(Listener::bind(&at("gate.sock"), 0o600).unwrap());
    let mut client = Conn::connect(&at("gate.sock")).unwrap();
    client.queue(&"n2");
    client.send(&"knock").unwrap();
    let mut end = wait(|| nodes[1].accept().unwrap());
    assert_eq!(receive(&mut end), "knock");
    assert!(nodes[0].accept().unwrap().is_none());

    let mut lost = Conn::connect(&at("gate.sock")).unwrap();
    lost.send(&"n3").unwrap();
    let answer: Option<FromStep> = lost.recv().unwrap();
    assert!(matches!(answer, Some(FromStep::Refused(why)) if why.contains("n3")));
}

#[test]
fn a_connection_ends_when_its_client_does() {
    let net = net(true);
    let mut client = net.call();
    client.send(&"x").unwrap();
    let mut end = net.answer();
    receive(&mut end);
    drop(client);
    wait(|| (!end.fill().unwrap()).then_some(()));
}

/// A socket that is closed before everything was read from it is reset, not just closed.
#[test]
fn last_words_arrive_although_something_was_left_unread() {
    let net = net(true);
    for round in 0..20 {
        let mut client = net.call();
        client.send(&"hello").unwrap();
        let mut end = net.answer();
        assert_eq!(receive(&mut end), "hello");
        client.send(&"nobody reads this").unwrap();
        let mut fds = [rustix::event::PollFd::new(
            &end,
            rustix::event::PollFlags::IN,
        )];
        rustix::event::poll(&mut fds, None).unwrap();
        end.queue(&"bye");
        assert!(end.flush().unwrap());
        drop(end);
        let heard = client.recv::<String>().unwrap();
        assert_eq!(heard.as_deref(), Some("bye"), "round {round}");
        wait(|| matches!(client.recv::<String>(), Ok(None) | Err(_)).then_some(()));
    }
}

#[test]
fn a_long_answer_arrives_whole_although_much_was_left_unread() {
    let net = net(true);
    let mut client = net.call();
    client.send(&"hello").unwrap();
    let mut end = net.answer();
    assert_eq!(receive(&mut end), "hello");
    // More than the tunnel holds, so that some of it stays in the kernel.
    let mut sender = client.stream().try_clone().unwrap();
    sender.set_nonblocking(true).unwrap();
    let junk = vec![0_u8; 1 << 20];
    for _ in 0..100 {
        // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=test intentionally saturates non-blocking socket buffer and ignores WouldBlock
        let _ = sender.write(&junk);
        std::thread::sleep(Duration::from_millis(1));
    }
    sender.set_nonblocking(false).unwrap();
    let big: Vec<u8> = (0..3_000_000_u32).map(|i| (i % 251) as u8).collect();
    end.queue(&big);
    let writer = std::thread::spawn(move || {
        while !end.flush().unwrap() {
            std::thread::yield_now();
        }
    });
    // The writer is gone long before the reader begins.
    std::thread::sleep(Duration::from_millis(100));
    let heard = client.recv::<Vec<u8>>().unwrap().unwrap();
    assert!(heard == big, "{} of {} bytes", heard.len(), big.len());
    writer.join().unwrap();
}

#[test]
fn a_connection_that_ended_is_not_kept() {
    let net = net(true);
    let open = || std::fs::read_dir("/dev/fd").unwrap().count();
    let mut client = net.call();
    client.send(&"x").unwrap();
    receive(&mut net.answer());
    drop(client);
    std::thread::sleep(Duration::from_millis(50));
    let before = open();
    for _ in 0..50 {
        let mut client = net.call();
        client.send(&"x").unwrap();
        receive(&mut net.answer());
    }
    // Others run in this process at the same time, but not that many.
    wait(|| (open() < before + 40).then_some(()));
}

#[test]
fn a_wrong_key_gets_nowhere() {
    let net = net(false);
    let mut client = net.call();
    client.send(&"hello").unwrap();
    assert!(!matches!(client.recv::<String>(), Ok(Some(_))));
    wait(|| {
        net.log
            .lock()
            .unwrap()
            .iter()
            .any(|l| l.contains("different cluster key"))
            .then_some(())
    });
    assert!(net.service.accept().unwrap().is_none());
}

#[test]
fn another_cluster_comes_in_as_a_guest_by_name() {
    let dir = tempfile::tempdir().unwrap();
    let at = |name: &str| dir.path().join(name);
    std::fs::create_dir(at("clusters")).unwrap();
    let service = Listener::bind(&at("ctl.sock"), 0o600).unwrap();
    let tcp = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = tcp.local_addr().unwrap().to_string();
    let (east, west, pair) = (
        Key::generate().unwrap(),
        Key::generate().unwrap(),
        Key::generate().unwrap(),
    );
    let there = Tunnel::start(west, |l| println!("west: {l}")).unwrap();
    there.guests(vec![Key::generate().unwrap(), pair.clone()]);
    there.cluster("west");
    there.exit(tcp, at("ctl.sock"));
    let here = Tunnel::start(east, |l| println!("east: {l}")).unwrap();
    let door = Listener::bind(&at("clusters/west.sock"), 0o600).unwrap();
    here.enter_cluster(door, addr, pair);
    let mut client = Conn::connect(&at("clusters/west.sock")).unwrap();
    client.send(&"hello").unwrap();
    let mut end = wait(|| service.accept().unwrap());
    assert_eq!(receive(&mut end), "hello");
    assert!(end.is_guest());
    let me = rustix::process::getuid().as_raw();
    // Root and system accounts are nobody elsewhere; users are matched by name.
    let expected = if me < 1000 { u32::MAX } else { me };
    assert_eq!(end.cred().uid, expected);
}

#[test]
fn a_guest_key_does_not_make_a_member() {
    let cred = NOBODY;
    assert!(admit(Voucher::Member(cred.clone()), true).is_err());
    assert!(admit(Voucher::Guest("root".into()), false).is_err());
    let root = admit(Voucher::Guest("root".into()), true).unwrap();
    assert_eq!(root.cred.uid, u32::MAX);
    let stranger = admit(Voucher::Guest("no-such-user".into()), true).unwrap();
    assert_eq!(stranger.cred.uid, u32::MAX);
    // Nor is another cluster ever one of the accounts that services run as.
    for name in ["daemon", "nobody"] {
        let account = admit(Voucher::Guest(name.into()), true).unwrap();
        assert_eq!(account.cred.uid, u32::MAX, "{name}");
    }
}

#[test]
fn large_transfers_arrive_whole_and_do_not_pile_up() {
    let net = net(true);
    let big: Vec<u8> = (0..30_000_000_u32).map(|i| (i % 251) as u8).collect();
    let mut client = net.call();
    client.send(&"go").unwrap();
    let mut end = net.answer();
    assert_eq!(receive(&mut end), "go");
    end.queue(&big);
    // The reader sleeps first: the writer must be stopped long before the end.
    for _ in 0..200 {
        end.flush().unwrap();
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(end.backlog() > 20_000_000, "the tunnel swallowed too much");
    let reader = std::thread::spawn(move || client.recv::<Vec<u8>>().unwrap());
    while !end.flush().unwrap() {
        std::thread::yield_now();
    }
    assert!(reader.join().unwrap().unwrap() == big);
}

/// A task that writes what nobody reads yet, and gets input that it does not read yet, for
/// longer than a host may be silent: the other side answers all along.
#[test]
fn the_streams_of_a_task_may_stand_still() {
    let dir = tempfile::tempdir().unwrap();
    let (socket, node) = node_at(dir.path(), "n1");
    let tunnel = Tunnel::start(Key::generate().unwrap(), |l| println!("{l}")).unwrap();
    let tcp = TcpListener::bind("127.0.0.1:0").unwrap();
    let there = tcp.local_addr().unwrap().to_string();
    tunnel.silence(Duration::from_secs(2));
    tunnel.exit(tcp, socket);
    tunnel.nodes(BTreeMap::from([("n1".to_owned(), there)]));
    let gate = dir.path().join("gate.sock");
    tunnel.gate(Listener::bind(&gate, 0o600).unwrap());
    let mut client = Conn::connect(&gate).unwrap();
    client.queue(&"n1");
    client.send(&"knock").unwrap();
    let mut end = wait(|| node.accept().unwrap());
    assert_eq!(receive(&mut end), "knock");
    let big: Vec<u8> = (0..20_000_000_u32).map(|i| (i % 251) as u8).collect();
    end.queue(&big);
    let mut input = client.stream().try_clone().unwrap();
    input.set_nonblocking(false).unwrap();
    let mut frame = Vec::new();
    crate::encode(&big, &mut frame);
    let writer = std::thread::spawn(move || input.write_all(&frame));
    let stood_still = Instant::now();
    while stood_still.elapsed() < Duration::from_secs(5) {
        end.flush().unwrap();
        std::thread::sleep(Duration::from_millis(10));
    }
    let reader = std::thread::spawn(move || client.recv::<Vec<u8>>());
    let mut got = None;
    let started = Instant::now();
    while got.is_none() || end.backlog() > 0 {
        end.flush().unwrap();
        if got.is_none() {
            // The last bytes and the end of the stream can arrive in the same read.
            let open = end.fill().unwrap();
            got = end.take::<Vec<u8>>().unwrap();
            assert!(open || got.is_some(), "the input ended early");
        }
        assert!(started.elapsed() < Duration::from_secs(10), "took too long");
    }
    assert!(got.unwrap() == big, "the input was cut short");
    writer.join().unwrap().unwrap();
    assert!(reader.join().unwrap().unwrap().unwrap() == big);
}

/// A daemon tries again and again for as long as the other host is away.
#[test]
fn a_host_that_cannot_be_reached_is_named_once() {
    let dir = tempfile::tempdir().unwrap();
    let said = Arc::new(Mutex::new(Vec::new()));
    let log = Arc::clone(&said);
    let key = Key::generate().unwrap();
    let tunnel = Tunnel::start(key.clone(), move |l| log.lock().unwrap().push(l)).unwrap();
    // Nobody listens there, for now.
    let free = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = free.local_addr().unwrap().to_string();
    drop(free);
    let door = dir.path().join("door");
    tunnel.enter(Listener::bind(&door, 0o600).unwrap(), addr.clone());
    for _ in 0..5 {
        let answer = Conn::connect(&door).unwrap().recv::<String>();
        assert_eq!(answer.ok().flatten(), None);
    }
    // The number of the error differs between systems.
    let refused = io::Error::from(rustix::io::Errno::CONNREFUSED);
    let away = format!("cannot reach {addr}: {refused}");
    assert_eq!(*said.lock().unwrap(), std::slice::from_ref(&away));

    let service = Listener::bind(&dir.path().join("service"), 0o600).unwrap();
    let there = Tunnel::start(key, |l| println!("{l}")).unwrap();
    let tcp = TcpListener::bind(&addr).unwrap();
    there.exit(tcp, dir.path().join("service"));
    for _ in 0..2 {
        let mut client = Conn::connect(&door).unwrap();
        client.send(&"hello").unwrap();
        assert_eq!(receive(&mut wait(|| service.accept().unwrap())), "hello");
    }
    let back = format!("{addr} can be reached again");
    assert_eq!(*said.lock().unwrap(), [away, back]);
}

#[test]
fn many_connections_at_once_do_not_mix() {
    let net = net(true);
    let clients: Vec<_> = (0..100_u32)
        .map(|i| {
            let mut c = net.call();
            c.send(&i).unwrap();
            (i, c)
        })
        .collect();
    let mut open = Vec::new();
    for _ in 0..100 {
        let mut end = net.answer();
        let n: u32 = wait(|| {
            end.fill().unwrap();
            end.take().unwrap()
        });
        end.queue(&(n * 7));
        assert!(end.flush().unwrap());
        // Leave it open for the client to read.
        open.push(end);
    }
    for (i, mut c) in clients {
        assert_eq!(c.recv::<u32>().unwrap(), Some(i * 7));
    }
    drop(open);
}

#[test]
fn key_files_are_checked() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("key");
    let key = Key::generate().unwrap();
    std::fs::write(&path, key.to_hex() + "\n").unwrap();
    let mode = |m| std::fs::set_permissions(&path, std::fs::Permissions::from_mode(m)).unwrap();
    mode(0o644);
    assert!(Key::load(&path).is_err());
    mode(0o600);
    assert_eq!(Key::load(&path).unwrap().0, key.0);
    std::fs::write(&path, "abc").unwrap();
    assert!(Key::load(&path).is_err());
    // Another's key is no key: they can read it and put another in its place.
    assert!(private(0o600, 1000, 1000) && private(0o400, 0, 1000));
    assert!(!private(0o600, 1001, 1000) && !private(0o640, 1000, 1000));
}

/// Someone on the network who sends what was meant for one host to another.
fn turned(to: std::net::SocketAddr) -> String {
    use std::net::{Shutdown, TcpStream};
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let pipe = |mut from: TcpStream, mut into: TcpStream| {
        std::thread::spawn(move || {
            // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=test relay helper ignores peer disconnect before write-half shutdown
            let _ = io::copy(&mut from, &mut into);
            // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=test relay helper best-effort write-half shutdown
            let _ = into.shutdown(Shutdown::Write);
        });
    };
    std::thread::spawn(move || {
        for from in listener.incoming().flatten() {
            let Ok(onward) = TcpStream::connect(to) else {
                continue;
            };
            pipe(from.try_clone().unwrap(), onward.try_clone().unwrap());
            pipe(onward, from);
        }
    });
    addr
}

/// True if the connection is cut off without an answer.
fn gets_nothing(client: &mut Conn) -> bool {
    client
        .stream()
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    !matches!(client.recv::<String>(), Ok(Some(_)))
}

#[test]
fn a_connection_turned_back_to_its_own_cluster_gets_nowhere() {
    let dir = tempfile::tempdir().unwrap();
    let at = |name: &str| dir.path().join(name);
    std::fs::create_dir(at("clusters")).unwrap();
    let service = Listener::bind(&at("ctl.sock"), 0o600).unwrap();
    let tcp = TcpListener::bind("127.0.0.1:0").unwrap();
    let home = tcp.local_addr().unwrap();
    let pair = Key::generate().unwrap();
    // The controller of cluster `east`, which has a door to `west`.
    let tunnel = Tunnel::start(Key::generate().unwrap(), |l| println!("{l}")).unwrap();
    tunnel.guests(vec![pair.clone()]);
    tunnel.cluster("east");
    tunnel.exit(tcp, at("ctl.sock"));
    let door = Listener::bind(&at("clusters/west.sock"), 0o600).unwrap();
    tunnel.enter_cluster(door, turned(home), pair);
    let mut client = Conn::connect(&at("clusters/west.sock")).unwrap();
    client.send(&"cancel job 7").unwrap();
    assert!(gets_nothing(&mut client));
    assert!(service.accept().unwrap().is_none(), "it came home");
}

/// The socket of the daemon of a node, where one is.
fn node_at(dir: &Path, name: &str) -> (PathBuf, Listener) {
    let dir = dir.join(name);
    std::fs::create_dir(&dir).unwrap();
    crate::paths::set_local_node(&dir, name).unwrap();
    let socket = crate::paths::node(&dir);
    let listener = Listener::bind(&socket, 0o600).unwrap();
    (socket, listener)
}

#[test]
fn a_connection_turned_to_another_node_gets_nowhere() {
    let dir = tempfile::tempdir().unwrap();
    let (socket, node) = node_at(dir.path(), "n2");
    let tcp = TcpListener::bind("127.0.0.1:0").unwrap();
    let there = tcp.local_addr().unwrap();
    let tunnel = Tunnel::start(Key::generate().unwrap(), |l| println!("{l}")).unwrap();
    tunnel.exit(tcp, socket);
    // The way to `n1` leads to `n2`, whose own way is as it should be.
    let n1 = ("n1".to_owned(), turned(there));
    tunnel.nodes(BTreeMap::from([n1, ("n2".to_owned(), there.to_string())]));
    let gate = dir.path().join("gate.sock");
    tunnel.gate(Listener::bind(&gate, 0o600).unwrap());
    let mut client = Conn::connect(&gate).unwrap();
    client.queue(&"n1");
    client.send(&"knock").unwrap();
    assert!(gets_nothing(&mut client));
    assert!(node.accept().unwrap().is_none(), "n2 took it for its own");
    // Who means n2 gets there.
    let mut client = Conn::connect(&gate).unwrap();
    client.queue(&"n2");
    client.send(&"knock").unwrap();
    let mut end = wait(|| node.accept().unwrap());
    assert_eq!(receive(&mut end), "knock");
}

#[test]
fn unfinished_handshakes_do_not_keep_the_others_out() {
    let net = net(true);
    // More connections than are kept half open, none of which says a word.
    let strangers: Vec<_> = (0..1100)
        .map(|i| {
            if i % 64 == 0 {
                std::thread::sleep(Duration::from_millis(2));
            }
            std::net::TcpStream::connect(&net.addr).unwrap()
        })
        .collect();
    let mut client = net.call();
    client.send(&"hello").unwrap();
    let mut end = net.answer();
    assert_eq!(receive(&mut end), "hello");
    drop(strangers);
}

#[test]
fn a_gate_waits_for_a_short_name_only() {
    use std::io::Write;
    let dir = tempfile::tempdir().unwrap();
    let gate = dir.path().join("gate.sock");
    let tunnel = Tunnel::start(Key::generate().unwrap(), |l| println!("{l}")).unwrap();
    tunnel.gate(Listener::bind(&gate, 0o600).unwrap());
    let mut caller = UnixStream::connect(&gate).unwrap();
    caller
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    caller.write_all(&(10_u32 << 20).to_le_bytes()).unwrap();
    // It may hang up before it has all of this.
    // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=test expects server may close socket before write completes
    let _ = caller.write_all(&vec![0; 64 << 10]);
    let heard = caller.read(&mut [0]);
    let closed = matches!(&heard, Ok(0))
        || matches!(&heard, Err(e) if e.kind() == io::ErrorKind::ConnectionReset);
    assert!(closed, "{heard:?}");
}

// Guests come to a controller, which runs on Linux. There whoever finds a socket full waits.
#[cfg(target_os = "linux")]
#[test]
fn another_cluster_cannot_take_every_connection() {
    let dir = tempfile::tempdir().unwrap();
    let at = |name: &str| dir.path().join(name);
    std::fs::create_dir(at("clusters")).unwrap();
    let service = Listener::bind(&at("ctl.sock"), 0o600).unwrap();
    let tcp = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = tcp.local_addr().unwrap().to_string();
    let pair = Key::generate().unwrap();
    let there = Tunnel::start(Key::generate().unwrap(), |_| {}).unwrap();
    there.guests(vec![pair.clone()]);
    there.cluster("west");
    there.exit(tcp, at("ctl.sock"));
    let here = Tunnel::start(Key::generate().unwrap(), |_| {}).unwrap();
    let door = Listener::bind(&at("clusters/west.sock"), 0o600).unwrap();
    here.enter_cluster(door, addr, pair);
    let calls: Vec<_> = (0..600)
        .map(|_| {
            let mut call = Conn::connect(&at("clusters/west.sock")).unwrap();
            call.send(&"mine").unwrap();
            call
        })
        .collect();
    std::thread::sleep(Duration::from_secs(3));
    let admitted = std::iter::from_fn(|| service.accept().unwrap()).count();
    assert!((256..=512).contains(&admitted), "{admitted}");
    drop(calls);
}

/// What both ends mix into the handshake must stay as it is, or hosts of different versions
/// cannot reach each other at all, not even to say that they differ.
#[test]
fn the_handshake_is_what_other_versions_speak() {
    use std::io::Write;
    let dir = tempfile::tempdir().unwrap();
    let (socket, _node) = node_at(dir.path(), "n1");
    let tcp = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = tcp.local_addr().unwrap();
    let key = Key::generate().unwrap();
    let psk = key.0;
    let tunnel = Tunnel::start(key, |l| println!("{l}")).unwrap();
    tunnel.exit(tcp, socket);
    let pattern = "Noise_NNpsk0_25519_ChaChaPoly_BLAKE2s".parse().unwrap();
    let mut caller = snow::Builder::new(pattern)
        .prologue(b"purr tunnel 2\0node n1")
        .unwrap()
        .psk(0, &psk)
        .unwrap()
        .build_initiator()
        .unwrap();
    let mut packet = [0; 128];
    let n = caller.write_message(&[], &mut packet[2..]).unwrap();
    packet[..2].copy_from_slice(&(n as u16).to_be_bytes());
    let mut stream = std::net::TcpStream::connect(addr).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    stream.write_all(&packet[..2 + n]).unwrap();
    let mut length = [0; 2];
    stream.read_exact(&mut length).unwrap();
    let mut answer = vec![0; usize::from(u16::from_be_bytes(length))];
    stream.read_exact(&mut answer).unwrap();
    caller.read_message(&answer, &mut [0; 128]).unwrap();
    assert!(caller.is_handshake_finished());
}

#[test]
fn a_stranger_cannot_fill_the_log() {
    let net = net(true);
    for _ in 0..50 {
        let mut stranger = std::net::TcpStream::connect(&net.addr).unwrap();
        stranger
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        // A whole first message of a handshake, made of nothing: turned away at once.
        let mut nonsense = [0x55; 66];
        nonsense[..2].copy_from_slice(&64_u16.to_be_bytes());
        stranger.write_all(&nonsense).unwrap();
        // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=test expects server resets or closes invalid handshake socket
        let _ = stranger.read_to_end(&mut Vec::new());
    }
    let lines = net.log.lock().unwrap();
    let failures = lines.iter().filter(|l| l.contains("failed")).count();
    assert!((1..=10).contains(&failures), "{failures}: {lines:?}");
}

/// A directory that answers late: each guest's name takes it a while.
fn slow_to_admit_guests(voucher: Voucher, guest: bool) -> std::io::Result<crate::conn::Vouch> {
    if guest {
        std::thread::sleep(Duration::from_millis(1500));
    }
    admit(voucher, guest)
}

#[test]
fn a_slow_directory_holds_up_only_the_guest_it_is_asked_about() {
    let dir = tempfile::tempdir().unwrap();
    let at = |name: &str| dir.path().join(name);
    std::fs::create_dir(at("clusters")).unwrap();
    let service = Listener::bind(&at("ctl.sock"), 0o600).unwrap();
    let tcp = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = tcp.local_addr().unwrap().to_string();
    let [east, west, pair] = [(); 3].map(|()| Key::generate().unwrap());
    let log = |l| println!("{l}");
    let (there, _) = Tunnel::thread(west.clone(), log, slow_to_admit_guests).unwrap();
    there.guests(vec![pair.clone()]);
    there.cluster("west");
    there.exit(tcp, at("ctl.sock"));
    let abroad = Tunnel::start(east, log).unwrap();
    let door = Listener::bind(&at("clusters/west.sock"), 0o600).unwrap();
    abroad.enter_cluster(door, addr.clone(), pair);
    let home = Tunnel::start(west, log).unwrap();
    home.enter(Listener::bind(&at("door"), 0o600).unwrap(), addr);

    let mut guest = Conn::connect(&at("clusters/west.sock")).unwrap();
    guest.send(&"abroad").unwrap();
    // Its name is being looked up by now.
    std::thread::sleep(Duration::from_millis(100));
    let started = Instant::now();
    let mut member = Conn::connect(&at("door")).unwrap();
    member.send(&"home").unwrap();
    let mut first = wait(|| service.accept().unwrap());
    assert_eq!(receive(&mut first), "home");
    assert!(started.elapsed() < Duration::from_secs(1));
    let mut later = wait(|| service.accept().unwrap());
    assert_eq!(receive(&mut later), "abroad");
    assert!(later.is_guest());
}
