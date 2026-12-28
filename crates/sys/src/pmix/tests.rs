//! The text of versions, and a server against the library of this machine where there is one.

use super::*;

#[test]
fn the_major_version_is_the_first_number() {
    let text = "OpenPMIx 5.0.9a1 (PMIx Standard: 5.1, Stable ABI: 5.0)";
    assert_eq!(ffi::major_of(text), 5);
    assert_eq!(ffi::major_of("3.2.3"), 3);
    assert_eq!(ffi::major_of("unknown"), 0);
}

/// One test for the real library, which has one server in a process.
#[test]
fn a_server_tells_its_processes_where_to_find_it() {
    let major = match version() {
        Ok((major, _)) => major,
        Err(e) => return eprintln!("skipped: {e}"),
    };
    assert!(major >= 3, "{major}");
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().to_str().unwrap();
    let mut server = Server::start(path, || {}).unwrap();
    let nodes = [("n1".to_owned(), vec![0, 1]), ("n2".to_owned(), vec![2])];
    let step = Step {
        namespace: "slurm.pmix.7.0",
        id: "7.0",
        dir: path,
        nodes: &nodes,
        node: 0,
        uid: rustix::process::getuid().as_raw(),
        gid: rustix::process::getgid().as_raw(),
    };
    server.register(&step).unwrap();
    let env = server.environment(1).unwrap();
    let get = |name: &str| {
        let found = env.iter().find(|e| e.0 == name.as_bytes());
        found.map(|e| String::from_utf8_lossy(&e.1).into_owned())
    };
    assert_eq!(get("PMIX_NAMESPACE").as_deref(), Some("slurm.pmix.7.0"));
    assert_eq!(get("PMIX_RANK").as_deref(), Some("1"));
    let uri = env.iter().find(|e| e.0.starts_with(b"PMIX_SERVER_URI"));
    assert!(uri.is_some(), "{env:?}");
    assert!(server.poll().is_none());
    assert!(Server::start(path, || {}).is_err(), "there is one already");
    // It ends, and gives back what it has made.
    server.finish();
}
