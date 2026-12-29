use super::*;
use std::os::unix::fs::PermissionsExt as _;
use std::os::unix::net::UnixListener;

fn bytes(resources: &str, body: &str) -> Vec<u8> {
    let params = " i64".repeat(purr_plugin::policy::WIDTH);
    let wat = format!(
        r#"(module {resources}
        (func (export "purr_policy_v1") (param{params}) (result i32) {body}))"#
    );
    wat::parse_str(wat).unwrap()
}

fn sample(cpus: i64) -> Packet {
    let mut words = [0; 32];
    words[0] = 1;
    words[10] = cpus;
    Packet(words)
}

#[test]
fn guide_module_and_socket_example_are_executable() {
    let guide = include_str!("../../docs/policy.md");
    let example = |language: &str| {
        guide
            .split_once(&format!("```{language}\n"))
            .unwrap()
            .1
            .split_once("\n```")
            .unwrap()
            .0
    };
    let module = Wasm::compile(&wat::parse_str(example("wat")).unwrap()).unwrap();
    let mut input = Packet::read(example("json")).unwrap();
    assert_eq!(module.decide(input), Ok(true));
    input.0[10] = 5;
    assert_eq!(module.decide(input), Ok(false));
}

#[test]
fn a_resident_module_has_fresh_state_and_fuel_for_each_decision() {
    let policy = Wasm::compile(&bytes(
        "(global $used (mut i32) (i32.const 0))",
        "global.get $used if unreachable end i32.const 1 global.set $used
        local.get 10 i64.const 8 i64.le_u",
    ))
    .unwrap();
    for i in 0..4096 {
        let cpus = i % 32;
        assert_eq!(policy.decide(sample(cpus)), Ok(cpus <= 8));
    }
}

#[test]
fn memory_imports_traps_invalid_values_and_unbounded_programs_fail_closed() {
    for import in [
        "path_open",
        "sock_open",
        "environ_get",
        "fd_read",
        "random_get",
    ] {
        let name = format!(r#"(import "wasi_snapshot_preview1" "{import}" (func))"#);
        assert!(Wasm::compile(&bytes(&name, "i32.const 1")).is_err());
    }
    assert!(Wasm::compile(&[0; 32]).is_err());
    assert!(Wasm::compile(&vec![0; usize::try_from(MODULE_BYTES + 1).unwrap()]).is_err());
    for (resource, body) in [
        ("(memory 17)", "i32.const 1"),
        ("(memory 1)", "i32.const 17 memory.grow drop i32.const 1"),
        ("(table 257 funcref)", "i32.const 1"),
        ("", "unreachable"),
        ("", "i32.const -1"),
        ("", "i32.const 2"),
        ("", "loop br 0 end i32.const 1"),
        ("(start $init) (func $init loop br 0 end)", "i32.const 1"),
        ("(func $rec call $rec)", "call $rec i32.const 1"),
    ] {
        let policy = Wasm::compile(&bytes(resource, body)).unwrap();
        assert!(policy.decide(sample(1)).is_err(), "{resource} {body}");
    }
    for wat in [
        "(module)",
        r#"(module (func (export "purr_policy_v1") (result i32) i32.const 1))"#,
    ] {
        assert!(
            Wasm::compile(&wat::parse_str(wat).unwrap())
                .unwrap()
                .decide(sample(1))
                .is_err()
        );
    }
}

#[test]
fn no_partial_or_free_form_input_reaches_the_gate() {
    let p = sample(1);
    for line in [
        p.line(),
        format!("{}!\n", p.line()),
        "x".repeat(1025),
        "{\"env\":\"private\"}\n".into(),
    ] {
        assert!(
            serve(line.as_bytes(), Vec::new(), |_| panic!(
                "invalid frame forwarded"
            ))
            .is_err()
        );
    }
    let input = format!("{}\n{}\n", p.line(), sample(3).line());
    let mut output = Vec::new();
    serve(input.as_bytes(), &mut output, |packet| Ok(packet == p)).unwrap();
    assert_eq!(
        String::from_utf8(output).unwrap(),
        format!("{ALLOW}\n{REFUSE}\n")
    );
}

#[test]
fn local_rpc_has_one_exact_decision_per_connection() {
    let root = tempfile::tempdir_in("/tmp").unwrap();
    std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let path = root.path().join("decision");
    let listener = UnixListener::bind(&path).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let p = sample(6);
    for (response, expected) in [
        ("0\n", Some(false)),
        ("1\n", Some(true)),
        ("1\n0", None),
        ("", None),
        ("1", None),
        ("{}", None),
        ("2\n", None),
    ] {
        std::thread::scope(|scope| {
            let stream = scope.spawn(|| {
                let end = std::time::Instant::now() + Duration::from_secs(2);
                let mut socket = loop {
                    match listener.accept() {
                        Ok((stream, _)) => break stream,
                        Err(e)
                            if e.kind() == io::ErrorKind::WouldBlock
                                && std::time::Instant::now() < end =>
                        {
                            std::thread::sleep(Duration::from_millis(2));
                        }
                        Err(e) => panic!("no test connection within the deadline: {e}"),
                    }
                };
                socket
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                let mut line = String::new();
                socket.read_to_string(&mut line).unwrap();
                assert_eq!(line, format!("{}\n", p.line()));
                socket.write_all(response.as_bytes()).unwrap();
            });
            assert_eq!(exchange(&path, p).ok(), expected);
            stream.join().unwrap();
        });
    }
    let link = root.path().join("link");
    std::os::unix::fs::symlink(&path, &link).unwrap();
    assert!(exchange(&link, p).is_err());
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o777)).unwrap();
    assert!(exchange(&path, p).is_err());
}

#[test]
fn untrusted_modules_are_never_loaded() {
    let root = tempfile::tempdir_in("/tmp").unwrap();
    std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let path = root.path().join("check.wasm");
    std::fs::write(&path, bytes("", "i32.const 1")).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    assert!(Wasm::load(&path).is_ok());
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o666)).unwrap();
    assert!(Wasm::load(&path).is_err());
}
