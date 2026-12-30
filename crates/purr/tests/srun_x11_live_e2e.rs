//! Live end-to-end test for `srun --x11` step-protocol tunnel multiplexing across `purr-daemon`,
//! `purr-node` shepherd, and `purr-cli` `srun`.
//!
//! Spawns a mock local X11 Unix socket server with a real 16-byte `MIT-MAGIC-COOKIE-1` in a
//! temporary `.Xauthority`, boots a live cluster, runs the real `purr` (`srun --x11`) binary for
//! both interactive attachment (`X11Attach`) and step launch inside an allocation (`X11Step`),
//! verifies proxy-vs-real cookie separation, wrong-cookie `SetupFailed` rejection, zero spool
//! cookie leakage, and deterministic teardown cleanup.

#![cfg(target_os = "linux")]

mod common;

use std::error::Error;
use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use common::{PURR, Site, until};
use purr_cli::srun::x11_forward::{
    FAMILY_LOCAL, MIT_MAGIC_COOKIE_1, X11_COOKIE_LEN, XauthEntry, encode_xauthority,
    parse_xauthority,
};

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
    pkt.resize(12 + 20, 0);
    pkt.extend_from_slice(cookie);
    pkt
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

fn hex_decode(text: &str) -> Result<Vec<u8>, Box<dyn Error>> {
    if !text.len().is_multiple_of(2) {
        return Err("odd hex length".into());
    }
    let mut out = Vec::with_capacity(text.len() / 2);
    let bytes = text.as_bytes();
    let mut idx = 0_usize;
    while idx < bytes.len() {
        let pair = std::str::from_utf8(&bytes[idx..idx + 2])?;
        out.push(u8::from_str_radix(pair, 16)?);
        idx += 2;
    }
    Ok(out)
}

fn tree_contains_bytes(root: &Path, needle: &[u8]) -> Result<Option<PathBuf>, Box<dyn Error>> {
    let Ok(entries) = fs::read_dir(root) else {
        return Ok(None);
    };
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        let file_type = entry.file_type()?;
        if file_type.is_dir() {
            if let Some(found) = tree_contains_bytes(&path, needle)? {
                return Ok(Some(found));
            }
        } else if file_type.is_file() {
            match fs::read(&path) {
                Ok(contents) => {
                    if contents.windows(needle.len()).any(|w| w == needle) {
                        return Ok(Some(path));
                    }
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => return Err(err.into()),
            }
        }
    }
    Ok(None)
}

struct MockX11Server {
    sock_path: PathBuf,
    shutdown: Arc<AtomicBool>,
    seen: Arc<Mutex<Vec<Vec<u8>>>>,
    thread: Option<JoinHandle<Result<(), String>>>,
}

impl MockX11Server {
    fn start(dir: &Path, real_cookie: [u8; X11_COOKIE_LEN]) -> Result<Self, Box<dyn Error>> {
        let sock_path = dir.join("mock-x11.sock");
        let listener = UnixListener::bind(&sock_path)?;
        listener.set_nonblocking(true)?;
        let shutdown = Arc::new(AtomicBool::new(false));
        let worker_stop = Arc::clone(&shutdown);
        let seen = Arc::new(Mutex::new(Vec::new()));
        let worker_seen = Arc::clone(&seen);
        let thread = thread::spawn(move || -> Result<(), String> {
            while !worker_stop.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        stream.set_nonblocking(false).map_err(|e| e.to_string())?;
                        stream
                            .set_read_timeout(Some(Duration::from_secs(5)))
                            .map_err(|e| e.to_string())?;
                        stream
                            .set_write_timeout(Some(Duration::from_secs(5)))
                            .map_err(|e| e.to_string())?;
                        let mut setup = vec![0_u8; 48];
                        stream.read_exact(&mut setup).map_err(|e| e.to_string())?;
                        let cookie_ok = setup.get(32..48) == Some(real_cookie.as_slice());
                        worker_seen
                            .lock()
                            .map_err(|_| "mock X11 mutex poisoned".to_owned())?
                            .push(setup);
                        if !cookie_ok {
                            stream
                                .write_all(&[
                                    0, 6, 11, 0, 0, 0, 2, 0, b'd', b'e', b'n', b'i', b'e', b'd', 0,
                                    0,
                                ])
                                .map_err(|e| e.to_string())?;
                            stream.flush().map_err(|e| e.to_string())?;
                            continue;
                        }
                        stream
                            .write_all(&[1, 0, 11, 0, 0, 0, 0, 0])
                            .map_err(|e| e.to_string())?;
                        stream.flush().map_err(|e| e.to_string())?;
                        let mut ping = [0_u8; 4];
                        stream.read_exact(&mut ping).map_err(|e| e.to_string())?;
                        if &ping != b"ping" {
                            return Err(format!("unexpected X11 payload: {ping:?}"));
                        }
                        stream.write_all(b"pong").map_err(|e| e.to_string())?;
                        stream.flush().map_err(|e| e.to_string())?;
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(15));
                    }
                    Err(err) => return Err(err.to_string()),
                }
            }
            Ok(())
        });
        Ok(Self {
            sock_path,
            shutdown,
            seen,
            thread: Some(thread),
        })
    }

    fn stop(mut self) -> Result<Vec<Vec<u8>>, Box<dyn Error>> {
        self.shutdown.store(true, Ordering::Release);
        if let Some(handle) = self.thread.take() {
            handle
                .join()
                .map_err(|_| "mock X11 server thread panicked")??;
        }
        let guard = self.seen.lock().map_err(|_| "mock X11 mutex poisoned")?;
        Ok(guard.clone())
    }
}

/// Executed inside the real `srun --x11` task process via `--exact x11_task_helper`.
/// No-op when invoked directly by the standard test harness.
#[test]
fn x11_task_helper() -> Result<(), Box<dyn Error>> {
    if std::env::var_os("PURR_X11_TEST_ACTIVE").is_none() {
        return Ok(());
    }
    if std::env::var_os("PURR_LOCAL_X11_SOCKET").is_some() {
        return Err("submit-host PURR_LOCAL_X11_SOCKET leaked into task".into());
    }
    let display = std::env::var("DISPLAY")?;
    let xauth_path = PathBuf::from(std::env::var("XAUTHORITY")?);
    let sock_path = PathBuf::from(std::env::var("PURR_X11_UNIX_SOCKET")?);
    let report_path = PathBuf::from(std::env::var("PURR_X11_TEST_REPORT")?);

    let rest = display
        .strip_prefix(':')
        .ok_or_else(|| format!("DISPLAY does not start with ':': {display}"))?;
    let (disp_str, screen_str) = rest
        .split_once('.')
        .ok_or_else(|| format!("DISPLAY missing screen suffix: {display}"))?;
    let disp_num: u16 = disp_str.parse()?;
    let screen_num: u16 = screen_str.parse()?;
    if disp_num < 60 || screen_num != 0 {
        return Err(format!("unexpected forwarded DISPLAY {display}").into());
    }
    if sock_path.as_os_str().as_encoded_bytes().len() > 96 {
        return Err(format!("X11 socket path too long: {}", sock_path.display()).into());
    }

    let x11_dir = sock_path
        .parent()
        .ok_or("X11 socket has no parent directory")?
        .to_path_buf();
    assert_eq!(fs::metadata(&x11_dir)?.permissions().mode() & 0o777, 0o700);
    assert_eq!(
        fs::metadata(&sock_path)?.permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(
        fs::metadata(&xauth_path)?.permissions().mode() & 0o777,
        0o600
    );

    let xauth_bytes = fs::read(&xauth_path)?;
    let entries = parse_xauthority(&xauth_bytes)?;
    if entries.len() != 3 {
        return Err(format!("expected 3 Xauthority records, got {}", entries.len()).into());
    }
    let proxy_slice = entries[0].data();
    let proxy_cookie: [u8; X11_COOKIE_LEN] = proxy_slice
        .try_into()
        .map_err(|_| "proxy cookie was not 16 bytes")?;
    for entry in &entries {
        if entry.name != MIT_MAGIC_COOKIE_1.as_bytes() || entry.data() != proxy_cookie {
            return Err("unexpected entry in compute-side Xauthority".into());
        }
    }

    // Wrong cookie must receive X11 SetupFailed (status byte 0) from the shepherd.
    {
        let mut bad = UnixStream::connect(&sock_path)?;
        bad.set_read_timeout(Some(Duration::from_secs(5)))?;
        bad.set_write_timeout(Some(Duration::from_secs(5)))?;
        bad.write_all(&build_x11_setup_packet(b'l', &[0xFF_u8; X11_COOKIE_LEN]))?;
        bad.flush()?;
        let mut head = [0_u8; 8];
        bad.read_exact(&mut head)?;
        assert_eq!(head[0], 0, "wrong cookie must receive SetupFailed");
    }

    // Valid proxy cookie must tunnel through srun to the mock X11 server and back.
    {
        let mut good = UnixStream::connect(&sock_path)?;
        good.set_read_timeout(Some(Duration::from_secs(5)))?;
        good.set_write_timeout(Some(Duration::from_secs(5)))?;
        good.write_all(&build_x11_setup_packet(b'B', &proxy_cookie))?;
        good.flush()?;
        let mut head = [0_u8; 8];
        good.read_exact(&mut head)?;
        assert_eq!(head[0], 1, "valid proxy cookie must receive SetupSuccess");
        good.write_all(b"ping")?;
        good.flush()?;
        let mut pong = [0_u8; 4];
        good.read_exact(&mut pong)?;
        assert_eq!(&pong, b"pong");
    }

    let report = format!(
        "{}\n{}\n{}\n{}\n{}\n",
        x11_dir.display(),
        sock_path.display(),
        xauth_path.display(),
        disp_num,
        hex_encode(&proxy_cookie),
    );
    fs::write(&report_path, report)?;
    Ok(())
}

type TaskX11Report = (PathBuf, PathBuf, PathBuf, u16, Vec<u8>);

fn run_srun_x11_probe(
    site: &Site,
    local_xauth: &Path,
    mock_sock: &Path,
    report_path: &Path,
    extra_args: &[&str],
) -> Result<TaskX11Report, Box<dyn Error>> {
    let link = site.path("a/run/bin/srun");
    let program = if link.exists() {
        link
    } else {
        PathBuf::from(PURR)
    };
    let me = std::env::current_exe()?;
    let me_str = me
        .to_str()
        .ok_or("test binary path is not valid UTF-8")?
        .to_owned();
    let mut cmd = Command::new(&program);
    cmd.env_clear()
        .env(
            "PATH",
            format!("{}:/usr/bin:/bin", site.path("a/run/bin").display()),
        )
        .env("HOME", site.dir.path())
        .env("PURR_RUN_DIR", site.path("a/run"))
        .env("DISPLAY", ":42.0")
        .env("XAUTHORITY", local_xauth)
        .env("PURR_LOCAL_X11_SOCKET", mock_sock)
        .env("PURR_X11_TEST_ACTIVE", "1")
        .env("PURR_X11_TEST_REPORT", report_path)
        .current_dir(site.dir.path())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if program == Path::new(PURR) {
        cmd.arg("srun");
    }
    cmd.args(extra_args).args([
        "-n1",
        &me_str,
        "--exact",
        "x11_task_helper",
        "--test-threads=1",
        "--nocapture",
    ]);
    let child = cmd.spawn()?;
    let output = Site::finished(child, "srun --x11");
    if !output.status.success() {
        return Err(format!(
            "srun --x11 failed ({}):\nstdout: {}\nstderr: {}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
        .into());
    }
    let report = fs::read_to_string(report_path)?;
    let mut lines = report.lines();
    let x11_dir = PathBuf::from(lines.next().ok_or("missing x11_dir")?);
    let sock_path = PathBuf::from(lines.next().ok_or("missing sock_path")?);
    let xauth_path = PathBuf::from(lines.next().ok_or("missing xauth_path")?);
    let disp_num: u16 = lines.next().ok_or("missing disp_num")?.parse()?;
    let proxy_hex = lines.next().ok_or("missing proxy_hex")?;
    let proxy_cookie = hex_decode(proxy_hex)?;
    Ok((x11_dir, sock_path, xauth_path, disp_num, proxy_cookie))
}

#[test]
fn srun_x11_live_e2e_multiplexes_and_cleans_up() -> Result<(), Box<dyn Error>> {
    let mut site = Site::one_node("");
    site.start("daemon", "a", &[]);

    let real_cookie = [0xA7_u8; X11_COOKIE_LEN];
    let local_host = rustix::system::uname()
        .nodename()
        .to_string_lossy()
        .into_owned();
    let local_xauth = site.path("local.Xauthority");
    let xauth_bytes = encode_xauthority(&[XauthEntry::new(
        FAMILY_LOCAL,
        local_host.into_bytes(),
        b"42".to_vec(),
        MIT_MAGIC_COOKIE_1.as_bytes().to_vec(),
        real_cookie.to_vec(),
    )])?;
    fs::write(&local_xauth, xauth_bytes)?;
    fs::set_permissions(&local_xauth, fs::Permissions::from_mode(0o600))?;

    let server = MockX11Server::start(site.dir.path(), real_cookie)?;

    // 1. Interactive job launch (`Knock::X11Attach`).
    let attach_report = site.path("attach.report");
    let (attach_dir, attach_sock, attach_xauth, attach_disp, attach_proxy) = run_srun_x11_probe(
        &site,
        &local_xauth,
        &server.sock_path,
        &attach_report,
        &["--x11"],
    )?;
    assert_ne!(attach_proxy.as_slice(), real_cookie.as_slice());
    assert!(!attach_sock.exists(), "per-step X11 socket must be removed");
    assert!(
        !attach_xauth.exists(),
        "per-step Xauthority must be removed"
    );
    assert!(!attach_dir.exists(), "per-step X11 dir must be removed");
    assert!(
        fs::symlink_metadata(format!("/tmp/.X11-unix/X{attach_disp}")).is_err(),
        "X11 alias symlink must be removed"
    );

    // 2. Step inside an existing allocation (`Knock::X11Step`).
    let job_id = site
        .text("sbatch", &["--parsable", "--wrap", "sleep 30"])
        .trim()
        .to_owned();
    until("allocation is running", || {
        let state = site.text("squeue", &["-h", "-j", &job_id, "-o", "%T"]);
        (state == "RUNNING\n").then_some(())
    });
    let job_flag = format!("--jobid={job_id}");
    let step_report = site.path("step.report");
    let (step_dir, step_sock, step_xauth, step_disp, step_proxy) = run_srun_x11_probe(
        &site,
        &local_xauth,
        &server.sock_path,
        &step_report,
        &[&job_flag, "--x11=first"],
    )?;
    assert_ne!(step_proxy.as_slice(), real_cookie.as_slice());
    assert_ne!(
        step_proxy, attach_proxy,
        "each srun --x11 must mint a fresh proxy cookie"
    );
    assert!(!step_sock.exists(), "step X11 socket must be removed");
    assert!(!step_xauth.exists(), "step Xauthority must be removed");
    assert!(!step_dir.exists(), "step X11 dir must be removed");
    assert!(
        fs::symlink_metadata(format!("/tmp/.X11-unix/X{step_disp}")).is_err(),
        "step X11 alias symlink must be removed"
    );

    // Cancel the sleep allocation before checking spool contents.
    let _ = site.run("scancel", &[&job_id]);
    site.finish(&job_id);

    let leaked = tree_contains_bytes(&site.path("a/spool"), &real_cookie)?;
    assert_eq!(
        leaked, None,
        "real 16-byte X11 cookie must never appear under node spool"
    );

    let seen = server.stop()?;
    assert_eq!(
        seen.len(),
        2,
        "wrong-cookie probes must be rejected before reaching the mock X11 server"
    );
    for setup in &seen {
        assert_eq!(setup[0], b'B');
        assert_eq!(&setup[32..48], &real_cookie);
    }
    Ok(())
}
