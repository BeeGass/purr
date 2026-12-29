//! Disposable VM only. Private root, test authority and emulated PKey policy.
use crate::fixture::{Ctl, Job, Node, Setup, alive, descendants, line_of, wait_until};
use crate::root::{alices, root_with_users};
use purr_core::job::{EndCause, NodeEnd};
use purr_core::msg::{CtlMsg, NodeMsg};
use purr_core::tenant::Policy;
use purr_core::time::Span;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Stdio};

tests!(
    mutual_tls_with_an_ephemeral_identity_and_a_read_only_root,
    withdrawal_precedes_exit_and_a_new_attempt_gets_a_fresh_identity,
    loss_of_either_daemon_withdraws_the_lease,
    an_unavailable_or_untrusted_issuer_never_starts_a_task,
    an_unacknowledged_withdrawal_blocks_the_next_tenant,
    absent_policy_is_never_an_unconfined_launch,
    a_suspended_task_still_loses_its_identity_at_expiry,
    symlinked_or_damaged_intent_fences_the_node,
    ib_pkey_sm_provider_enforces_membership_and_generation_fencing,
    fabric_error_taxonomy_and_gateway_name_validation,
    subprocess_revoker_rejects_untrusted_script_and_redacts_debug,
    external_revoker_active_revoked_and_timeout_semantics,
);

fn in_vm() -> bool {
    let supported = Path::new("/.vmctl").exists() && root_with_users();
    if !supported {
        println!("skipped: tenant fixtures run only inside the disposable VM");
    }
    supported
}

fn openssl() -> &'static str {
    if Path::new("/run/purr-test-openssl").exists() {
        "/run/purr-test-openssl"
    } else {
        "/usr/bin/openssl"
    }
}

// Only bring up loopback in the newly created namespace. The test PKey
// is a label in a private registry, never a physical network change.
const PROGRAM: &str = r#"#!/bin/sh
set -eu
cd "$(dirname "$0")"
case "$1" in
 activate)
    test "$6" = mock
    test -e "$7"
    test -e "$8"
    test ! -f reject
    nsenter --net="$7" ip link set lo up
    echo "$2 $3 $4 $5 $6 $7 $8 $(readlink "$7")" > enrolled
    mv enrolled active
    ;;
 revoke)
    test ! -f stuck
    if test -f active; then
        read -r token id uid end fabric ns cert identity < active
        if test "$token" = "$2"; then
            if test -e "$ns"; then
                exec 3<"$ns"
                if test "$(readlink /proc/self/fd/3)" = "$identity"; then
                    nsenter --net=/proc/self/fd/3 ip link set lo down
                fi
            fi
            rm -f active
        fi
    fi
    echo "$2" > withdrawn
    ;;
 *) exit 9 ;;
esac
printf '{"message":"%s %s"}\n' "$1" "$2"
"#;

fn binary(root: &Path, src: &str, target: &str) {
    let copy = |src: &str, dest: &str| {
        let path = root.join(dest.trim_start_matches('/'));
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::copy(src, path).unwrap();
    };
    copy(src, target);
    let libs = Command::new("ldd").arg(src).output().unwrap();
    assert!(libs.status.success());
    for file in std::str::from_utf8(&libs.stdout)
        .unwrap()
        .split_whitespace()
        .filter(|f| f.starts_with('/'))
    {
        copy(file, file);
    }
}

fn setup(ctl: &Ctl) -> Setup {
    let root = ctl.path("image");
    for sub in ["dev", "work", "tmp", "run"] {
        let dir = root.join(sub);
        fs::create_dir_all(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
    }
    fs::set_permissions(&root, fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(root.join("dev/null"), b"").unwrap();
    binary(&root, "/bin/sh", "/bin/sh");
    binary(&root, "/usr/bin/sleep", "/usr/bin/sleep");
    binary(&root, "/usr/bin/id", "/usr/bin/id");
    binary(&root, openssl(), "/usr/bin/openssl");
    let runtime = ctl.path("runtime");
    fs::create_dir(&runtime).unwrap();
    fs::set_permissions(&runtime, fs::Permissions::from_mode(0o700)).unwrap();
    let program = ctl.path("policy");
    fs::write(&program, PROGRAM).unwrap();
    fs::set_permissions(&program, fs::Permissions::from_mode(0o700)).unwrap();
    let status = Command::new(openssl())
        .current_dir(ctl.dir.path())
        .env("OPENSSL_CONF", "/dev/null")
        .args([
            "req",
            "-x509",
            "-newkey",
            "ed25519",
            "-noenc",
            "-keyout",
            "issuer.key",
            "-out",
            "issuer.pem",
            "-days",
            "1",
            "-subj",
            "/CN=Disposable test issuer",
            "-addext",
            "basicConstraints=critical,CA:TRUE",
            "-addext",
            "keyUsage=critical,keyCertSign,cRLSign",
        ])
        .stdout(Stdio::null())
        .output()
        .unwrap();
    assert!(
        status.status.success(),
        "test issuer unavailable: {}",
        String::from_utf8_lossy(&status.stderr)
    );
    let policy = Policy {
        name: "lab".into(),
        partition: "main".into(),
        domain: "lab.example".into(),
        root: root.display().to_string(),
        runtime: runtime.display().to_string(),
        ca_cert: ctl.path("issuer.pem").display().to_string(),
        ca_key: ctl.path("issuer.key").display().to_string(),
        openssl: openssl().into(),
        program: program.display().to_string(),
        fabric: Some("mock".into()),
        first: 210_000,
        count: 3,
        seconds: 600,
        withdrawal: None,
    };
    let mut setup = Setup::default();
    setup.params.tenants.push(policy);
    setup
}

fn batch(node: &Node, script: &str) -> Job {
    let mut job = alices(node, script);
    job.spec().tenant = Some("lab".into());
    job.spec().tail = 2048;
    job.info.limit = Span::from_secs(120);
    job
}

fn clear(ctl: &Ctl, node: &Node) {
    assert!(!ctl.path("active").exists());
    for entry in fs::read_dir(ctl.path("runtime")).unwrap().flatten() {
        assert!(entry.file_name().to_string_lossy().starts_with("uid-"));
        assert_eq!(entry.metadata().unwrap().len(), 0);
    }
    assert!(!node.dir.join("spool/tenant-intent-v1").exists());
}

fn mutual_tls_with_an_ephemeral_identity_and_a_read_only_root() {
    if !in_vm() {
        return;
    }
    let ctl = Ctl::new();
    let mut node = ctl.start("n", setup(&ctl));
    let script = r#"#!/bin/sh
set -eu
test "$(id -u)" = "$PURR_TENANT_UID"
test "$(id -g)" = "$PURR_TENANT_UID"
test "$(pwd)" = /work
test ! -e /proc/self
test ! -e /etc/passwd
test ! -e /run/issuer.key
test ! -w /bin/sh
test ! -w "$PURR_SVID_KEY"
test -r "$PURR_SVID_KEY"
echo ok > /tmp/test
openssl verify -trusted "$PURR_SVID_BUNDLE" -purpose sslclient "$PURR_SVID_CERT" >/dev/null
openssl s_server -accept 127.0.0.1:9443 -cert "$PURR_SVID_CERT" -key "$PURR_SVID_KEY" -CAfile "$PURR_SVID_BUNDLE" -Verify 1 -verify_return_error -naccept 1 -www >/dev/null 2>&1 &
server=$!
sleep .3
printf 'GET / HTTP/1.0\r\n\r\n' | openssl s_client -connect 127.0.0.1:9443 -CAfile "$PURR_SVID_BUNDLE" -cert "$PURR_SVID_CERT" -key "$PURR_SVID_KEY" -verify_return_error -quiet >/dev/null 2>&1
wait "$server"
echo "mutual-tls $PURR_TENANT_UID $PURR_SPIFFE_ID"
"#;
    let job = batch(&node, script);
    let run = job.launch(&mut node);
    let report = node.report(run);
    assert!(report.exit.success(), "{report:?}");
    let tail = String::from_utf8(report.tail.unwrap().text).unwrap();
    assert!(
        tail.contains("mutual-tls 210000 spiffe://lab.example/purr/lab/job/"),
        "{tail}"
    );
    assert!(!tail.contains("PRIVATE KEY"));
    clear(&ctl, &node);
}

fn running(ctl: &Ctl, node: &mut Node) -> (Job, u32, String) {
    let job = batch(node, "#!/bin/sh\ntrap '' TERM\nexec sleep 60\n");
    let run = job.launch(node);
    let record = line_of(&ctl.path("active"));
    let fields: Vec<_> = record.split_whitespace().collect();
    let mut pid = 0;
    let shepherd = node.shepherd(run);
    wait_until("application process", || {
        for p in descendants(shepherd) {
            let status = fs::read_to_string(format!("/proc/{p}/status")).unwrap_or_default();
            if status.contains("Uid:\t210000\t") && status.contains("Name:\tsleep") {
                assert!(status.contains("NoNewPrivs:\t1"));
                pid = p;
                return true;
            }
        }
        false
    });
    for ns in ["net", "ipc", "mnt"] {
        let own = fs::read_link(format!("/proc/self/ns/{ns}")).unwrap();
        let theirs = fs::read_link(format!("/proc/{pid}/ns/{ns}")).unwrap();
        assert_ne!(own, theirs);
    }
    let info = Command::new(openssl())
        .args(["x509", "-in", fields[6], "-noout", "-ext", "subjectAltName"])
        .output()
        .unwrap();
    assert!(info.status.success());
    assert!(String::from_utf8_lossy(&info.stdout).contains(fields[1]));
    (job, pid, fields[0].into())
}

fn withdrawal_precedes_exit_and_a_new_attempt_gets_a_fresh_identity() {
    if !in_vm() {
        return;
    }
    let ctl = Ctl::new();
    let mut node = ctl.start("n", setup(&ctl));
    let (mut job, pid, first) = running(&ctl, &mut node);
    let end = |run| CtlMsg::End {
        run,
        cause: EndCause::Cancelled(0),
    };
    node.send(&end(job.run()));
    wait_until("authority withdrawal", || !ctl.path("active").exists());
    assert!(alive(pid), "the process was already gone before withdrawal");
    let link = Command::new("nsenter")
        .arg(format!("--net=/proc/{pid}/ns/net"))
        .args(["ip", "-o", "link", "show", "lo"])
        .output()
        .unwrap();
    assert!(link.status.success());
    assert!(String::from_utf8_lossy(&link.stdout).contains("state DOWN"));
    assert!(
        !ctl.path("runtime")
            .join(format!("lease-{first}/key.pem"))
            .exists()
    );
    purr_sys::process::kill(pid as i32, libc::SIGKILL).unwrap();
    node.report(job.run());
    clear(&ctl, &node);
    job.info.run.attempt += 1;
    job.script = Some("#!/bin/sh\necho $PURR_SPIFFE_ID\n".into());
    let run = job.launch(&mut node);
    let report = node.report(run);
    assert!(report.exit.success(), "{report:?}");
    let next = String::from_utf8(report.tail.unwrap().text).unwrap();
    assert!(
        next.contains("/attempt/1/") && !next.contains(&first),
        "{next}"
    );
    clear(&ctl, &node);
}

fn loss_of_either_daemon_withdraws_the_lease() {
    if !in_vm() {
        return;
    }
    for supervisor in [false, true] {
        let ctl = Ctl::new();
        let mut node = ctl.start("n", setup(&ctl));
        let (job, pid, _) = running(&ctl, &mut node);
        if supervisor {
            purr_sys::process::kill(node.shepherd(job.run()) as i32, libc::SIGKILL).unwrap();
        } else {
            node.stop_daemon(true);
            node.start_daemon();
        }
        node.report(job.run());
        wait_until("workload death", || !alive(pid));
        clear(&ctl, &node);
    }
}

fn an_unavailable_or_untrusted_issuer_never_starts_a_task() {
    if !in_vm() {
        return;
    }
    for host_key in [false, true] {
        let ctl = Ctl::new();
        let s = setup(&ctl);
        if host_key {
            fs::set_permissions(ctl.path("issuer.key"), fs::Permissions::from_mode(0o644)).unwrap();
        } else {
            fs::write(ctl.path("reject"), "").unwrap();
        }
        let mut node = ctl.start("n", s);
        let job = batch(&node, "#!/bin/sh\necho escaped\n");
        let run = job.launch(&mut node);
        let report = node.report(run);
        assert_eq!(report.end, NodeEnd::BadNode, "{report:?}");
        assert!(report.tail.is_none());
        clear(&ctl, &node);
    }
}

fn an_unacknowledged_withdrawal_blocks_the_next_tenant() {
    if !in_vm() {
        return;
    }
    let ctl = Ctl::new();
    let mut node = ctl.start("n", setup(&ctl));
    fs::write(ctl.path("stuck"), "").unwrap();
    let job = batch(&node, "#!/bin/sh\ntrue\n");
    let run = job.launch(&mut node);
    assert!(matches!(node.next(), NodeMsg::Unfit(_)));
    node.report(run);
    assert!(node.dir.join("spool/tenant-intent-v1").exists());
    let mut second = Job::batch(&node, "#!/bin/sh\ntrue\n");
    second.info.partition = "ordinary".into();
    let next = second.launch(&mut node);
    assert_eq!(node.report(next).end, NodeEnd::BadNode);
    node.stop_daemon(false);
    fs::remove_file(ctl.path("stuck")).unwrap();
    node.start_daemon();
    clear(&ctl, &node);
}

fn absent_policy_is_never_an_unconfined_launch() {
    if !in_vm() {
        return;
    }
    for no_policy in [false, true] {
        let ctl = Ctl::new();
        let mut s = setup(&ctl);
        if no_policy {
            s.params.tenants.clear();
        }
        let mut node = ctl.start("n", s);
        let mut job = batch(&node, "#!/bin/sh\necho escaped\n");
        if !no_policy {
            job.spec().tenant = None;
        }
        let run = job.launch(&mut node);
        assert_eq!(node.report(run).end, NodeEnd::BadJob);
        clear(&ctl, &node);
    }
}

fn a_suspended_task_still_loses_its_identity_at_expiry() {
    if !in_vm() {
        return;
    }
    let ctl = Ctl::new();
    let mut node = ctl.start("n", setup(&ctl));
    let mut job = batch(&node, "#!/bin/sh\nexec sleep 60\n");
    job.info.limit = Span::from_secs(4);
    let run = job.launch(&mut node);
    line_of(&ctl.path("active"));
    node.send(&CtlMsg::Freeze { run, on: true });
    let report = node.report(run);
    assert_eq!(report.end, NodeEnd::TimeLimit, "{report:?}");
    clear(&ctl, &node);
}

fn symlinked_or_damaged_intent_fences_the_node() {
    if !in_vm() {
        return;
    }
    let ctl = Ctl::new();
    let mut node = ctl.start("n", setup(&ctl));
    node.stop_daemon(false);
    let intent = node.dir.join("spool/tenant-intent-v1");
    // Recovery runs before registration. End stdin immediately so even
    // a daemon that incorrectly accepts the record cannot wait for work.
    let refused = |why: &str| {
        let result = Command::new(std::env::current_exe().unwrap())
            .args(["noded", "n"])
            .arg(ctl.path("ctl.sock"))
            .arg(node.dir.join("run"))
            .arg(node.dir.join("spool"))
            .arg("stop")
            .stdin(Stdio::null())
            .output()
            .unwrap();
        let diagnostic = String::from_utf8_lossy(&result.stderr);
        assert_eq!(result.status.code(), Some(1), "{diagnostic}");
        assert!(diagnostic.contains(why), "{diagnostic}");
    };
    let target = ctl.path("fake-intent");
    fs::write(&target, b"not-a-valid-intent").unwrap();
    fs::set_permissions(&target, fs::Permissions::from_mode(0o600)).unwrap();
    std::os::unix::fs::symlink(&target, &intent).unwrap();
    refused(&format!("os error {}", libc::ELOOP));
    assert_eq!(fs::read(&target).unwrap(), b"not-a-valid-intent");
    fs::remove_file(&intent).unwrap();
    fs::write(&intent, b"PRTI01\0\0short").unwrap();
    fs::set_permissions(&intent, fs::Permissions::from_mode(0o600)).unwrap();
    refused("truncated tenant intent checksum");
    assert_eq!(fs::read(&intent).unwrap(), b"PRTI01\0\0short");
    fs::remove_file(&intent).unwrap();
    node.start_daemon();
    let run = batch(&node, "#!/bin/sh\nexit 0\n").launch(&mut node);
    assert_eq!(node.report(run).end, NodeEnd::Ended);
}

fn ib_pkey_sm_provider_enforces_membership_and_generation_fencing() {
    use purr_core::tenant::{
        FabricKind, FabricOp, FabricReply, FabricRequest, PKeyMembership, PKeyValue,
    };
    use purr_node::tenant_fabric::{FabricError, FabricProvider, IbPKeySm};

    let pkey = PKeyValue::parse("0x02a0").unwrap();
    let sm = IbPKeySm::new([pkey]);
    let req = |op, generation, uid, membership| FabricRequest {
        op,
        generation,
        uri: format!("spiffe://lab.example/purr/ib/job/9/attempt/0/node/0/{generation:032x}"),
        uid,
        end: 9_999_999_999,
        fabric: Some("0x02a0".into()),
        kind: Some(FabricKind::InfiniBandPKey { pkey, membership }),
        namespace: (op == FabricOp::Activate).then(|| "/proc/1/ns/net".into()),
        cert_path: format!("/run/purr/lease-{generation:032x}/svid.pem"),
    };

    assert_eq!(
        sm.activate(&req(FabricOp::Activate, 1, 210_000, PKeyMembership::Full))
            .unwrap(),
        FabricReply::Applied { generation: 1 }
    );
    assert_eq!(
        sm.activate(&req(
            FabricOp::Activate,
            2,
            210_001,
            PKeyMembership::Limited
        ))
        .unwrap(),
        FabricReply::Applied { generation: 2 }
    );
    assert_eq!(
        sm.activate(&req(
            FabricOp::Activate,
            3,
            210_002,
            PKeyMembership::Limited
        ))
        .unwrap(),
        FabricReply::Applied { generation: 3 }
    );
    assert!(sm.can_communicate(pkey, 210_000, 210_001).unwrap());
    assert!(!sm.can_communicate(pkey, 210_001, 210_002).unwrap());
    assert_eq!(sm.raw_member_entry(pkey, 210_000).unwrap(), Some(0x82a0));
    assert_eq!(sm.raw_member_entry(pkey, 210_001).unwrap(), Some(0x02a0));

    assert_eq!(
        sm.revoke(&req(FabricOp::Revoke, 1, 210_000, PKeyMembership::Full))
            .unwrap(),
        FabricReply::Revoked { generation: 1 }
    );
    assert_eq!(
        sm.revoke(&req(FabricOp::Revoke, 1, 210_000, PKeyMembership::Full))
            .unwrap(),
        FabricReply::AlreadyRevoked { generation: 1 }
    );
    assert!(matches!(
        sm.activate(&req(FabricOp::Activate, 1, 210_000, PKeyMembership::Full)),
        Err(FabricError::Busy(_))
    ));
    assert_eq!(
        sm.activate(&req(FabricOp::Activate, 4, 210_000, PKeyMembership::Full))
            .unwrap(),
        FabricReply::Applied { generation: 4 }
    );
    assert_eq!(
        sm.revoke(&req(FabricOp::Revoke, 1, 210_000, PKeyMembership::Full))
            .unwrap(),
        FabricReply::StaleIgnored {
            generation: 1,
            current: Some(4),
        }
    );
    assert_eq!(sm.active_generation(210_000).unwrap(), Some(4));
}

fn fabric_error_taxonomy_and_gateway_name_validation() {
    use purr_core::tenant::FabricReply;
    use purr_node::tenant_fabric::{FabricError, run, run_reply};

    assert!(matches!(
        FabricError::Busy("taken".into()).to_reply(),
        FabricReply::Busy { .. }
    ));
    assert!(matches!(
        FabricError::PartialActivation("halfway".into()).to_reply(),
        FabricReply::PartialActivation { .. }
    ));
    assert!(matches!(
        FabricError::UnsupportedPolicy("unknown".into()).to_reply(),
        FabricReply::UnsupportedPolicy { .. }
    ));
    assert!(matches!(
        FabricError::Transport("timeout".into()).to_reply(),
        FabricReply::TransportError { .. }
    ));

    let tok = "a".repeat(32);
    for bad in ["gw_alpha", "gw.alpha", "-alpha", "alpha-", &"x".repeat(64)] {
        let args: Vec<String> = [
            "--runtime",
            "/run/alpha",
            "--gateway",
            bad,
            "--uids",
            "210000:1",
            "--network",
            "10.179.0.0",
            "--tcp",
            "8443",
            "--identity",
            "lab.test/alpha",
            "revoke",
            &tok,
            &format!("spiffe://lab.test/purr/alpha/job/1/attempt/0/node/0/{tok}"),
            "210000",
            "9999999999",
            bad,
            "-",
            &format!("/run/alpha/lease-{tok}/svid.pem"),
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        assert!(matches!(
            run_reply(&args),
            Err(FabricError::InvalidRequest(_))
        ));
        assert!(run(&args).is_err());
    }
}

const REVOKER: &str = r#"#!/bin/sh
set -eu
dir="$(dirname "$0")"
op="$1"
token="$2"
case "$op" in
 poll)
    if test -f "$dir/revoker-sleep"; then
        sleep 5
    fi
    if test -f "$dir/revoker-revoke"; then
        printf '{"message":"poll revoked %s"}\n' "$token"
    else
        printf '{"message":"poll active %s"}\n' "$token"
    fi
    ;;
 withdraw)
    echo "$token" >> "$dir/revoker-withdrawn"
    printf '{"message":"withdraw %s"}\n' "$token"
    ;;
 *) exit 9 ;;
esac
"#;

fn setup_with_revoker(ctl: &Ctl, fail_closed: bool) -> Setup {
    use purr_core::tenant::CredentialWithdrawal;

    let mut s = setup(ctl);
    let revoker = ctl.path("revoker");
    fs::write(&revoker, REVOKER).unwrap();
    fs::set_permissions(&revoker, fs::Permissions::from_mode(0o700)).unwrap();
    s.params.tenants[0].withdrawal = Some(CredentialWithdrawal {
        program: revoker.display().to_string(),
        timeout_seconds: 1,
        fail_closed,
    });
    s
}

fn subprocess_revoker_rejects_untrusted_script_and_redacts_debug() {
    use purr_core::tenant::CredentialWithdrawal;
    use purr_node::tenant_fabric::{CredentialRevoker, FabricError, SubprocessCredentialRevoker};

    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("private-revoker-hook");
    fs::write(&script, REVOKER).unwrap();
    // World-writable mode fails trust::check for both root and non-root callers.
    fs::set_permissions(&script, fs::Permissions::from_mode(0o777)).unwrap();
    let cfg = CredentialWithdrawal {
        program: script.display().to_string(),
        timeout_seconds: 1,
        fail_closed: true,
    };
    let revoker = SubprocessCredentialRevoker::from_config(&cfg);
    let dbg = format!("{revoker:?}");
    assert!(!dbg.contains("private-revoker-hook"), "{dbg}");
    assert!(dbg.contains("<redacted>"), "{dbg}");

    let uri =
        "spiffe://lab.example/purr/lab/job/1/attempt/0/node/0/00000000000000000000000000000001";
    assert!(matches!(
        revoker.poll(1, uri, 210_000),
        Err(FabricError::Untrusted(_))
    ));
    assert!(matches!(
        revoker.withdraw(1, uri, 210_000),
        Err(FabricError::Untrusted(_))
    ));
}

fn external_revoker_active_revoked_and_timeout_semantics() {
    if !in_vm() {
        return;
    }

    // Active poll permits completion, mid-job revoke withdraws before exit,
    // and poll timeout fails closed when fail_closed=true.
    let ctl = Ctl::new();
    let mut node = ctl.start("n", setup_with_revoker(&ctl, true));

    let ok_job = batch(&node, "#!/bin/sh\necho active-ok\n");
    let ok_run = ok_job.launch(&mut node);
    let ok_report = node.report(ok_run);
    assert!(ok_report.exit.success(), "{ok_report:?}");
    let ok_tail = String::from_utf8(ok_report.tail.unwrap().text).unwrap();
    assert!(ok_tail.contains("active-ok"), "{ok_tail}");
    assert!(ctl.path("revoker-withdrawn").exists());
    clear(&ctl, &node);

    let (revoked_job, pid, token) = running(&ctl, &mut node);
    fs::write(ctl.path("revoker-revoke"), "").unwrap();
    wait_until("external revocation withdrawal", || {
        !ctl.path("active").exists()
    });
    assert!(alive(pid), "workload exited before external withdrawal");
    purr_sys::process::kill(pid as i32, libc::SIGKILL).unwrap();
    let revoked_report = node.report(revoked_job.run());
    assert_eq!(revoked_report.end, NodeEnd::TimeLimit, "{revoked_report:?}");
    let withdrawn = fs::read_to_string(ctl.path("revoker-withdrawn")).unwrap();
    assert!(withdrawn.lines().any(|l| l == token), "{withdrawn}");
    clear(&ctl, &node);

    fs::remove_file(ctl.path("revoker-revoke")).unwrap();
    fs::write(ctl.path("revoker-sleep"), "").unwrap();
    let fc_job = batch(&node, "#!/bin/sh\necho should-not-run\n");
    let fc_run = fc_job.launch(&mut node);
    let fc_report = node.report(fc_run);
    assert_eq!(fc_report.end, NodeEnd::BadNode, "{fc_report:?}");
    assert!(fc_report.tail.is_none());
    clear(&ctl, &node);

    // Timeout fails open when fail_closed=false, while an explicit revoke still fails closed.
    let open_ctl = Ctl::new();
    let mut open_node = open_ctl.start("n", setup_with_revoker(&open_ctl, false));
    fs::write(open_ctl.path("revoker-sleep"), "").unwrap();
    let open_job = batch(&open_node, "#!/bin/sh\necho fail-open-ok\n");
    let open_run = open_job.launch(&mut open_node);
    let open_report = open_node.report(open_run);
    assert!(open_report.exit.success(), "{open_report:?}");
    let open_tail = String::from_utf8(open_report.tail.unwrap().text).unwrap();
    assert!(open_tail.contains("fail-open-ok"), "{open_tail}");
    assert!(open_ctl.path("revoker-withdrawn").exists());
    clear(&open_ctl, &open_node);

    fs::remove_file(open_ctl.path("revoker-sleep")).unwrap();
    let (open_revoked_job, open_pid, open_token) = running(&open_ctl, &mut open_node);
    fs::write(open_ctl.path("revoker-revoke"), "").unwrap();
    wait_until("fail-open explicit revocation withdrawal", || {
        !open_ctl.path("active").exists()
    });
    assert!(
        alive(open_pid),
        "workload exited before explicit withdrawal"
    );
    purr_sys::process::kill(open_pid as i32, libc::SIGKILL).unwrap();
    let open_revoked_report = open_node.report(open_revoked_job.run());
    assert_eq!(
        open_revoked_report.end,
        NodeEnd::TimeLimit,
        "{open_revoked_report:?}"
    );
    let open_withdrawn = fs::read_to_string(open_ctl.path("revoker-withdrawn")).unwrap();
    assert!(
        open_withdrawn.lines().any(|l| l == open_token),
        "{open_withdrawn}"
    );
    clear(&open_ctl, &open_node);
}
