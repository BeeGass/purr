//! Stage-1 live Rust conformance tests against the Lean 4 proofs and TLA+ invariants
//! for LZ4 compression, K-ary broadcast trees, TLS 1.3 mTLS, multiplexed X11 proxy-cookie
//! isolation, HA leader epoch fencing and causal failover, durable Format-7 ecosystem
//! accounting, and atomic heterogeneous `Request::Group` placement.
//!
//! Imports live production symbols directly from `purr_net`, `purr_core`, `purr_cli`, and
//! (on Linux) `purr_ctld`. Zero private helper copies of production logic are used.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, ErrorKind, Read, Write};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::Duration;

use purr_cli::read_route::ctl_failover::{
    new_redirect_tracker, not_leader_hint, select_next_redirect_socket,
};
use purr_cli::read_route::{ReadTarget, ReplicaStatus, select_read_target};
use purr_cli::srun::options::X11Mode;
use purr_cli::srun::x11_forward::{
    FAMILY_LOCAL, MIT_MAGIC_COOKIE_1, X11_COOKIE_LEN, X11ClientMux, X11Cookie, X11Error,
    XauthEntry, encode_xauthority, parse_xauthority, prepare, rewrite_setup_prefix,
};
use purr_core::acct::wckey::{WckeyBook, WckeyError};
use purr_core::cluster::{ClusterConfig, NodeConfig, PartitionConfig};
use purr_core::event::Event;
use purr_core::ids::{ConnId, JobId, NodeIdx};
use purr_core::job::JobState;
use purr_core::machine::burst_buffer::{BbError, BbPhase};
use purr_core::machine::ecosystem::{
    DEFAULT_BB_POOL_GIB, DEFAULT_BB_POOL_NAME, EcosystemConfig, EcosystemCoordinator,
    EcosystemError, EcosystemEvent, parse_bb_directives,
};
use purr_core::machine::{Caller, Core, Effect, Input};
use purr_core::msg::{
    ApiError, ErrorCode, Hardware, JobSel, NodeHello, Reply, Request, SignalScope,
};
use purr_core::spec::{Cred, JobKind, JobSpec, MemReq, Resources};
use purr_core::state::State;
use purr_core::step::{ToStep, X11Target};
use purr_core::time::{Span, Time};
use purr_net::bcast_tree::{BcastTreePlan, DEFAULT_TREEWIDTH, Treewidth};
use purr_net::lz4::{Lz4Error, compress_block, decompress_block};
use purr_net::tls13::{
    CipherSuite, Tls13ClientConfig, Tls13ClientStream, Tls13ServerConfig, Tls13Stream, TlsError,
};

type TestResult = Result<(), Box<dyn std::error::Error>>;

/// Deterministic SplitMix64 PRNG for reproducible conformance fuzzing.
fn splitmix64(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

fn random_bytes(seed: &mut u64, len: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(len.min(1 << 20));
    while out.len() < len {
        let word = splitmix64(seed).to_le_bytes();
        let take = (len - out.len()).min(word.len());
        out.extend_from_slice(&word[..take]);
    }
    out
}

fn synthetic_elf_payload(seed: &mut u64, size: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(size.min(1 << 20));
    out.extend_from_slice(b"\x7fELF\x02\x01\x01\x00\x00\x00\x00\x00\x00\x00\x00\x00");
    let instr = b"\x55\x48\x89\xe5\x48\x83\xec\x10\x90\x90\x90\x90\xc9\xc3\x00\x00";
    while out.len() < size {
        let mode = splitmix64(seed) % 4;
        let remaining = size - out.len();
        if mode == 0 {
            let take = remaining.min(64);
            out.resize(out.len() + take, 0);
        } else if mode == 1 {
            let take = remaining.min(instr.len());
            out.extend_from_slice(&instr[..take]);
        } else {
            let take = remaining.min(32);
            let b = (splitmix64(seed) & 0xff) as u8;
            out.resize(out.len() + take, b);
        }
    }
    out
}

/// Framed envelope mirroring `Purr.Lz4AndTreeBcast.encodeFrame` / `decodeFrame`.
fn encode_wire_envelope(payload: &[u8]) -> (bool, Vec<u8>) {
    let compressed = compress_block(payload);
    if compressed.len() < payload.len() {
        (true, compressed)
    } else {
        (false, payload.to_vec())
    }
}

fn decode_wire_envelope(
    is_compressed: bool,
    wire: &[u8],
    max_out: usize,
) -> Result<Vec<u8>, Lz4Error> {
    if is_compressed {
        decompress_block(wire, max_out)
    } else if wire.len() <= max_out {
        Ok(wire.to_vec())
    } else {
        Err(Lz4Error::OutputTooLarge)
    }
}

#[test]
fn lz4_round_trip_expansion_guard_and_malformed_bounds() {
    // Empty and short exact boundary checks.
    assert_eq!(compress_block(&[]), Vec::<u8>::new());
    assert_eq!(decompress_block(&[], 0), Ok(Vec::new()));

    let mut seed = 0x51A7_E10C_0001_0001_u64;
    let boundary_lens = [1, 2, 3, 4, 5, 11, 12, 13, 15, 16, 19, 255, 270, 512, 4096];
    for &len in &boundary_lens {
        let payload = random_bytes(&mut seed, len);
        let compressed = compress_block(&payload);
        assert_eq!(decompress_block(&compressed, len), Ok(payload.clone()));
        let (used_lz4, wire) = encode_wire_envelope(&payload);
        assert!(wire.len() <= payload.len());
        assert_eq!(decode_wire_envelope(used_lz4, &wire, len), Ok(payload));
    }

    // 256 deterministic randomized payloads across RLE, periodic ELF-like, and PRNG classes.
    for case_idx in 0_u32..256 {
        let payload = match case_idx % 4 {
            0 => {
                // RLE single-byte run spanning nibble and extended-length boundaries.
                let byte = (splitmix64(&mut seed) & 0xff) as u8;
                let len = (splitmix64(&mut seed) as usize) % 8192;
                vec![byte; len]
            }
            1 => {
                // Periodic multi-byte pattern (overlapping offsets).
                let period = 1 + ((splitmix64(&mut seed) as usize) % 31);
                let unit = random_bytes(&mut seed, period);
                let len = 1 + ((splitmix64(&mut seed) as usize) % 4096);
                unit.into_iter().cycle().take(len).collect()
            }
            2 => {
                // Synthetic ELF-like mixed instructions and zero pages.
                let len = 64 + ((splitmix64(&mut seed) as usize) % 16_384);
                synthetic_elf_payload(&mut seed, len)
            }
            _ => {
                // Incompressible PRNG bytes verifying never-expand envelope fallback.
                let len = (splitmix64(&mut seed) as usize) % 4096;
                random_bytes(&mut seed, len)
            }
        };

        let compressed = compress_block(&payload);
        assert_eq!(
            decompress_block(&compressed, payload.len()),
            Ok(payload.clone())
        );

        let (used_lz4, wire) = encode_wire_envelope(&payload);
        assert!(wire.len() <= payload.len());
        assert_eq!(
            decode_wire_envelope(used_lz4, &wire, payload.len()),
            Ok(payload.clone())
        );

        if !payload.is_empty() {
            assert_eq!(
                decompress_block(&compressed, payload.len() - 1),
                Err(Lz4Error::OutputTooLarge)
            );
        }
    }

    // Zero offset, out-of-bounds offset, truncated frames, and decompression-bomb caps.
    assert_eq!(
        decompress_block(&[0x10, b'A', 0x00, 0x00], 64),
        Err(Lz4Error::InvalidOffset)
    );
    assert_eq!(
        decompress_block(&[0x10, b'A', 0x02, 0x00], 64),
        Err(Lz4Error::InvalidOffset)
    );
    assert_eq!(decompress_block(&[0x10], 64), Err(Lz4Error::TruncatedInput));
    assert_eq!(
        decompress_block(&[0x10, b'A', 0x01], 64),
        Err(Lz4Error::TruncatedInput)
    );
    assert_eq!(
        decompress_block(&[0xF0, 0xFF], 64),
        Err(Lz4Error::OutputTooLarge)
    );
    assert_eq!(
        decompress_block(&[0xF0, 0xFF], 1024),
        Err(Lz4Error::TruncatedInput)
    );

    // 256 corrupt random inputs never exceed max_output_len.
    for _ in 0..256 {
        let len = (splitmix64(&mut seed) as usize) % 256;
        let cap = (splitmix64(&mut seed) as usize) % 512;
        let corrupt = random_bytes(&mut seed, len);
        if let Ok(decoded) = decompress_block(&corrupt, cap) {
            assert!(decoded.len() <= cap);
        }
    }
}

/// Exact recurrence `maxNodesAtDepth` matching `Purr.Lz4AndTreeBcast`.
fn max_nodes_at_depth(width: usize, depth: usize) -> u128 {
    let mut cap = 1_u128;
    let k = u128::try_from(width).unwrap_or(0);
    for _ in 0..depth {
        cap = cap.saturating_mul(k).saturating_add(1);
    }
    cap
}

fn node_rank(name: &str) -> Result<usize, String> {
    let digits = name
        .strip_prefix("rank-")
        .ok_or_else(|| format!("unexpected node name {name}"))?;
    digits
        .parse::<usize>()
        .map_err(|err| format!("invalid rank {name}: {err}"))
}

#[test]
fn kary_bcast_tree_exhaustive_partition_and_depth() -> TestResult {
    assert_eq!(DEFAULT_TREEWIDTH, 16);

    let empty = BcastTreePlan::build(&[], 4);
    assert!(empty.is_valid());
    assert_eq!(empty.root, None);
    assert_eq!(empty.node_count(), 0);
    assert_eq!(empty.depth(), 0);

    // Width 0 clamps safely to 1 (degenerate chain).
    let chain_names: Vec<String> = (0..8).map(|i| format!("rank-{i}")).collect();
    let chain = BcastTreePlan::build(&chain_names, 0);
    assert!(chain.is_valid());
    assert_eq!(chain.treewidth, 1);
    assert_eq!(chain.depth(), 7);

    // Flat mode (`--treewidth=off`) uses a single forwarding wave.
    let flat_names: Vec<String> = (0..32).map(|i| format!("rank-{i}")).collect();
    let flat = BcastTreePlan::build_with_mode(&flat_names, Treewidth::Off);
    assert!(flat.is_valid());
    assert_eq!(flat.depth(), 1);
    assert_eq!(flat.waves[0][0].1.len(), 31);

    // Exhaustive sweep over n in 1..=128 and width in 1..=16.
    for n in 1_usize..=128 {
        let nodes: Vec<String> = (0..n).map(|i| format!("rank-{i}")).collect();
        for width in 1_usize..=16 {
            let plan = BcastTreePlan::build(&nodes, width);
            assert!(plan.is_valid(), "invalid plan for n={n} width={width}");
            assert_eq!(plan.node_count(), n);
            assert_eq!(plan.treewidth, width);

            let root = plan.root.as_deref().ok_or("non-empty tree missing root")?;
            assert_eq!(node_rank(root)?, 0);

            let mut visited = BTreeSet::new();
            let mut parent_of: BTreeMap<usize, usize> = BTreeMap::new();
            let mut frontier = BTreeSet::new();
            visited.insert(0_usize);
            frontier.insert(0_usize);

            for wave in &plan.waves {
                let mut next_frontier = BTreeSet::new();
                for (parent, children) in wave {
                    let p_rank = node_rank(parent)?;
                    assert!(
                        frontier.contains(&p_rank),
                        "parent {p_rank} outside prior wave for n={n} width={width}"
                    );
                    assert!(
                        children.len() <= width,
                        "fanout {} > {width} for n={n}",
                        children.len()
                    );
                    for child in children {
                        let c_rank = node_rank(child)?;
                        assert!(p_rank < c_rank, "expected parent {p_rank} < child {c_rank}");
                        assert!(
                            visited.insert(c_rank),
                            "duplicate visit of rank {c_rank} for n={n} width={width}"
                        );
                        assert!(parent_of.insert(c_rank, p_rank).is_none());
                        next_frontier.insert(c_rank);
                    }
                }
                frontier = next_frontier;
            }

            // Complete exact partition of 0..n and acyclicity back to root 0.
            assert_eq!(visited.len(), n);
            for rank in 0..n {
                assert!(visited.contains(&rank));
                let mut cur = rank;
                let mut hops = 0_usize;
                while cur != 0 {
                    let prev = *parent_of.get(&cur).ok_or("non-root missing parent")?;
                    assert!(prev < cur);
                    cur = prev;
                    hops += 1;
                }
                assert!(hops <= plan.depth());
            }

            let wave_targets = plan.wave_targets();
            assert_eq!(wave_targets.len(), plan.depth() + 1);
            let flattened: usize = wave_targets.iter().map(Vec::len).sum();
            assert_eq!(flattened, n);

            let depth = plan.depth();
            assert!(depth <= BcastTreePlan::max_theoretical_depth(n, width));
            assert!(u128::try_from(n)? <= max_nodes_at_depth(width, depth));
            if depth > 0 {
                assert!(u128::try_from(n)? > max_nodes_at_depth(width, depth - 1));
            }
        }
    }
    Ok(())
}

/// In-memory bidirectional pipe supporting deterministic single-byte ciphertext tampering.
struct ChannelPipe {
    rx: mpsc::Receiver<Vec<u8>>,
    tx: mpsc::Sender<Vec<u8>>,
    buf: Vec<u8>,
    pos: usize,
    tamper_next_app_record: Option<Arc<AtomicBool>>,
}

impl ChannelPipe {
    fn pair(tamper_server_to_client: Option<Arc<AtomicBool>>) -> (Self, Self) {
        let (tx_a, rx_b) = mpsc::channel();
        let (tx_b, rx_a) = mpsc::channel();
        (
            Self {
                rx: rx_a,
                tx: tx_a,
                buf: Vec::new(),
                pos: 0,
                tamper_next_app_record: None,
            },
            Self {
                rx: rx_b,
                tx: tx_b,
                buf: Vec::new(),
                pos: 0,
                tamper_next_app_record: tamper_server_to_client,
            },
        )
    }
}

impl Read for ChannelPipe {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        while self.pos >= self.buf.len() {
            match self.rx.recv() {
                Ok(chunk) => {
                    self.buf = chunk;
                    self.pos = 0;
                }
                Err(_) => return Ok(0),
            }
        }
        let take = (self.buf.len() - self.pos).min(out.len());
        out[..take].copy_from_slice(&self.buf[self.pos..self.pos + take]);
        self.pos += take;
        Ok(take)
    }
}

impl Write for ChannelPipe {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let mut payload = data.to_vec();
        if let Some(flag) = &self.tamper_next_app_record
            && flag.swap(false, Ordering::AcqRel)
            && payload.len() > 8
            && payload[0] == 23
        {
            let last = payload.len() - 1;
            payload[last] ^= 0x01;
        }
        self.tx
            .send(payload)
            .map_err(|_| io::Error::new(ErrorKind::BrokenPipe, "channel closed"))?;
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn tls13_mtls_and_record_integrity_conformance() -> TestResult {
    // Cipher suite wire IDs and symmetric key lengths match RFC 8446 §B.4; legacy suites refused.
    assert_eq!(
        CipherSuite::from_wire_id(0x1301),
        Some(CipherSuite::Aes128GcmSha256)
    );
    assert_eq!(CipherSuite::Aes128GcmSha256.wire_id(), 0x1301);
    assert_eq!(CipherSuite::Aes128GcmSha256.key_len(), 16);
    assert_eq!(
        CipherSuite::from_wire_id(0x1302),
        Some(CipherSuite::Aes256GcmSha384)
    );
    assert_eq!(CipherSuite::Aes256GcmSha384.wire_id(), 0x1302);
    assert_eq!(CipherSuite::Aes256GcmSha384.key_len(), 32);
    assert_eq!(
        CipherSuite::from_wire_id(0x1303),
        Some(CipherSuite::Chacha20Poly1305Sha256)
    );
    assert_eq!(CipherSuite::Chacha20Poly1305Sha256.wire_id(), 0x1303);
    assert_eq!(CipherSuite::Chacha20Poly1305Sha256.key_len(), 32);
    for legacy in [0x0000_u16, 0x0035, 0x009c, 0x009d, 0xc02f, 0xc030, 0x00ff] {
        assert_eq!(CipherSuite::from_wire_id(legacy), None);
    }

    let (server_cfg, server_cert_pem, _server_key_pem) =
        Tls13ServerConfig::generate_self_signed(&["localhost", "127.0.0.1"])?;

    // 1. Live TLS 1.3 handshake + multi-record SplitMix64 round-trip + close_notify.
    let mut seed = 0x7151_3000_0000_0001_u64;
    let body = random_bytes(&mut seed, 48 * 1024);
    let server_body = body.clone();
    let sc = server_cfg.clone();
    let client_cfg =
        Tls13ClientConfig::from_ca_pem(server_cert_pem.as_bytes())?.with_server_name("localhost");
    let (client_io, server_io) = ChannelPipe::pair(None);

    let handle = thread::spawn(move || -> Result<(), TlsError> {
        let mut srv = Tls13Stream::accept(server_io, &sc)?;
        assert_eq!(srv.cipher_suite(), CipherSuite::Aes256GcmSha384);
        assert_eq!(srv.alpn(), Some(&b"http/1.1"[..]));
        assert_eq!(srv.server_name(), Some("localhost"));
        let mut tag = [0_u8; 4];
        srv.read_exact(&mut tag)?;
        assert_eq!(&tag, b"PING");
        srv.write_all(&server_body)?;
        srv.flush()?;
        srv.shutdown()?;
        Ok(())
    });

    let mut cli = Tls13ClientStream::connect(client_io, &client_cfg)?;
    assert_eq!(cli.cipher_suite(), CipherSuite::Aes256GcmSha384);
    cli.write_all(b"PING")?;
    cli.flush()?;
    let mut got = Vec::new();
    cli.read_to_end(&mut got)?;
    assert_eq!(got, body);
    handle.join().map_err(|_| "tls server thread failed")??;

    // 2. Wrong server trust anchor rejected with bad_certificate (42).
    let (_rogue_srv, rogue_cert_pem, rogue_key_pem) =
        Tls13ServerConfig::generate_self_signed(&["localhost"])?;
    let wrong_ca_cfg =
        Tls13ClientConfig::from_ca_pem(rogue_cert_pem.as_bytes())?.with_server_name("localhost");
    let (client_io, server_io) = ChannelPipe::pair(None);
    let sc = server_cfg.clone();
    let srv_handle = thread::spawn(move || Tls13Stream::accept(server_io, &sc));
    let cli_res = Tls13ClientStream::connect(client_io, &wrong_ca_cfg);
    assert!(matches!(cli_res, Err(TlsError::Alert(42, _))));
    assert!(srv_handle.join().is_ok());

    // 3. Legacy TLS 1.2-only ClientHello rejected with fatal protocol_version (70) alert.
    let (mut raw_cli, server_io) = ChannelPipe::pair(None);
    let mut ch_body = Vec::new();
    ch_body.extend_from_slice(&[0x03, 0x03]);
    ch_body.extend_from_slice(&[0x22_u8; 32]);
    ch_body.push(0x00);
    ch_body.extend_from_slice(&[0x00, 0x02, 0xc0, 0x2f]);
    ch_body.extend_from_slice(&[0x01, 0x00]);
    let mut hs = vec![1, 0, 0, ch_body.len() as u8];
    hs.extend_from_slice(&ch_body);
    let mut rec = vec![22, 0x03, 0x01, 0x00, hs.len() as u8];
    rec.extend_from_slice(&hs);
    raw_cli.write_all(&rec)?;
    assert!(matches!(
        Tls13Stream::accept(server_io, &server_cfg),
        Err(TlsError::Alert(70, _))
    ));
    let mut alert = [0_u8; 7];
    raw_cli.read_exact(&mut alert)?;
    assert_eq!(alert, [21, 0x03, 0x03, 0x00, 0x02, 2, 70]);

    // 4. Bit-flip tampering inside encrypted application-data record fails closed.
    let flip = Arc::new(AtomicBool::new(false));
    let (client_io, server_io) = ChannelPipe::pair(Some(Arc::clone(&flip)));
    let sc = server_cfg.clone();
    let srv_handle = thread::spawn(move || -> Result<(), io::Error> {
        let mut srv = Tls13Stream::accept(server_io, &sc)
            .map_err(|err| io::Error::new(ErrorKind::InvalidData, err))?;
        let mut req = [0_u8; 4];
        srv.read_exact(&mut req)?;
        flip.store(true, Ordering::Release);
        srv.write_all(b"SECRET_RESPONSE_PAYLOAD")?;
        srv.flush()?;
        Ok(())
    });
    let mut cli = Tls13ClientStream::connect(client_io, &client_cfg)?;
    cli.write_all(b"DATA")?;
    cli.flush()?;
    let mut out = [0_u8; 32];
    assert!(cli.read(&mut out).is_err());
    let _ = srv_handle.join();

    // 5. mTLS enforcement: missing client cert -> certificate_required (116);
    //    untrusted/wrong-EKU client cert -> bad_certificate (42) or unknown_ca (48).
    //    (Note: `generate_self_signed` emits `id-kp-serverAuth` EKU; positive CA-signed
    //    `id-kp-clientAuth` chain verification runs in the in-crate `purr-net` unit suite.)
    let mtls_server_cfg = server_cfg.with_client_ca_pem(server_cert_pem.as_bytes())?;
    let (client_io, server_io) = ChannelPipe::pair(None);
    let sc = mtls_server_cfg.clone();
    let srv_handle = thread::spawn(move || Tls13Stream::accept(server_io, &sc));
    let _ = Tls13ClientStream::connect(client_io, &client_cfg);
    assert!(matches!(
        srv_handle.join(),
        Ok(Err(TlsError::Alert(116, _)))
    ));

    let rogue_mtls_client = Tls13ClientConfig::from_ca_pem(server_cert_pem.as_bytes())?
        .with_server_name("localhost")
        .with_client_identity_pem(rogue_cert_pem.as_bytes(), rogue_key_pem.as_bytes())?;
    let (client_io, server_io) = ChannelPipe::pair(None);
    let srv_handle = thread::spawn(move || Tls13Stream::accept(server_io, &mtls_server_cfg));
    let _ = Tls13ClientStream::connect(client_io, &rogue_mtls_client);
    assert!(matches!(
        srv_handle.join(),
        Ok(Err(TlsError::Alert(42 | 48, _)))
    ));
    Ok(())
}

fn build_x11_setup(byte_order: u8, cookie: &[u8; X11_COOKIE_LEN]) -> Vec<u8> {
    let enc = |val: u16| {
        if byte_order == b'B' {
            val.to_be_bytes()
        } else {
            val.to_le_bytes()
        }
    };
    let name = MIT_MAGIC_COOKIE_1.as_bytes();
    let mut pkt = Vec::with_capacity(48);
    pkt.push(byte_order);
    pkt.push(0);
    pkt.extend_from_slice(&enc(11));
    pkt.extend_from_slice(&enc(0));
    pkt.extend_from_slice(&enc(name.len() as u16));
    pkt.extend_from_slice(&enc(cookie.len() as u16));
    pkt.extend_from_slice(&[0, 0]);
    pkt.extend_from_slice(name);
    pkt.resize(12 + 20, 0);
    pkt.extend_from_slice(cookie);
    pkt
}

#[test]
fn x11_proxy_cookie_isolation_and_teardown_conformance() -> TestResult {
    let real_cookie = [0x5A_u8; X11_COOKIE_LEN];
    let xauth_bytes = encode_xauthority(&[XauthEntry::new(
        FAMILY_LOCAL,
        b"submit01".to_vec(),
        b"10".to_vec(),
        MIT_MAGIC_COOKIE_1.as_bytes().to_vec(),
        real_cookie.to_vec(),
    )])?;

    // Mint 32 sessions confirming proxy cookie != real cookie and Xauthority excludes real bytes.
    for _ in 0..32 {
        let session = prepare(X11Mode::First, ":10.1", &xauth_bytes, Some("submit01"))?;
        let proxy_bytes = *session.proxy_cookie().as_bytes();
        assert_ne!(proxy_bytes, real_cookie);
        let spec = session.step_spec();
        assert_eq!(spec.target, X11Target::First);
        assert_eq!(spec.screen, 1);
        assert_eq!(spec.proxy_cookie, proxy_bytes);

        let remote_xauth = session.proxy_xauth_bytes("compute01")?;
        let decoded = parse_xauthority(&remote_xauth)?;
        assert_eq!(decoded.len(), 1);
        assert_eq!(decoded[0].data(), proxy_bytes.as_slice());
        assert_ne!(decoded[0].data(), real_cookie.as_slice());
    }

    // Setup prefix buffering across every split point + single-bit rejection on cookie bytes.
    let proxy = X11Cookie::from_bytes([0x12_u8; X11_COOKIE_LEN]);
    let real = X11Cookie::from_bytes(real_cookie);
    for order in *b"lB" {
        let mut pkt = build_x11_setup(order, proxy.as_bytes());
        for split in 0..pkt.len() {
            assert_eq!(rewrite_setup_prefix(&pkt[..split], &proxy, &real)?, None);
        }
        pkt.extend_from_slice(b"tail");
        let rewritten = rewrite_setup_prefix(&pkt, &proxy, &real)?.ok_or("expected setup")?;
        assert_eq!(&rewritten[32..48], real.as_bytes());
        assert_eq!(&rewritten[48..52], b"tail");
    }
    for (byte_idx, _) in proxy.as_bytes().iter().enumerate() {
        let mut tampered = *proxy.as_bytes();
        if let Some(byte) = tampered.get_mut(byte_idx) {
            *byte ^= 0x01;
        }
        let bad_pkt = build_x11_setup(b'l', &tampered);
        assert_eq!(
            rewrite_setup_prefix(&bad_pkt, &proxy, &real),
            Err(X11Error::AuthFailed)
        );
    }
    assert!(matches!(
        rewrite_setup_prefix(b"X01234567890", &proxy, &real),
        Err(X11Error::InvalidSetup(_))
    ));

    // Live X11ClientMux state-machine trace against StepX11AndSpankLive.tla.
    let dir = tempfile::tempdir()?;
    let sock_path = dir.path().join("mock-x11.sock");
    let listener = UnixListener::bind(&sock_path)?;
    let accepted = Arc::new(AtomicUsize::new(0));
    let accepted_srv = Arc::clone(&accepted);

    let server = thread::spawn(move || -> Result<Vec<Vec<u8>>, String> {
        let mut seen = Vec::new();
        for _ in 0..2 {
            let (mut stream, _) = listener.accept().map_err(|e| e.to_string())?;
            accepted_srv.fetch_add(1, Ordering::AcqRel);
            stream
                .set_read_timeout(Some(Duration::from_secs(3)))
                .map_err(|e| e.to_string())?;
            let mut buf = vec![0_u8; 48 + 6];
            stream.read_exact(&mut buf).map_err(|e| e.to_string())?;
            let reply = if &buf[48..] == b"CH_ONE" {
                b"RPLONE"
            } else {
                b"RPLTWO"
            };
            stream.write_all(reply).map_err(|e| e.to_string())?;
            stream.flush().map_err(|e| e.to_string())?;
            seen.push(buf);
        }
        Ok(seen)
    });

    let session = prepare(X11Mode::All, ":10.0", &xauth_bytes, Some("submit01"))?;
    let proxy_cookie = *session.proxy_cookie().as_bytes();
    let mut mux = X11ClientMux::new(session, Some(sock_path));

    // Invalid cookie must fail closed WITHOUT connecting to local X11 socket.
    mux.open(0, 1)?;
    assert_eq!(
        mux.from_step_data(0, 1, &build_x11_setup(b'l', &[0xEE_u8; X11_COOKIE_LEN])),
        Some(ToStep::X11Close { channel: 1 })
    );
    assert_eq!(accepted.load(Ordering::Acquire), 0);

    // Two multiplexed channels on link 0 maintain strict payload isolation.
    mux.open(0, 10)?;
    mux.open(0, 11)?;
    let mut p1 = build_x11_setup(b'B', &proxy_cookie);
    p1.extend_from_slice(b"CH_ONE");
    let mut p2 = build_x11_setup(b'l', &proxy_cookie);
    p2.extend_from_slice(b"CH_TWO");
    assert_eq!(mux.from_step_data(0, 10, &p1[..17]), None);
    assert_eq!(mux.from_step_data(0, 10, &p1[17..]), None);
    assert_eq!(mux.from_step_data(0, 11, &p2[..9]), None);
    assert_eq!(mux.from_step_data(0, 11, &p2[9..]), None);

    // Link 1 opens multiple channels; close_link(1) tears down all of link 1 without leaks.
    mux.open(1, 20)?;
    mux.open(1, 21)?;
    mux.close_link(1);
    assert_eq!(
        mux.from_step_data(1, 20, &build_x11_setup(b'l', &proxy_cookie)),
        Some(ToStep::X11Close { channel: 20 })
    );
    assert_eq!(
        mux.from_step_data(1, 21, &build_x11_setup(b'l', &proxy_cookie)),
        Some(ToStep::X11Close { channel: 21 })
    );

    // Link 0 channels both receive strictly their own responses.
    let mut got_10 = Vec::new();
    let mut got_11 = Vec::new();
    for _ in 0..80 {
        for msg in mux.handle_ready(0, 10, true, true) {
            if let ToStep::X11Data { channel, data } = msg {
                assert_eq!(channel, 10);
                got_10.extend_from_slice(&data);
            }
        }
        for msg in mux.handle_ready(0, 11, true, true) {
            if let ToStep::X11Data { channel, data } = msg {
                assert_eq!(channel, 11);
                got_11.extend_from_slice(&data);
            }
        }
        if got_10.len() >= 6 && got_11.len() >= 6 {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(got_10, b"RPLONE");
    assert_eq!(got_11, b"RPLTWO");

    // Step/link exit empties poll_fds cleanly.
    mux.close_link(0);
    assert!(mux.poll_fds(|_| 0).is_empty());

    let seen = server.join().map_err(|_| "mock x11 server failed")??;
    assert_eq!(seen.len(), 2);
    for pkt in &seen {
        assert_eq!(&pkt[32..48], &real_cookie);
    }
    Ok(())
}

#[test]
fn cli_causal_read_barrier_and_redirect_loop_fencing() {
    let replicas = [
        ReplicaStatus {
            endpoint: "rep-stale:6820".to_owned(),
            seq: 9,
        },
        ReplicaStatus {
            endpoint: "rep-fresh:6820".to_owned(),
            seq: 12,
        },
    ];
    // Causal min_seq = 12 picks rep-fresh and skips lagging rep-stale.
    assert_eq!(
        select_read_target("primary:6817", &replicas, 12, 0),
        ReadTarget {
            endpoint: "rep-fresh:6820".to_owned(),
            is_replica: true,
            lag_seq: 0,
        }
    );
    // Barrier ahead of all replicas forces primary fallback (Read-Your-Writes).
    assert_eq!(
        select_read_target("primary:6817", &replicas, 13, 0),
        ReadTarget {
            endpoint: "primary:6817".to_owned(),
            is_replica: false,
            lag_seq: 0,
        }
    );

    // NotLeader hint parsing and bounded redirect-loop rejection.
    let err = ApiError::new(
        ErrorCode::Rejected,
        "not leader at epoch 7; leader is /tmp/ha/b/ctl.sock",
    );
    assert_eq!(
        not_leader_hint(&err),
        Some((7, Some("/tmp/ha/b/ctl.sock".to_owned())))
    );
    let sock_a = PathBuf::from("/tmp/ha/a/ctl.sock");
    let sock_b = PathBuf::from("/tmp/ha/b/ctl.sock");
    let candidates = vec![sock_a.clone(), sock_b.clone()];
    let mut tracker = new_redirect_tracker(&sock_a);
    let mut tried = BTreeSet::new();
    tried.insert(sock_a.clone());

    let hop1 = select_next_redirect_socket(
        &mut tracker,
        &candidates,
        &tried,
        2,
        Some("/tmp/ha/b/ctl.sock"),
    );
    assert_eq!(
        hop1.as_ref().map(|(p, _)| p.as_path()),
        Some(sock_b.as_path())
    );
    tried.insert(sock_b);

    // Loop back to sock_a fails closed.
    assert!(
        select_next_redirect_socket(
            &mut tracker,
            &candidates,
            &tried,
            2,
            Some("/tmp/ha/a/ctl.sock")
        )
        .is_none()
    );

    // Off-list untrusted redirect hint is never followed directly.
    let mut fresh_tracker = new_redirect_tracker(&sock_a);
    let mut only_a = BTreeSet::new();
    only_a.insert(sock_a);
    let fallback = select_next_redirect_socket(
        &mut fresh_tracker,
        &candidates,
        &only_a,
        2,
        Some("/tmp/evil/ctl.sock"),
    );
    assert_eq!(
        fallback.as_ref().map(|(p, _)| p.as_path()),
        Some(Path::new("/tmp/ha/b/ctl.sock"))
    );
}

#[cfg(target_os = "linux")]
#[test]
fn ha_epoch_fencing_and_replicated_store_bridge_conformance() -> TestResult {
    use purr_ctld::ha::daemon_bridge::{FLAG_ATOMIC_SINGLE, FLAG_POSITIONAL};
    use purr_ctld::ha::{
        BridgeError, ElectionState, HaRole, StoreSyncFrame, VoteRequest, apply_store_sync_frame,
        is_replicable_store_file,
    };
    use std::time::Instant;

    let now = Instant::now();
    let lease = Duration::from_secs(5);
    let mut nodes = [
        ElectionState::new("ctl-a", 3, lease),
        ElectionState::new("ctl-b", 3, lease),
        ElectionState::new("witness", 3, lease),
    ];

    // ctl-a wins epoch 1 with witness quorum (2 of 3).
    let req_a = nodes[0].start_election(10);
    let rep_w = nodes[2].handle_vote(&req_a, 5);
    assert!(rep_w.granted);
    assert!(nodes[0].observe_vote(&rep_w, now));
    assert!(nodes[0].holds_lease(now));

    // Lagging candidate ctl-b cannot steal a vote when its log lags behind witness.
    let lagging_req = VoteRequest {
        epoch: 2,
        candidate: "ctl-b".to_owned(),
        last_seq: 4,
    };
    assert!(!nodes[2].handle_vote(&lagging_req, 10).granted);

    // Same-epoch rival denied by witness; stale heartbeat ignored.
    let same_epoch = VoteRequest {
        epoch: 1,
        candidate: "ctl-b".to_owned(),
        last_seq: 20,
    };
    assert!(!nodes[2].handle_vote(&same_epoch, 5).granted);
    assert!(!nodes[0].observe_heartbeat(0, "stale", now));

    // Deterministic SplitMix64 election trace verifying SinglePrimaryPerEpoch.
    let mut seed = 0xD00D_F00D_1234_5678_u64;
    let mut leader_hist: BTreeMap<u64, String> = BTreeMap::new();
    let mut cur_seq = 10_u64;
    let mut clock = now;
    for step in 0..64_u32 {
        clock += Duration::from_millis(50);
        let choice = splitmix64(&mut seed) % 3;
        let idx = (splitmix64(&mut seed) as usize) % 2;
        if choice == 0 {
            cur_seq += 1;
            let req = nodes[idx].start_election(cur_seq);
            let mut granted = 0_usize;
            for v in 0..3 {
                if v == idx {
                    granted += 1;
                } else {
                    let rep = nodes[v].handle_vote(&req, cur_seq.saturating_sub(1));
                    if rep.granted {
                        granted += 1;
                        let _elected = nodes[idx].observe_vote(&rep, clock);
                    }
                }
            }
            if granted >= nodes[idx].quorum() {
                assert_eq!(nodes[idx].role, HaRole::Leader);
            }
        } else if choice == 1 {
            let ep = nodes[idx].epoch;
            let id = nodes[idx].id.clone();
            if nodes[idx].role == HaRole::Leader {
                let peer = 1 - idx;
                let _accepted = nodes[peer].observe_heartbeat(ep, &id, clock);
            }
        } else if step % 8 == 0 {
            let max_ep = nodes.iter().map(|n| n.epoch).max().unwrap_or(0) + 1;
            nodes[idx].step_down(max_ep, None);
        }

        // Invariant: at most one primary per epoch across history and live roles.
        for node in &nodes {
            if node.role == HaRole::Leader
                && let Some(prev) = leader_hist.insert(node.epoch, node.id.clone())
            {
                assert_eq!(
                    prev, node.id,
                    "dual leader detected in epoch {}",
                    node.epoch
                );
            }
        }
    }

    // StoreSyncFrame allow-list and byte-exact replicated WAL bridge round-trip.
    for ok_name in [
        "key",
        "wal-000001.log",
        "snap-000001.bin",
        "history-000001.log",
        "history-000001.idx",
        "nodes-000001.log",
    ] {
        assert!(is_replicable_store_file(ok_name));
    }
    for bad_name in ["lock", "../escape", "/etc/passwd", ".hidden", "wal-abc.log"] {
        assert!(!is_replicable_store_file(bad_name));
    }

    let dir = tempfile::tempdir()?;
    let snap_bytes = random_bytes(&mut seed, 4096);
    let snap_frame = StoreSyncFrame {
        flags: FLAG_ATOMIC_SINGLE,
        file_name: "snap-000001.bin".to_owned(),
        offset: 0,
        file_len: snap_bytes.len() as u64,
        data: snap_bytes.clone(),
    };
    let encoded_snap = snap_frame.encode()?;
    assert_eq!(StoreSyncFrame::decode(&encoded_snap)?, snap_frame);
    assert!(apply_store_sync_frame(dir.path(), &encoded_snap)?);
    assert_eq!(
        std::fs::read(dir.path().join("snap-000001.bin"))?,
        snap_bytes
    );

    let wal_part = random_bytes(&mut seed, 512);
    let wal_frame = StoreSyncFrame {
        flags: FLAG_POSITIONAL,
        file_name: "wal-000001.log".to_owned(),
        offset: 128,
        file_len: 1024,
        data: wal_part.clone(),
    };
    let encoded_wal = wal_frame.encode()?;
    assert!(apply_store_sync_frame(dir.path(), &encoded_wal)?);
    let wal_on_disk = std::fs::read(dir.path().join("wal-000001.log"))?;
    assert_eq!(wal_on_disk.len(), 1024);
    assert_eq!(&wal_on_disk[128..128 + 512], wal_part.as_slice());

    // Malformed flags and non-replicable names fail closed.
    let bad_frame = StoreSyncFrame {
        flags: FLAG_ATOMIC_SINGLE,
        file_name: "lock".to_owned(),
        offset: 0,
        file_len: 1,
        data: vec![1],
    };
    assert!(matches!(
        bad_frame.encode(),
        Err(BridgeError::InvalidFrame(_))
    ));
    assert!(!apply_store_sync_frame(dir.path(), b"NOT_PHSF")?);
    Ok(())
}

fn test_cluster(node_count: u32, cores_per_node: u16, mem_mb: u64) -> ClusterConfig {
    let names: Vec<String> = (0..node_count).map(|i| format!("n{i}")).collect();
    ClusterConfig {
        name: "conformance".to_owned(),
        nodes: names
            .iter()
            .map(|n| NodeConfig::simple(n, cores_per_node, 1, mem_mb))
            .collect(),
        partitions: vec![PartitionConfig::simple("main", names)],
        ..ClusterConfig::default()
    }
}

fn connect_all_nodes(core: &mut Core, count: u32, cores: u16, mem_mb: u64, log: &mut Vec<Event>) {
    for i in 0..count {
        core.handle(
            Time(0),
            Input::Hello {
                conn: ConnId(100 + u64::from(i)),
                hello: Box::new(NodeHello {
                    name: format!("n{i}"),
                    version: String::new(),
                    epoch: [1_u8; 16],
                    hardware: Hardware {
                        sockets: 1,
                        cores_per_socket: cores,
                        threads_per_core: 1,
                        mem_mb,
                        ..Hardware::default()
                    },
                    running: Vec::new(),
                    finished: Vec::new(),
                }),
            },
        );
    }
    core.settle(Time(0));
    let out = core.take();
    assert_eq!(out.fatal, None);
    log.extend(out.events);
}

fn send_request(
    core: &mut Core,
    now_ms: i64,
    conn_id: u64,
    uid: u32,
    request: Request,
    log: &mut Vec<Event>,
) -> Result<Reply, String> {
    let caller = Caller::from(Cred {
        uid,
        gid: uid,
        groups: Vec::new(),
    });
    core.handle(
        Time(now_ms),
        Input::Request {
            conn: ConnId(conn_id),
            caller,
            request,
        },
    );
    core.settle(Time(now_ms));
    let out = core.take();
    if let Some(fatal) = out.fatal {
        return Err(fatal.to_string());
    }
    log.extend(out.events);
    out.effects
        .into_iter()
        .find_map(|eff| match eff {
            Effect::Reply(c, r) if c.0 == conn_id => Some(r),
            _ => None,
        })
        .ok_or_else(|| "controller returned no reply".to_owned())
}

fn batch_spec(name: &str, uid: u32, cpus: u32, mem_mb: u64) -> JobSpec {
    JobSpec {
        kind: JobKind::Batch,
        name: name.to_owned(),
        cred: Cred {
            uid,
            gid: uid,
            groups: Vec::new(),
        },
        partitions: vec!["main".to_owned()],
        limit: Some(Span::from_secs(600)),
        res: Resources {
            ntasks: Some(1),
            cpus_per_task: Some(cpus),
            mem: Some(MemReq::PerNode(mem_mb)),
            ..Resources::default()
        },
        ..JobSpec::default()
    }
}

#[test]
fn ecosystem_accounting_and_wal_replay_conformance() -> TestResult {
    // 1. WCKey registration, CPU-sec billing conservation, and double-accrual rejection.
    let eco_cfg = EcosystemConfig {
        track_wckey: true,
        def_wckey: Some("default-key".to_owned()),
        ..EcosystemConfig::default()
    };
    let mut eco = EcosystemCoordinator::from_config(&eco_cfg, vec!["n0".to_owned()]);
    eco.track_wckey("alice", "proj-a", true)?;
    eco.track_wckey("bob", "proj-a", false)?;
    eco.track_wckey("bob", "proj-b", true)?;
    assert!(matches!(
        eco.admit_job_wckey(JobId(999), "alice", Some("unknown")),
        Err(WckeyError::NotFound(_))
    ));

    let mut seed = 0xEC05_757E_0000_0042_u64;
    let mut expected_total = 0_u128;
    let mut expected_alice = 0_u128;
    let mut expected_bob_a = 0_u128;
    let mut expected_bob_b = 0_u128;
    for idx in 1_u32..=48 {
        let secs = 1 + (u128::from(splitmix64(&mut seed)) % 3600);
        let (user, key) = match idx % 3 {
            0 => ("alice", "proj-a"),
            1 => ("bob", "proj-a"),
            _ => ("bob", "proj-b"),
        };
        eco.admit_job_wckey(JobId(idx), user, Some(key))?;
        assert!(eco.accrue_completed_job(JobId(idx), secs)?.is_some());
        // Duplicate accrual must be a strict no-op.
        assert_eq!(eco.accrue_completed_job(JobId(idx), secs)?, None);
        expected_total += secs;
        match (user, key) {
            ("alice", "proj-a") => expected_alice += secs,
            ("bob", "proj-a") => expected_bob_a += secs,
            _ => expected_bob_b += secs,
        }
    }
    let alice_u = eco.wckeys().usage("alice", "proj-a");
    let bob_a_u = eco.wckeys().usage("bob", "proj-a");
    let bob_b_u = eco.wckeys().usage("bob", "proj-b");
    assert_eq!(alice_u.cpu_secs, expected_alice);
    assert_eq!(bob_a_u.cpu_secs, expected_bob_a);
    assert_eq!(bob_b_u.cpu_secs, expected_bob_b);
    assert_eq!(
        alice_u.cpu_secs + bob_a_u.cpu_secs + bob_b_u.cpu_secs,
        expected_total
    );

    let mut book = WckeyBook::default();
    book.add("carol", "sim", true)?;
    book.charge("carol", "sim", 120)?;
    assert_eq!(book.usage("carol", "sim").jobs, 1);

    // 2. Burst-buffer pool capacity conservation & StageOutFailed unforced teardown fence.
    eco.configure_bb_pool("nvme", 200);
    eco.bb_reserve(JobId(10), "nvme", 120)?;
    assert_eq!(eco.bb_free_gib("nvme"), 80);
    assert!(matches!(
        eco.bb_reserve(JobId(11), "nvme", 90),
        Err(BbError::InsufficientCapacity { .. })
    ));
    assert!(matches!(
        eco.bb_reserve(JobId(10), "nvme", 10),
        Err(BbError::AlreadyReserved(_))
    ));
    eco.bb_begin_stage_in(JobId(10))?;
    eco.bb_finish_stage_in(JobId(10), true)?;
    eco.bb_begin_stage_out(JobId(10))?;
    eco.bb_finish_stage_out(JobId(10), false)?;
    assert!(matches!(
        eco.bb_teardown(JobId(10), false),
        Err(BbError::InvalidPhase {
            phase: BbPhase::StageOutFailed,
            ..
        })
    ));
    assert_eq!(eco.bb_free_gib("nvme"), 80);
    eco.bb_teardown(JobId(10), true)?;
    assert_eq!(eco.bb_free_gib("nvme"), 200);

    // Directive parsing fails closed on empty/zero/NUL/malformed inputs.
    assert!(parse_bb_directives("").is_err());
    assert!(parse_bb_directives("capacity=0G").is_err());
    assert!(parse_bb_directives("capacity=4G\0bad").is_err());
    assert!(parse_bb_directives("bogus").is_err());
    assert_eq!(parse_bb_directives("capacity=8G")?.len(), 1);

    // 3. Live Core Format-7 WAL event replay equivalence across WCKey, BB, and PowerSave.
    let cfg = test_cluster(2, 8, 16_384);
    let initial = State::default();
    let mut core = Core::new(cfg, initial.clone(), Time(0));
    let mut log = Vec::new();
    connect_all_nodes(&mut core, 2, 8, 16_384, &mut log);

    core.apply_ecosystem(EcosystemEvent::ConfigureBbPool {
        plugin_type: Some("burst_buffer/datawarp".to_owned()),
        name: DEFAULT_BB_POOL_NAME.to_owned(),
        total_gib: DEFAULT_BB_POOL_GIB,
    })?;
    core.apply_ecosystem(EcosystemEvent::BbCreatePersistent {
        name: "shared".to_owned(),
        pool: DEFAULT_BB_POOL_NAME.to_owned(),
        gib: 100,
        owner_uid: 1000,
    })?;
    assert!(matches!(
        core.apply_ecosystem(EcosystemEvent::BbReserve {
            job: JobId(1),
            pool: DEFAULT_BB_POOL_NAME.to_owned(),
            gib: DEFAULT_BB_POOL_GIB,
        }),
        Err(EcosystemError::BurstBuffer(
            BbError::InsufficientCapacity { .. }
        ))
    ));
    core.apply_ecosystem(EcosystemEvent::BbReserve {
        job: JobId(1),
        pool: DEFAULT_BB_POOL_NAME.to_owned(),
        gib: 64,
    })?;
    core.apply_ecosystem(EcosystemEvent::BbBeginStageIn { job: JobId(1) })?;
    core.apply_ecosystem(EcosystemEvent::BbFinishStageIn {
        job: JobId(1),
        ok: true,
    })?;
    core.apply_ecosystem(EcosystemEvent::BbBeginStageOut { job: JobId(1) })?;
    core.apply_ecosystem(EcosystemEvent::BbFinishStageOut {
        job: JobId(1),
        ok: false,
    })?;
    assert!(matches!(
        core.apply_ecosystem(EcosystemEvent::BbTeardown {
            job: JobId(1),
            force: false,
        }),
        Err(EcosystemError::BurstBuffer(BbError::InvalidPhase {
            phase: BbPhase::StageOutFailed,
            ..
        }))
    ));
    core.apply_ecosystem(EcosystemEvent::BbTeardown {
        job: JobId(1),
        force: true,
    })?;
    core.apply_ecosystem(EcosystemEvent::BbDestroyPersistent {
        name: "shared".to_owned(),
    })?;
    core.apply_ecosystem(EcosystemEvent::WckeyConfigure {
        track_wckey: true,
        def_wckey: Some("fallback".to_owned()),
    })?;
    core.apply_ecosystem(EcosystemEvent::WckeyRegister {
        user: "alice".to_owned(),
        key: "train".to_owned(),
        make_default: true,
    })?;
    core.apply_ecosystem(EcosystemEvent::WckeyAdmit {
        job: JobId(1),
        user: "alice".to_owned(),
        key: Some("train".to_owned()),
    })?;
    core.apply_ecosystem(EcosystemEvent::WckeyAccrue {
        job: JobId(1),
        cpu_secs: 720,
    })?;
    core.apply_ecosystem(EcosystemEvent::PowerConfigure {
        suspend_time: Some(Span::from_secs(60)),
        resume_timeout: Span::from_secs(30),
        suspend_rate: 2,
        resume_rate: 2,
        suspend_program: Some("/bin/true".to_owned()),
        resume_program: Some("/bin/true".to_owned()),
    })?;
    core.apply_ecosystem(EcosystemEvent::PowerRegisterNode {
        node: NodeIdx(0),
        name: "n0".to_owned(),
        at: Time(0),
    })?;
    core.apply_ecosystem(EcosystemEvent::PowerBeginSuspend {
        node: NodeIdx(0),
        at: Time::from_secs(120),
    })?;
    core.apply_ecosystem(EcosystemEvent::PowerFinishSuspend {
        node: NodeIdx(0),
        ok: true,
    })?;
    core.apply_ecosystem(EcosystemEvent::PowerBeginResume {
        node: NodeIdx(0),
        at: Time::from_secs(180),
    })?;
    core.apply_ecosystem(EcosystemEvent::PowerFinishResume {
        node: NodeIdx(0),
        ok: true,
        at: Time::from_secs(185),
    })?;

    let out = core.take();
    assert_eq!(out.fatal, None);
    log.extend(out.events);

    let mut replayed = initial;
    for ev in &log {
        replayed.apply(ev)?;
    }
    assert_eq!(replayed.applied, core.state().applied);
    assert_eq!(replayed.ecosystem, core.state().ecosystem);
    assert_eq!(
        replayed
            .ecosystem
            .bb_free_gib_with_persistent(DEFAULT_BB_POOL_NAME),
        DEFAULT_BB_POOL_GIB
    );
    let view = replayed.ecosystem.view(Time::from_secs(190));
    assert_eq!(view.wckeys.len(), 1);
    assert_eq!(view.wckeys[0].name, "train");
    assert_eq!(view.wckeys[0].cpu_secs, 720);
    Ok(())
}

#[test]
fn hetjob_group_atomic_placement_and_conservation() -> TestResult {
    const NODE_CORES: u16 = 8;
    const NODE_MEM_MB: u64 = 16_384;

    for comp_count in 2_usize..=8 {
        let node_count = comp_count as u32;
        let cfg = test_cluster(node_count, NODE_CORES, NODE_MEM_MB);
        let initial = State::default();
        let mut core = Core::new(cfg, initial.clone(), Time(0));
        let mut log = Vec::new();
        connect_all_nodes(&mut core, node_count, NODE_CORES, NODE_MEM_MB, &mut log);

        // 1. Oversized group leaves ZERO partial hold and preserves full cluster capacity.
        let mut oversized: Vec<JobSpec> = (0..comp_count)
            .map(|i| batch_spec(&format!("over-{i}"), 1000, u32::from(NODE_CORES), 1024))
            .collect();
        oversized[comp_count - 1].res.cpus_per_task = Some(u32::from(NODE_CORES) + 1);
        let oversized_reply = send_request(
            &mut core,
            1000,
            1,
            1000,
            Request::Group(oversized),
            &mut log,
        )?;
        match oversized_reply {
            Reply::Refused(_) => {}
            Reply::Submitted { job, .. } => {
                for offset in 0..comp_count as u32 {
                    let comp = core
                        .state()
                        .jobs
                        .get(JobId(job.0 + offset))
                        .ok_or("missing oversized component")?;
                    assert_eq!(comp.state, JobState::Pending);
                    assert!(comp.alloc.is_none());
                }
                let _ = send_request(
                    &mut core,
                    1001,
                    1,
                    1000,
                    Request::Cancel {
                        jobs: vec![JobSel::job(job)],
                        signal: None,
                        scope: SignalScope::Steps,
                    },
                    &mut log,
                )?;
            }
            other => return Err(format!("unexpected oversized group reply: {other:?}").into()),
        }

        // 2. Feasible group of `comp_count` components places atomically across disjoint slots.
        let specs: Vec<JobSpec> = (0..comp_count)
            .map(|i| batch_spec(&format!("comp-{i}"), 1000, u32::from(NODE_CORES), 2048))
            .collect();
        let Reply::Submitted { job: first, .. } =
            send_request(&mut core, 2000, 1, 1000, Request::Group(specs), &mut log)?
        else {
            return Err("expected feasible group submission".into());
        };

        let mut cpu_per_node: BTreeMap<NodeIdx, u32> = BTreeMap::new();
        let mut mem_per_node: BTreeMap<NodeIdx, u64> = BTreeMap::new();
        let mut start_time = None;
        for offset in 0..comp_count as u32 {
            let comp = core
                .state()
                .jobs
                .get(JobId(first.0 + offset))
                .ok_or("missing placed component")?;
            assert_eq!(comp.state, JobState::Running);
            let alloc = comp
                .alloc
                .as_ref()
                .ok_or("running component missing alloc")?;
            if let Some(prev_start) = start_time {
                assert_eq!(comp.start, prev_start);
            } else {
                start_time = Some(comp.start);
            }
            for na in &alloc.nodes {
                *cpu_per_node.entry(na.node).or_insert(0) += na.cpus;
                *mem_per_node.entry(na.node).or_insert(0) += na.mem_mb;
            }
        }

        let total_alloc_cpus: u32 = cpu_per_node.values().sum();
        assert_eq!(total_alloc_cpus, node_count * u32::from(NODE_CORES));
        for &used_cpus in cpu_per_node.values() {
            assert!(used_cpus <= u32::from(NODE_CORES));
        }
        for &used_mem in mem_per_node.values() {
            assert!(used_mem <= NODE_MEM_MB);
        }

        // Verify Format-7 WAL replay equivalence on all emitted group events.
        let mut replayed = initial;
        for ev in &log {
            replayed.apply(ev)?;
        }
        assert_eq!(replayed.applied, core.state().applied);
        assert_eq!(replayed.jobs.len(), core.state().jobs.len());
    }
    Ok(())
}
