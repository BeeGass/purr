//! End-to-end RFC 8446 TLS 1.3 integration tests for `slurmrestd` (`purr rest`) against a real
//! controller, verifying both the pure-Rust `Tls13ClientStream` and system `curl`.

// Helpers of tests fail their test by panicking, as the tests themselves may.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
#![cfg(target_os = "linux")]

mod common;

use std::fmt::Write as _;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output};

use common::{PATIENCE, Site, free_port, until};
use purr_net::json::{self, Value};
use purr_net::tls13::{Tls13ClientConfig, Tls13ClientStream, Tls13ServerConfig};

/// A one-node cluster with `auth/jwt` and `slurmrestd` serving HTTPS TLS 1.3.
struct TlsServed {
    site: Site,
    server: Child,
    socket: PathBuf,
    port: u16,
    cert_path: PathBuf,
    cert_pem: String,
    other_cert_path: PathBuf,
    other_cert_pem: String,
}

impl Drop for TlsServed {
    fn drop(&mut self) {
        let _ = self.server.kill();
        let _ = self.server.wait();
    }
}

fn write_file_mode(path: &Path, contents: &[u8], mode: u32) {
    let mut file = std::fs::File::options()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(path)
        .unwrap();
    file.write_all(contents).unwrap();
}

fn request_bytes(method: &str, path: &str, fields: &[(&str, &str)]) -> String {
    let mut out = format!("{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\n");
    for (name, value) in fields {
        let _ = write!(out, "{name}: {value}\r\n");
    }
    out.push_str("Connection: close\r\n\r\n");
    out
}

fn alive(socket: &Path) -> bool {
    let Ok(mut stream) = UnixStream::connect(socket) else {
        return false;
    };
    stream.set_read_timeout(Some(PATIENCE)).unwrap();
    let req = request_bytes("GET", "/livez", &[]);
    let mut resp = String::new();
    stream
        .write_all(req.as_bytes())
        .and_then(|()| stream.read_to_string(&mut resp))
        .is_ok()
        && resp.ends_with("LIVE")
}

fn start_tls_server() -> TlsServed {
    let mut site = Site::one_node("");
    let jwt_key = site.path("jwt.key");
    write_file_mode(&jwt_key, &[7; 32], 0o600);
    let conf = std::fs::read_to_string(site.conf()).unwrap();
    let auth = format!(
        "AuthAltTypes=auth/jwt\nAuthAltParameters=jwt_key={}\n",
        jwt_key.display()
    );
    std::fs::write(site.conf(), format!("{auth}{conf}")).unwrap();
    site.start("daemon", "a", &[]);

    let (_, cert_pem, key_pem) =
        Tls13ServerConfig::generate_self_signed(&["localhost", "127.0.0.1"]).unwrap();
    let (_, other_cert_pem, _) =
        Tls13ServerConfig::generate_self_signed(&["localhost", "127.0.0.1"]).unwrap();
    let cert_path = site.path("server.crt");
    let key_path = site.path("server.key");
    let other_cert_path = site.path("other.crt");
    write_file_mode(&cert_path, cert_pem.as_bytes(), 0o644);
    write_file_mode(&key_path, key_pem.as_bytes(), 0o600);
    write_file_mode(&other_cert_path, other_cert_pem.as_bytes(), 0o644);

    let socket = site.path("rest.sock");
    let unix = format!("unix:{}", socket.display());
    let cert_arg = format!("--tls-cert={}", cert_path.display());
    let key_arg = format!("--tls-key={}", key_path.display());

    let (server, port) = until("the TLS REST server listens", || {
        let port = free_port();
        let https = format!("https://127.0.0.1:{port}");
        let mut server = site.spawn_on(
            "a",
            "slurmrestd",
            &[
                cert_arg.as_str(),
                key_arg.as_str(),
                unix.as_str(),
                https.as_str(),
            ],
        );
        let listening = until("the TLS REST server answers or exits", || {
            let ended = server.try_wait().unwrap().is_some();
            (ended || alive(&socket)).then_some(!ended)
        });
        listening.then_some((server, port))
    });

    TlsServed {
        site,
        server,
        socket,
        port,
        cert_path,
        cert_pem,
        other_cert_path,
        other_cert_pem,
    }
}

impl TlsServed {
    fn token(&self) -> String {
        let said = self.site.text("scontrol", &["token"]);
        said.trim().strip_prefix("SLURM_JWT=").unwrap().to_owned()
    }

    fn tcp(&self) -> TcpStream {
        let tcp = TcpStream::connect(("127.0.0.1", self.port)).unwrap();
        tcp.set_read_timeout(Some(PATIENCE)).unwrap();
        tcp.set_write_timeout(Some(PATIENCE)).unwrap();
        tcp
    }

    fn https_get(&self, server_name: &str, path: &str, token: Option<&str>) -> (u16, String) {
        let tcp = self.tcp();
        let client_cfg = Tls13ClientConfig::from_ca_pem(self.cert_pem.as_bytes())
            .unwrap()
            .with_server_name(server_name);
        let mut tls = Tls13ClientStream::connect(tcp, &client_cfg).unwrap();
        assert_eq!(tls.alpn(), Some(&b"http/1.1"[..]));
        let mut headers = Vec::new();
        if let Some(tok) = token {
            headers.push(("X-SLURM-USER-TOKEN", tok));
        }
        let req = request_bytes("GET", path, &headers);
        tls.write_all(req.as_bytes()).unwrap();
        tls.flush().unwrap();

        let mut reader = BufReader::new(tls);
        let mut head = String::new();
        loop {
            let mut line = String::new();
            assert!(
                reader.read_line(&mut line).unwrap() > 0,
                "truncated head: {head}"
            );
            if line == "\r\n" {
                break;
            }
            head.push_str(&line);
        }
        let status = head.split_whitespace().nth(1).unwrap().parse().unwrap();
        let len = head
            .lines()
            .find_map(|l| l.strip_prefix("Content-Length: "))
            .map_or(0, |n| n.parse().unwrap());
        let mut body = vec![0_u8; len];
        reader.read_exact(&mut body).unwrap();
        let body = String::from_utf8(body).unwrap();
        (status, body)
    }
}

fn run_curl(args: &[&str]) -> Output {
    Command::new("curl")
        .arg("--silent")
        .arg("--show-error")
        .arg("--fail")
        .arg("--max-time")
        .arg("10")
        .args(args)
        .output()
        .unwrap()
}

fn at<'v>(value: &'v Value, path: &str) -> &'v Value {
    path.split('.').fold(value, |value, part| {
        let found = match part.parse::<usize>() {
            Ok(index) => value.as_array().and_then(|a| a.get(index)),
            Err(_) => value.get(part),
        };
        found.unwrap_or_else(|| panic!("no {part} of {path} in {value:?}"))
    })
}

#[test]
fn https_tls13_pure_rust_client_serves_v040_through_v044() {
    let served = start_tls_server();
    let token = served.token();

    for (host, path) in [
        ("127.0.0.1", "/slurm/v0.0.40/ping"),
        ("localhost", "/slurm/v0.0.41/ping"),
        ("127.0.0.1", "/slurm/v0.0.42/ping"),
        ("localhost", "/slurm/v0.0.43/ping"),
    ] {
        let (status, body) = served.https_get(host, path, Some(&token));
        assert_eq!(status, 200, "{host} {path}: {body}");
        let doc = json::parse(body.as_bytes()).unwrap();
        assert_eq!(at(&doc, "pings.0.pinged").as_str(), Some("UP"));
    }

    let (status, body) = served.https_get("127.0.0.1", "/slurm/v0.0.44/jobs", Some(&token));
    assert_eq!(status, 200, "{body}");
    let doc = json::parse(body.as_bytes()).unwrap();
    assert!(at(&doc, "jobs").as_array().is_some());

    let (unauth_status, _) = served.https_get("127.0.0.1", "/slurm/v0.0.44/ping", None);
    assert_eq!(unauth_status, 401);

    // Wrong CA cert must fail handshake.
    let bad_ca = Tls13ClientConfig::from_ca_pem(served.other_cert_pem.as_bytes())
        .unwrap()
        .with_server_name("127.0.0.1");
    let tcp = served.tcp();
    assert!(Tls13ClientStream::connect(tcp, &bad_ca).is_err());

    // Mismatched hostname SAN must fail handshake.
    let bad_host = Tls13ClientConfig::from_ca_pem(served.cert_pem.as_bytes())
        .unwrap()
        .with_server_name("wrong.example");
    let tcp = served.tcp();
    assert!(Tls13ClientStream::connect(tcp, &bad_host).is_err());

    assert!(alive(&served.socket));
}

#[test]
fn https_tls13_interoperates_with_curl_and_rejects_tls12_or_wrong_ca() {
    let served = start_tls_server();
    let token = served.token();
    let cert_str = served.cert_path.display().to_string();
    let other_cert_str = served.other_cert_path.display().to_string();
    let auth_header = format!("X-SLURM-USER-TOKEN: {token}");

    for path in ["/slurm/v0.0.40/ping", "/slurm/v0.0.41/ping"] {
        let url = format!("https://127.0.0.1:{}{path}", served.port);
        let out = run_curl(&["--tlsv1.3", "--cacert", &cert_str, "-H", &auth_header, &url]);
        assert!(
            out.status.success(),
            "curl failed for {path}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let doc = json::parse(&out.stdout).unwrap();
        assert_eq!(at(&doc, "pings.0.pinged").as_str(), Some("UP"));
    }

    let jobs_url = format!("https://127.0.0.1:{}/slurm/v0.0.44/jobs", served.port);
    let jobs_out = run_curl(&[
        "--tlsv1.3",
        "--cacert",
        &cert_str,
        "-H",
        &auth_header,
        &jobs_url,
    ]);
    assert!(
        jobs_out.status.success(),
        "curl failed for jobs: {}",
        String::from_utf8_lossy(&jobs_out.stderr)
    );
    let jobs_doc = json::parse(&jobs_out.stdout).unwrap();
    assert!(at(&jobs_doc, "jobs").as_array().is_some());

    // TLS 1.2 max must be rejected by our TLS 1.3-only server.
    let live_url = format!("https://127.0.0.1:{}/livez", served.port);
    let tls12 = run_curl(&["--tls-max", "1.2", "--cacert", &cert_str, &live_url]);
    assert!(!tls12.status.success(), "TLS 1.2 should be rejected");

    // Wrong CA certificate must be rejected by curl.
    let wrong_ca = run_curl(&["--tlsv1.3", "--cacert", &other_cert_str, &live_url]);
    assert!(!wrong_ca.status.success(), "wrong CA should be rejected");
}
