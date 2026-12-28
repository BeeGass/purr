//! The separate policy package, exercised in a disposable VM with a private
//! controller, one virtual node and local socket endpoints created here.

use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::time::{Duration, Instant};

use purr_plugin::policy::Packet;

use crate::harness::{Cluster, Plan, can_run};

fn start(own: String) -> Cluster {
    assert!(can_run() && std::env::var_os("PURR_VM").is_some());
    Cluster::new(Plan {
        nodes: vec![2],
        own,
        ..Plan::default()
    })
}

fn private() -> tempfile::TempDir {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    dir
}

fn file(path: &Path, bytes: impl AsRef<[u8]>) {
    std::fs::write(path, bytes).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
}

/// An import-free module comparing one i64 argument with a small constant.
fn rule(index: u8, bound: u8, operation: u8) -> Vec<u8> {
    let mut wasm = b"\0asm\x01\0\0\0".to_vec();
    wasm.extend([1, 37, 1, 0x60, 32]);
    wasm.extend([0x7e; 32]);
    wasm.extend([1, 0x7f, 3, 2, 1, 0, 7, 18, 1, 14]);
    wasm.extend(b"purr_policy_v1");
    wasm.extend([
        0, 0, 10, 9, 1, 7, 0, 0x20, index, 0x42, bound, operation, 0x0b,
    ]);
    wasm
}

#[test]
#[ignore = "requires separate purr-policy helper inside the test VM"]
fn a_wasm_policy_sees_rewrites_and_fails_closed_on_reload() {
    let dir = private();
    let module = dir.path().join("one.wasm");
    let program = dir.path().join("trusted");
    // cpus_per_task <= 1
    file(&module, rule(10, 1, 0x57));
    file(
        &program,
        r#"#!/bin/sh
while IFS= read -r line; do
    case "$line" in
       *rewrite-me*) echo '{"set":{"cpus_per_task":2}}' ;;
       *) echo '{}' ;;
    esac
done
"#,
    );
    let own = format!(
        "Plugin=one Wasm={} Hooks=submit Timeout=2s\nPlugin=rewrite Program={} Hooks=submit\n",
        module.display(),
        program.display()
    );
    let c = start(own);
    let script = "#!/bin/sh\nexit 0\n";
    let run = |args: &[&str]| c.run_with("sbatch", args, script);
    for args in [
        &["-c2"][..],
        &["-c1", "-J", "rewrite-me"],
        &["--test-only", "-c2"],
        &["--size-hints", "-c2"],
        &["--size-hints", "-c1", "-J", "rewrite-me"],
    ] {
        let result = run(args);
        assert_ne!(result.code, 0, "{result:?}");
        assert!(result.err.contains("refused by site policy"), "{result:?}");
    }
    for (first, second) in [("-c1", "-c2"), ("-c2", "-c1")] {
        let result = c.run(
            "purr",
            &["group", first, "--wrap=true", ":", second, "--wrap=true"],
        );
        assert_ne!(result.code, 0, "{result:?}");
        assert!(result.err.contains("refused by site policy"), "{result:?}");
        assert_eq!(c.run("squeue", &["-h"]).ok(), "");
    }
    let accepted = c.sbatch(&["-c1", "--size-hints"], "true");
    c.wait_state(accepted, &["COMPLETED"]);
    // The resident module is pinned until a configuration reload.
    file(&module, "invalid");
    run(&["-c1"]).ok();
    c.run("scontrol", &["reconfigure"]).ok();
    assert_ne!(run(&["-c1"]).code, 0);
    c.run("scontrol", &["ping"]).ok();
}

fn listener(path: &Path) -> UnixListener {
    let server = UnixListener::bind(path).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
    server.set_nonblocking(true).unwrap();
    server
}

#[test]
#[ignore = "requires separate purr-policy helper inside the test VM"]
fn a_filter_restricts_real_placement_and_reload_does_not_widen_old_grants() {
    assert!(can_run() && std::env::var_os("PURR_VM").is_some());
    let dir = private();
    let module = dir.path().join("subset.wasm");
    // Stable node index equals 1.
    file(&module, rule(24, 1, 0x51));
    let c = Cluster::new(Plan {
        nodes: vec![2, 2, 2],
        own: format!(
            "Plugin=pool Wasm={} Hooks=filter Timeout=2s\n",
            module.display()
        ),
        ..Plan::default()
    });
    for option in ["--nodelist=n0", "--exclude=n1", "-N2"] {
        let result = c.run_with("sbatch", &[option], "#!/bin/sh\nexit 0\n");
        assert_ne!(result.code, 0, "{option}: {result:?}");
    }
    let mixed = c.run(
        "purr",
        &[
            "group",
            "-w",
            "n1",
            "--wrap=true",
            ":",
            "-w",
            "n0",
            "--wrap=true",
        ],
    );
    assert_ne!(mixed.code, 0, "{mixed:?}");
    assert_eq!(c.run("squeue", &["-h"]).ok(), "");
    let held = c.sbatch(&["--hold"], "true");
    file(&module, rule(24, 2, 0x51));
    c.run("scontrol", &["reconfigure"]).ok();
    let fresh = c.sbatch(&[], "true");
    c.run("scontrol", &["release", &held.to_string()]).ok();
    for (id, node) in [(held, "n1"), (fresh, "n2")] {
        c.wait_state(id, &["COMPLETED"]);
        assert_eq!(c.sacct(id, "NodeList"), node);
    }
    // No such node: empty subset is an explicit refusal.
    file(&module, rule(24, 8, 0x51));
    c.run("scontrol", &["reconfigure"]).ok();
    let none = c.run_with("sbatch", &[], "#!/bin/sh\nexit 0\n");
    assert!(
        none.code != 0 && none.err.contains("no nodes remain"),
        "{none:?}"
    );
}

fn receive(server: &UnixListener) -> (UnixStream, [i64; 32]) {
    let until = Instant::now() + Duration::from_secs(6);
    let mut stream = loop {
        match server.accept() {
            Ok((socket, _)) => break socket,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < until => {
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(e) => panic!("no bounded policy query: {e}"),
        }
    };
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let mut input = String::new();
    Read::by_ref(&mut stream)
        .take(1025)
        .read_to_string(&mut input)
        .unwrap();
    assert!(!input.contains("secret") && !input.contains('/'));
    let packet = Packet::read(input.strip_suffix('\n').unwrap()).unwrap();
    (stream, packet.0)
}

#[test]
#[ignore = "requires separate purr-policy helper inside the test VM"]
fn socket_gate_and_committed_sink_have_only_numeric_data() {
    let dir = private();
    let admission = dir.path().join("gate");
    let accounting = dir.path().join("sink");
    let gate = listener(&admission);
    let sink = listener(&accounting);
    let own = format!(
        "Plugin=gate Socket={} Hooks=submit,modify Timeout=2s\nPlugin=accounting Socket={} Hooks=account Timeout=3s\n",
        admission.display(),
        accounting.display()
    );
    let c = start(own);
    let handler = std::thread::spawn(move || {
        let mut observed = Vec::new();
        for decision in ["1\n", "0\n", "1\n"] {
            let (mut stream, words) = receive(&gate);
            observed.push(words);
            stream.write_all(decision.as_bytes()).unwrap();
        }
        observed
    });
    let job = c.sbatch(
        &[
            "-J",
            "secret-job",
            "-c1",
            "--hold",
            "--time=5",
            "--export=SECRET=secret-value",
        ],
        "echo secret-payload",
    );
    let id = format!("JobId={job}");
    let changed = c.run("scontrol", &["update", &id, "TimeLimit=1"]);
    assert_ne!(changed.code, 0, "{changed:?}");
    c.run("scontrol", &["update", &id, "TimeLimit=2"]).ok();
    let packets = handler.join().unwrap();
    assert_eq!((packets[0][0], packets[0][10]), (1, 1));
    for (i, packet) in packets[1..].iter().enumerate() {
        assert_eq!((packet[0], packet[4], packet[23]), (2, i64::from(job), 1));
        assert_eq!(packet[17], (i as i64 + 1) * 60_000);
    }
    c.run("scontrol", &["release", &job.to_string()]).ok();
    let (_unanswered, packet) = receive(&sink);
    assert_eq!(
        (packet[0], packet[4], packet[5], packet[29], packet[31]),
        (3, i64::from(job), 0, 1, 1)
    );
    assert_eq!(c.sacct(job, "State"), "COMPLETED");
    // The listener is deliberately still holding the acknowledgement.
    c.run("scontrol", &["ping"]).ok();
}

#[test]
#[ignore = "requires separate purr-policy helper inside the test VM"]
fn silent_or_malformed_policy_never_admits_work_or_stalls_the_controller() {
    let dir = private();
    let socket = dir.path().join("gate");
    let gate = listener(&socket);
    let c = start(format!(
        "Plugin=gate Socket={} Hooks=submit Timeout=1s\n",
        socket.display()
    ));
    let mut submission = c.command("sbatch", &["--wrap=true"]).spawn().unwrap();
    let (_held, _) = receive(&gate);
    c.run("scontrol", &["ping"]).ok();
    assert!(submission.try_wait().unwrap().is_none());
    assert!(!submission.wait().unwrap().success());
    let mut submission = c.command("sbatch", &["--wrap=true"]).spawn().unwrap();
    let (mut bad, _) = receive(&gate);
    bad.write_all(b"1\n1\n").unwrap();
    drop(bad);
    assert!(!submission.wait().unwrap().success());
    assert_eq!(c.run("squeue", &["-h"]).ok(), "");
}
