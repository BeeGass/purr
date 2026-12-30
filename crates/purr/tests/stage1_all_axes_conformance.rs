//! Live Stage-1 conformance suite checking production Rust implementations against the
//! Lean 4 theorems (`ColumnarQueueOpt.lean`, `NocowGroupCommit.lean`, `Tls13AndIsolation.lean`)
//! and TLA+ state-machine invariants (`NocowGroupCommit.tla`, `LiveHaCluster.tla`,
//! `TlsSpankX11.tla`) across every new axis (`T12`–`T15`).

#![cfg(target_os = "linux")]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use std::collections::BTreeSet;
use std::fs::File;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::path::Path;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use common::{Site, hostname, until};
use purr_cli::read_route::HaClientPool;
use purr_cli::srun::options::X11Mode;
use purr_cli::srun::x11_forward::{
    FAMILY_LOCAL, MIT_MAGIC_COOKIE_1, X11_COOKIE_LEN, XauthEntry, encode_xauthority,
    parse_xauthority, prepare,
};
use purr_core::job::Hold;
use purr_core::msg::PROTOCOL;
use purr_core::queue_view::{
    EMPTY_STR, FLAG_CONTIGUOUS, FLAG_ENDING, FLAG_EXCLUSIVE, FLAG_HAS_ALLOC, FLAG_HAS_ARRAY,
    FLAG_PRIORITY_FIXED, QueueFilter, QueueRow, StringInterner,
};
use purr_core::spec::JobKind;
use purr_core::view::{Answer, JobFilter, Query};
use purr_ctld::ha::{HaNodeConfig, HaReplicaNode, PeerEndpoint, service::HaPromotionPolicy};
use purr_net::tls13::{Tls13ClientConfig, Tls13ClientStream, Tls13ServerConfig, Tls13Stream};
use purr_net::{ClientMsg, Conn, Hello, Role, ServerMsg};
use purr_node::LeaderFence;
use purr_node::x11_relay::{RelayCookie, UpstreamTarget, X11Relay, X11RelayConfig};
use purr_plugin::spank_bridge::{
    SpankContext, SpankError, SpankPhase, SpankRunnerConfig, SpankStack,
};
use purr_sys::nocow::{has_nocow, set_nocow_dir};
use rustix::process::Signal;

fn check_columnar_queue_invariants() {
    // 1. Lean `ColumnarQueueOpt`: StringInterner bijection & cardinality bound.
    let samples = [
        "",
        "train-gpt",
        "ml-research",
        "normal",
        "train-gpt",
        "",
        "debug",
        "ml-research",
        "node001",
    ];
    let mut interner = StringInterner::new();
    let handles: Vec<u32> = samples.iter().map(|s| interner.intern(s)).collect();
    let pool = interner.finish();

    let distinct_non_empty: BTreeSet<&str> =
        samples.iter().copied().filter(|s| !s.is_empty()).collect();
    assert_eq!(pool.len(), distinct_non_empty.len());
    for (sample, handle) in samples.iter().zip(handles.iter().copied()) {
        if sample.is_empty() {
            assert_eq!(handle, EMPTY_STR);
            assert_eq!(pool.get_opt(handle), None);
        } else {
            assert_ne!(handle, EMPTY_STR);
            assert_eq!(pool.get(handle), *sample);
            assert_eq!(pool.get_opt(handle), Some(*sample));
        }
    }

    // 2. Lean `ColumnarQueueOpt`: Exhaustive `pack_flags` bijection across all 6-bit base masks,
    // 4 Hold variants, 3 requeue variants, and 3 JobKind variants (64 * 4 * 3 * 3 = 2,304 states).
    let base_flags = [
        FLAG_ENDING,
        FLAG_PRIORITY_FIXED,
        FLAG_CONTIGUOUS,
        FLAG_EXCLUSIVE,
        FLAG_HAS_ARRAY,
        FLAG_HAS_ALLOC,
    ];
    let holds = [
        None,
        Some(Hold::User),
        Some(Hold::Admin),
        Some(Hold::SpecialExit),
    ];
    let requeues = [None, Some(false), Some(true)];
    let kinds = [JobKind::Batch, JobKind::Run, JobKind::Alloc];
    let mut seen_packed = BTreeSet::new();
    for mask_idx in 0_u16..64 {
        let mut base = 0_u16;
        for (bit_pos, flag) in base_flags.iter().copied().enumerate() {
            if (mask_idx & (1 << bit_pos)) != 0 {
                base |= flag;
            }
        }
        for hold in holds {
            for requeue in requeues {
                for kind in kinds {
                    let packed = QueueRow::pack_flags(base, hold, requeue, kind);
                    assert!(
                        seen_packed.insert(packed),
                        "pack_flags collision on {packed:#06x}"
                    );
                    let row = QueueRow {
                        flags: packed,
                        ..QueueRow::default()
                    };
                    assert_eq!(row.is_completing(), (base & FLAG_ENDING) != 0);
                    assert_eq!(row.is_priority_fixed(), (base & FLAG_PRIORITY_FIXED) != 0);
                    assert_eq!(row.is_contiguous(), (base & FLAG_CONTIGUOUS) != 0);
                    assert_eq!(row.is_exclusive(), (base & FLAG_EXCLUSIVE) != 0);
                    assert_eq!(row.has_array(), (base & FLAG_HAS_ARRAY) != 0);
                    assert_eq!(row.has_alloc(), (base & FLAG_HAS_ALLOC) != 0);
                    assert_eq!(row.hold(), hold);
                    assert_eq!(row.requeue(), requeue);
                    assert_eq!(row.kind(), kind);
                }
            }
        }
    }
    assert_eq!(seen_packed.len(), 64 * 4 * 3 * 3);

    // 3. Live controller `Query::Queue` vs `Query::Jobs` projection parity.
    let host = hostname();
    let nodes = format!(
        "NodeName={host} CPUs=4 RealMemory=4000\n\
         PartitionName=fast Nodes=ALL MaxTime=INFINITE State=UP"
    );
    let mut site = Site::new(&nodes, &format!("SlurmctldHost={host}\n"));
    site.start("daemon", "a", &[]);
    let j1 = site
        .text(
            "sbatch",
            &[
                "--parsable",
                "-J",
                "alpha",
                "-A",
                "ml",
                "--wrap",
                "sleep 30",
            ],
        )
        .trim()
        .to_owned();
    let j2 = site
        .text(
            "sbatch",
            &[
                "--parsable",
                "-H",
                "-J",
                "beta",
                "-p",
                "fast",
                "-A",
                "ops",
                "--wrap",
                "sleep 30",
            ],
        )
        .trim()
        .to_owned();
    until("job alpha starts or queues and beta is visible", || {
        let out = site.text("squeue", &["-h", "-o", "%i"]);
        (out.lines().any(|l| l.trim() == j1) && out.lines().any(|l| l.trim() == j2)).then_some(())
    });

    let mut conn = Conn::connect(&site.path("a/run/ctl.sock")).unwrap();
    conn.queue(&Hello {
        protocol: PROTOCOL,
        role: Role::Client,
    });

    conn.send(&ClientMsg::Query(Query::Queue(QueueFilter::default())))
        .unwrap();
    let Answer::Queue(qview) = (match conn.recv().unwrap().unwrap() {
        ServerMsg::Answer(ans) => ans,
        other => panic!("unexpected reply: {other:?}"),
    }) else {
        panic!("expected Answer::Queue");
    };
    conn.send(&ClientMsg::Query(Query::Jobs(JobFilter {
        brief: true,
        ..JobFilter::default()
    })))
    .unwrap();
    let Answer::Jobs(jview) = (match conn.recv().unwrap().unwrap() {
        ServerMsg::Answer(ans) => ans,
        other => panic!("unexpected reply: {other:?}"),
    }) else {
        panic!("expected Answer::Jobs");
    };

    assert_eq!(qview.rows.len(), jview.jobs.len());
    for (qrow, job) in qview.rows.iter().zip(jview.jobs.iter()) {
        assert_eq!(qrow.id, job.id);
        assert_eq!(qrow.state, job.state);
        assert_eq!(qrow.uid, job.spec.cred.uid);
        assert_eq!(qview.pool.get(qrow.name), job.spec.name);
        assert_eq!(
            qview.pool.get_opt(qrow.account),
            job.spec.account.as_deref()
        );
    }
}

fn check_nocow_and_crash_durability_invariants() {
    // 1. Lean/TLA+ `NocowGroupCommit`: directory NOCOW flag propagates to newly created WAL files
    // on CoW filesystems (such as `/work` on btrfs) and degrades cleanly elsewhere.
    let work_probe_parent = std::env::current_dir().unwrap();
    let probe_dir = tempfile::tempdir_in(&work_probe_parent).unwrap();
    let nocow_applied = set_nocow_dir(probe_dir.path()).unwrap();
    let child_path = probe_dir.path().join("wal-segment.bin");
    let child = File::create(&child_path).unwrap();
    if nocow_applied {
        assert!(
            has_nocow(&child).unwrap(),
            "child WAL file inside NOCOW directory must inherit FS_NOCOW_FL"
        );
    } else {
        let _ = has_nocow(&child).unwrap();
    }

    // 2. Live controller `kill -9` durability invariant: every acknowledged `sbatch` commit
    // survives `SIGKILL` and recovers monotonically with 0 lost jobs.
    let mut site = Site::one_node("");
    let ctl = site.start("ctld", "a", &[]);
    let mut committed_ids = Vec::new();
    for idx in 0..8 {
        let id_text = site
            .text(
                "sbatch",
                &[
                    "--parsable",
                    "-H",
                    "-J",
                    &format!("wal-job-{idx}"),
                    "--wrap",
                    "true",
                ],
            )
            .trim()
            .to_owned();
        let parsed: u64 = id_text.parse().unwrap();
        if let Some(&prev) = committed_ids.last() {
            assert!(parsed > prev, "JobId allocation must be strictly monotonic");
        }
        committed_ids.push(parsed);
    }

    // Abrupt crash (`SIGKILL`) and immediate restart on the same state directory.
    site.signal(ctl, Signal::KILL);
    let _ = site.reap(ctl);
    site.start("ctld", "a", &[]);

    let listed = site.text("squeue", &["-h", "-o", "%i"]);
    let recovered: BTreeSet<u64> = listed
        .lines()
        .map(|l| l.trim().parse::<u64>().unwrap())
        .collect();
    for id in &committed_ids {
        assert!(
            recovered.contains(id),
            "committed job {id} lost across SIGKILL controller recovery"
        );
    }
    let post_id: u64 = site
        .text(
            "sbatch",
            &["--parsable", "-H", "-J", "post-crash", "--wrap", "true"],
        )
        .trim()
        .parse()
        .unwrap();
    assert!(
        post_id > *committed_ids.last().unwrap(),
        "post-recovery JobId {post_id} must exceed all pre-crash ids"
    );
}

fn check_live_ha_cluster_invariants() {
    // TLA+ `LiveHaCluster`: single leader per epoch, causal min_seq ReadReplica barrier,
    // bounded NotLeader redirect chasing, 0 committed entry loss on failover, and stale-epoch fencing.
    let key = b"stage1-conformance-ha-cluster-01";
    let l1 = TcpListener::bind("127.0.0.1:0").unwrap();
    let l2 = TcpListener::bind("127.0.0.1:0").unwrap();
    let l3 = TcpListener::bind("127.0.0.1:0").unwrap();
    let a1 = l1.local_addr().unwrap().to_string();
    let a2 = l2.local_addr().unwrap().to_string();
    let a3 = l3.local_addr().unwrap().to_string();

    let c1 = HaReplicaNode::start_with_listener(
        HaNodeConfig {
            id: "c1".into(),
            bind_addr: a1.clone(),
            peers: vec![
                PeerEndpoint {
                    id: "c2".into(),
                    addr: a2.clone(),
                },
                PeerEndpoint {
                    id: "c3".into(),
                    addr: a3.clone(),
                },
            ],
            mac_key: key.to_vec(),
            lease_ms: 5_000,
            heartbeat_ms: 80,
            read_wait_ms: 300,
            initial_leader: true,
            promotion_policy: HaPromotionPolicy::FollowerOnly,
            total_voters: 3,
        },
        l1,
    )
    .unwrap();
    let c2 = HaReplicaNode::start_with_listener(
        HaNodeConfig {
            id: "c2".into(),
            bind_addr: a2.clone(),
            peers: vec![
                PeerEndpoint {
                    id: "c1".into(),
                    addr: a1.clone(),
                },
                PeerEndpoint {
                    id: "c3".into(),
                    addr: a3.clone(),
                },
            ],
            mac_key: key.to_vec(),
            lease_ms: 5_000,
            heartbeat_ms: 80,
            read_wait_ms: 300,
            initial_leader: false,
            promotion_policy: HaPromotionPolicy::Manual,
            total_voters: 3,
        },
        l2,
    )
    .unwrap();
    let c3 = HaReplicaNode::start_with_listener(
        HaNodeConfig {
            id: "c3".into(),
            bind_addr: a3.clone(),
            peers: vec![
                PeerEndpoint {
                    id: "c1".into(),
                    addr: a1.clone(),
                },
                PeerEndpoint {
                    id: "c2".into(),
                    addr: a2.clone(),
                },
            ],
            mac_key: key.to_vec(),
            lease_ms: 5_000,
            heartbeat_ms: 80,
            read_wait_ms: 300,
            initial_leader: false,
            promotion_policy: HaPromotionPolicy::FollowerOnly,
            total_voters: 3,
        },
        l3,
    )
    .unwrap();

    // Seed write so replicas learn leader address, then test NotLeader redirect from c3 -> c1.
    let mut seed_pool = HaClientPool::new(vec![a1.clone()], vec![a2.clone(), a3.clone()]).unwrap();
    let r1 = seed_pool.submit_write(b"entry-1").unwrap();
    assert_eq!((r1.epoch, r1.seq), (1, 1));

    let mut client = HaClientPool::new(
        vec![a3.clone(), a2.clone(), a1.clone()],
        vec![a2.clone(), a3],
    )
    .unwrap();
    for seq in 2_u64..=12 {
        let receipt = client
            .submit_write(format!("entry-{seq}").as_bytes())
            .unwrap();
        assert_eq!(receipt.epoch, 1);
        assert_eq!(receipt.seq, seq);
        assert_eq!(receipt.leader_addr, a1);
    }

    // Causal read with min_seq=12 must return applied_seq >= 12 from a standby replica.
    let snap = client.query_read(Some(12)).unwrap();
    assert!(snap.applied_seq >= 12);
    assert!(snap.served_by_replica);
    assert_eq!(snap.entries.len(), 12);

    // Crash Primary c1, promote c2 to epoch 2, verify zero lost commits & epoch fencing.
    let spool = tempfile::tempdir().unwrap();
    let mut fence = LeaderFence::load(spool.path());
    fence.accept(spool.path(), 1).unwrap();

    c1.stop();
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));
    let (promoted, new_epoch, _) = client
        .trigger_promote(&a2, now_ms.saturating_add(10_000))
        .unwrap();
    assert!(promoted);
    assert_eq!(new_epoch, 2);

    let r13 = client.submit_write(b"entry-13").unwrap();
    assert_eq!(
        (r13.epoch, r13.seq, r13.leader_addr.as_str()),
        (2, 13, a2.as_str())
    );
    let post_snap = client.query_read(Some(13)).unwrap();
    assert_eq!(post_snap.entries.len(), 13);
    assert_eq!(post_snap.entries[12].payload, b"entry-13");

    fence.accept(spool.path(), 2).unwrap();
    assert!(fence.accept(spool.path(), 1).is_err());

    c2.stop();
    c3.stop();
}

fn check_tls_spank_and_x11_isolation_invariants() {
    // 1. Lean `Tls13AndIsolation` & TLA+ `TlsSpankX11`:
    // Matching trust anchor completes RFC 8446 TLS 1.3 handshake and exchanges encrypted data;
    // mismatched trust anchor fails closed before any application plaintext is accepted.
    let (server_cfg, cert_pem, _) =
        Tls13ServerConfig::generate_self_signed(&["localhost", "127.0.0.1"]).unwrap();
    let (_, wrong_cert_pem, _) =
        Tls13ServerConfig::generate_self_signed(&["localhost", "127.0.0.1"]).unwrap();
    let server_cfg = Arc::new(server_cfg);

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let srv_cfg_good = Arc::clone(&server_cfg);
    let good_srv = thread::spawn(move || {
        let (tcp, _) = listener.accept().unwrap();
        let mut tls = Tls13Stream::accept(tcp, &srv_cfg_good).unwrap();
        let mut buf = [0_u8; 11];
        tls.read_exact(&mut buf).unwrap();
        assert_eq!(&buf, b"hello-tls13");
        tls.write_all(b"reply-tls13").unwrap();
        tls.flush().unwrap();
        tls.shutdown().unwrap();
    });

    let good_client_cfg = Tls13ClientConfig::from_ca_pem(cert_pem.as_bytes())
        .unwrap()
        .with_server_name("localhost");
    let tcp_client = TcpStream::connect(addr).unwrap();
    let mut tls_client = Tls13ClientStream::connect(tcp_client, &good_client_cfg).unwrap();
    tls_client.write_all(b"hello-tls13").unwrap();
    tls_client.flush().unwrap();
    let mut reply = [0_u8; 11];
    tls_client.read_exact(&mut reply).unwrap();
    assert_eq!(&reply, b"reply-tls13");
    tls_client.shutdown().unwrap();
    good_srv.join().unwrap();

    // Wrong trust anchor must reject handshake.
    let bad_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let bad_addr = bad_listener.local_addr().unwrap();
    let srv_cfg_bad = Arc::clone(&server_cfg);
    let bad_srv = thread::spawn(move || {
        if let Ok((tcp, _)) = bad_listener.accept() {
            let _ = Tls13Stream::accept(tcp, &srv_cfg_bad);
        }
    });
    let wrong_client_cfg = Tls13ClientConfig::from_ca_pem(wrong_cert_pem.as_bytes())
        .unwrap()
        .with_server_name("localhost");
    let bad_tcp = TcpStream::connect(bad_addr).unwrap();
    assert!(
        Tls13ClientStream::connect(bad_tcp, &wrong_client_cfg).is_err(),
        "untrusted server certificate must fail TLS 1.3 handshake"
    );
    bad_srv.join().unwrap();

    // 2. SPANK out-of-process timeout and optional-vs-required fault isolation.
    let spank_dir = tempfile::tempdir().unwrap();
    let write_hook = |dir: &Path, name: &str, body: &str| {
        let p = dir.join(name);
        std::fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        p
    };
    let opt_fail = write_hook(spank_dir.path(), "opt_fail.sh", "exit 7");
    let ok_hook = write_hook(
        spank_dir.path(),
        "ok_hook.sh",
        "echo 'ENV SPANK_SURVIVED=1'",
    );
    let hung_hook = write_hook(spank_dir.path(), "hung_hook.sh", "sleep 10");

    let opt_stack = SpankStack::parse_str(
        &format!(
            "optional {}\nrequired {}\n",
            opt_fail.display(),
            ok_hook.display()
        ),
        Some(spank_dir.path()),
    )
    .unwrap();
    let ctx = SpankContext::new(SpankPhase::JobProlog, 101, 0, 1000, 1000);
    let report = opt_stack
        .run_phase(&ctx, &SpankRunnerConfig::default())
        .unwrap();
    assert_eq!(
        report.env.get("SPANK_SURVIVED").map(String::as_str),
        Some("1")
    );

    let hung_stack = SpankStack::parse_str(
        &format!("required {}\n", hung_hook.display()),
        Some(spank_dir.path()),
    )
    .unwrap();
    let fast_timeout = SpankRunnerConfig {
        timeout: Duration::from_millis(80),
        ..SpankRunnerConfig::default()
    };
    assert!(matches!(
        hung_stack.run_phase(&ctx, &fast_timeout),
        Err(SpankError::Timeout { .. })
    ));

    // 3. X11 proxy-cookie isolation and teardown cleanup.
    let x11_dir = tempfile::tempdir().unwrap();
    let upstream_sock = x11_dir.path().join("upstream.sock");
    let _upstream = UnixListener::bind(&upstream_sock).unwrap();

    let real_cookie = [0x3C_u8; X11_COOKIE_LEN];
    let raw_xauth = encode_xauthority(&[XauthEntry::new(
        FAMILY_LOCAL,
        b"login".to_vec(),
        b"10".to_vec(),
        MIT_MAGIC_COOKIE_1.as_bytes().to_vec(),
        real_cookie.to_vec(),
    )])
    .unwrap();
    let session = prepare(X11Mode::All, ":10.0", &raw_xauth, Some("login")).unwrap();
    assert_ne!(session.proxy_cookie().as_bytes(), &real_cookie);

    let uid = rustix::process::geteuid().as_raw();
    let relay = X11Relay::start(X11RelayConfig {
        run_dir: x11_dir.path().to_path_buf(),
        job_id: 901,
        owner_uid: uid,
        display: 14,
        hostname: "compute01".to_owned(),
        proxy_cookie: RelayCookie::from_bytes(*session.proxy_cookie().as_bytes()),
        upstream_cookie: RelayCookie::from_bytes(real_cookie),
        upstream: UpstreamTarget::Unix(upstream_sock),
        auth_timeout: Duration::from_secs(2),
    })
    .unwrap();

    let xauth_on_disk = std::fs::read(relay.xauthority_path()).unwrap();
    let entries_on_disk = parse_xauthority(&xauth_on_disk).unwrap();
    assert_eq!(entries_on_disk.len(), 1);
    assert_eq!(entries_on_disk[0].data(), session.proxy_cookie().as_bytes());
    assert_ne!(entries_on_disk[0].data(), &real_cookie);

    let sock_path = relay.socket_path().to_path_buf();
    let job_dir = relay.job_dir().to_path_buf();
    relay.teardown().unwrap();
    assert!(!sock_path.exists());
    assert!(!job_dir.exists());
}

#[test]
fn stage1_all_axes_conformance_passed() {
    check_columnar_queue_invariants();
    check_nocow_and_crash_durability_invariants();
    check_live_ha_cluster_invariants();
    check_tls_spank_and_x11_isolation_invariants();
}
