//! Integration tests for `.Xauthority` round-tripping, rootless per-job Unix-socket X11 proxy
//! cookie rewriting, auth rejection, and deterministic teardown cleanup.

#![cfg(target_os = "linux")]

use std::error::Error;
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::thread;
use std::time::Duration;

use purr_cli::srun::options::{X11Mode, extract_x11};
use purr_cli::srun::x11_forward::{
    DisplaySpec, FAMILY_LOCAL, MIT_MAGIC_COOKIE_1, X11_COOKIE_LEN, XauthEntry, encode_xauthority,
    parse_xauthority, prepare,
};
use purr_node::x11_relay::{RelayCookie, UpstreamTarget, X11Relay, X11RelayConfig};

fn build_x11_setup_packet(byte_order: u8, cookie: &[u8; X11_COOKIE_LEN]) -> Vec<u8> {
    let encode_u16 = |val: u16| {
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
    pkt.extend_from_slice(&encode_u16(11));
    pkt.extend_from_slice(&encode_u16(0));
    pkt.extend_from_slice(&encode_u16(name.len() as u16));
    pkt.extend_from_slice(&encode_u16(cookie.len() as u16));
    pkt.extend_from_slice(&[0, 0]);
    pkt.extend_from_slice(name);
    pkt.resize(12 + 20, 0); // pad 18-byte MIT-MAGIC-COOKIE-1 to 20
    pkt.extend_from_slice(cookie);
    pkt
}

#[test]
fn x11_option_display_and_xauthority_round_trip() -> Result<(), Box<dyn Error>> {
    let args = vec![
        "-n".to_owned(),
        "2".to_owned(),
        "--x11=first".to_owned(),
        "xclock".to_owned(),
        "--x11=last".to_owned(),
    ];
    let (mode, rest) = extract_x11(&args)?;
    assert_eq!(mode, Some(X11Mode::First));
    assert_eq!(rest, vec!["-n", "2", "xclock", "--x11=last"]);

    let (default_mode, rest2) = extract_x11(&["--x11".to_owned(), "xterm".to_owned()])?;
    assert_eq!(default_mode, Some(X11Mode::All));
    assert_eq!(rest2, vec!["xterm"]);

    let unix_disp = DisplaySpec::parse_display(":10.1")?;
    assert_eq!(unix_disp.display, 10);
    assert_eq!(unix_disp.screen, 1);
    assert_eq!(unix_disp.display_string(), ":10.1");
    let unix_explicit = DisplaySpec::parse_display("unix:10.0")?;
    assert_eq!(unix_explicit.display, 10);
    let tcp_disp = DisplaySpec::parse_display("login01:2.0")?;
    assert_eq!(tcp_disp.display_string(), "login01:2.0");

    let real_cookie = [0x7B_u8; X11_COOKIE_LEN];
    let entries = vec![XauthEntry::new(
        FAMILY_LOCAL,
        b"login01".to_vec(),
        b"10".to_vec(),
        MIT_MAGIC_COOKIE_1.as_bytes().to_vec(),
        real_cookie.to_vec(),
    )];
    let encoded = encode_xauthority(&entries)?;
    let decoded = parse_xauthority(&encoded)?;
    assert_eq!(decoded, entries);

    let session = prepare(X11Mode::All, ":10.0", &encoded, Some("login01"))?;
    assert_eq!(session.upstream_cookie().as_bytes(), &real_cookie);
    assert_ne!(session.proxy_cookie().as_bytes(), &real_cookie);
    let redacted = format!("{session:?}");
    assert!(redacted.contains("upstream_cookie: \"[REDACTED]\""));
    assert!(redacted.contains("proxy_cookie: \"[REDACTED]\""));
    assert!(!redacted.contains("123"));

    let job_xauth = session.proxy_xauth_bytes("node01")?;
    let job_entries = parse_xauthority(&job_xauth)?;
    assert_eq!(job_entries.len(), 1);
    assert_eq!(job_entries[0].data(), session.proxy_cookie().as_bytes());
    assert_ne!(job_entries[0].data(), &real_cookie);
    Ok(())
}

#[test]
fn relay_rewrites_proxy_cookie_rejects_bad_cookie_and_cleans_up() -> Result<(), Box<dyn Error>> {
    let dir = tempfile::tempdir()?;
    let upstream_path = dir.path().join("upstream-x11.sock");
    let upstream_listener = UnixListener::bind(&upstream_path)?;

    let real_cookie = [0xA5_u8; X11_COOKIE_LEN];
    let proxy_cookie = [0x5A_u8; X11_COOKIE_LEN];
    let wrong_cookie = [0xFF_u8; X11_COOKIE_LEN];

    let server_handle = thread::spawn(move || -> Result<Vec<u8>, String> {
        let (mut stream, _) = upstream_listener.accept().map_err(|e| e.to_string())?;
        let mut setup = vec![0_u8; 48];
        stream.read_exact(&mut setup).map_err(|e| e.to_string())?;
        // Send a minimal X11 SetupSuccess prefix followed by echo payload.
        let mut ok_reply = vec![1_u8, 0, 11, 0, 0, 0, 0, 0];
        stream.write_all(&ok_reply).map_err(|e| e.to_string())?;
        ok_reply.clear();
        let mut ping = [0_u8; 4];
        stream.read_exact(&mut ping).map_err(|e| e.to_string())?;
        stream.write_all(&ping).map_err(|e| e.to_string())?;
        stream.flush().map_err(|e| e.to_string())?;
        Ok(setup)
    });

    let uid = rustix::process::geteuid().as_raw();
    let relay = X11Relay::start(X11RelayConfig {
        run_dir: dir.path().to_path_buf(),
        job_id: 77,
        owner_uid: uid,
        display: 12,
        hostname: "node01".to_owned(),
        proxy_cookie: RelayCookie::from_bytes(proxy_cookie),
        upstream_cookie: RelayCookie::from_bytes(real_cookie),
        upstream: UpstreamTarget::Unix(upstream_path),
        auth_timeout: Duration::from_secs(3),
    })?;

    let job_dir = relay.job_dir().to_path_buf();
    let sock_path = relay.socket_path().to_path_buf();
    let xauth_path = relay.xauthority_path().to_path_buf();
    assert_eq!(
        std::fs::metadata(&job_dir)?.permissions().mode() & 0o777,
        0o700
    );
    assert_eq!(
        std::fs::metadata(&xauth_path)?.permissions().mode() & 0o777,
        0o600
    );

    // Job Xauthority must contain only the proxy cookie, never the real cookie.
    let disk_xauth = std::fs::read(&xauth_path)?;
    let disk_entries = parse_xauthority(&disk_xauth)?;
    assert_eq!(disk_entries.len(), 1);
    assert_eq!(disk_entries[0].data(), &proxy_cookie);
    assert_ne!(disk_entries[0].data(), &real_cookie);

    // Wrong cookie must be rejected with X11 SetupFailed (leading byte 0) without hitting upstream.
    {
        let mut bad_client = UnixStream::connect(&sock_path)?;
        bad_client.set_read_timeout(Some(Duration::from_secs(3)))?;
        bad_client.write_all(&build_x11_setup_packet(b'l', &wrong_cookie))?;
        bad_client.flush()?;
        let mut reply_head = [0_u8; 8];
        bad_client.read_exact(&mut reply_head)?;
        assert_eq!(reply_head[0], 0);
    }

    // Valid proxy cookie must be rewritten to the real upstream cookie and spliced bidirectionally.
    {
        let mut good_client = UnixStream::connect(&sock_path)?;
        good_client.set_read_timeout(Some(Duration::from_secs(3)))?;
        good_client.write_all(&build_x11_setup_packet(b'B', &proxy_cookie))?;
        good_client.flush()?;
        let mut reply_head = [0_u8; 8];
        good_client.read_exact(&mut reply_head)?;
        assert_eq!(reply_head[0], 1);
        good_client.write_all(b"ping")?;
        good_client.flush()?;
        let mut pong = [0_u8; 4];
        good_client.read_exact(&mut pong)?;
        assert_eq!(&pong, b"ping");
    }

    let seen_setup = server_handle
        .join()
        .map_err(|_| "mock X11 server thread panicked")??;
    assert_eq!(seen_setup[0], b'B');
    assert_eq!(&seen_setup[32..48], &real_cookie);
    assert_eq!(relay.accepted_connections(), 1);
    assert_eq!(relay.rejected_auth(), 1);
    assert_eq!(relay.rejected_peers(), 0);

    relay.teardown()?;
    assert!(!sock_path.exists());
    assert!(!xauth_path.exists());
    assert!(!job_dir.exists());
    Ok(())
}
