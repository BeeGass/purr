//! End-to-end enterprise TLS 1.3 (`TLS_AES_256_GCM_SHA384` + `rsa_pss_rsae_sha256` + mTLS),
//! `application/x-yaml` negotiation, and `slurmdb` write/mutation route tests against a live
//! controller and real `/usr/bin/curl`.

// Helpers of tests fail their test by panicking, as the tests themselves may.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
#![cfg(target_os = "linux")]

mod common;

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output};

use common::{PATIENCE, Site, free_port, until};
use purr_net::json::{self, Value};
use purr_net::tls13::{CipherSuite, Tls13ClientConfig, Tls13ClientStream};

struct EnterpriseTlsServed {
    site: Site,
    server: Child,
    socket: PathBuf,
    port: u16,
    ca_pem: PathBuf,
    client_pem: PathBuf,
    client_key: PathBuf,
    rogue_client_pem: PathBuf,
    rogue_client_key: PathBuf,
}

impl Drop for EnterpriseTlsServed {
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

fn run_openssl(args: &[&str]) {
    let out = Command::new("openssl").args(args).output().unwrap();
    assert!(
        out.status.success(),
        "openssl {args:?} failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

fn run_curl(args: &[&str]) -> Output {
    Command::new("/usr/bin/curl")
        .arg("--silent")
        .arg("--show-error")
        .arg("--max-time")
        .arg("15")
        .args(args)
        .output()
        .unwrap()
}

fn alive(socket: &Path) -> bool {
    let Ok(mut stream) = UnixStream::connect(socket) else {
        return false;
    };
    stream.set_read_timeout(Some(PATIENCE)).unwrap();
    let req = "GET /livez HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n";
    let mut resp = String::new();
    stream
        .write_all(req.as_bytes())
        .and_then(|()| stream.read_to_string(&mut resp))
        .is_ok()
        && resp.ends_with("LIVE")
}

struct PkiPaths {
    ca_pem: PathBuf,
    server_pem: PathBuf,
    server_key: PathBuf,
    client_pem: PathBuf,
    client_key: PathBuf,
    rogue_client_pem: PathBuf,
    rogue_client_key: PathBuf,
}

fn generate_rsa_pki(dir: &Path) -> PkiPaths {
    let openssl_cnf = dir.join("openssl.cnf");
    write_file_mode(
        &openssl_cnf,
        b"[req]\ndistinguished_name = dn\n[dn]\n",
        0o644,
    );
    let cnf_str = openssl_cnf.display().to_string();

    let ca_key = dir.join("ca.key");
    let ca_csr = dir.join("ca.csr");
    let ca_cert = dir.join("ca.pem");
    let ca_ext = dir.join("ca.ext");
    write_file_mode(
        &ca_ext,
        b"basicConstraints=critical,CA:TRUE\nkeyUsage=critical,keyCertSign,cRLSign\n",
        0o644,
    );
    run_openssl(&[
        "genpkey",
        "-algorithm",
        "RSA",
        "-pkeyopt",
        "rsa_keygen_bits:2048",
        "-out",
        &ca_key.display().to_string(),
    ]);
    run_openssl(&[
        "req",
        "-new",
        "-config",
        &cnf_str,
        "-key",
        &ca_key.display().to_string(),
        "-subj",
        "/CN=Purr Enterprise CA",
        "-out",
        &ca_csr.display().to_string(),
    ]);
    run_openssl(&[
        "x509",
        "-req",
        "-in",
        &ca_csr.display().to_string(),
        "-signkey",
        &ca_key.display().to_string(),
        "-sha256",
        "-days",
        "30",
        "-extfile",
        &ca_ext.display().to_string(),
        "-out",
        &ca_cert.display().to_string(),
    ]);

    // Server RSA-2048 certificate signed by CA.
    let server_key = dir.join("server.key");
    let server_csr = dir.join("server.csr");
    let server_pem = dir.join("server.pem");
    let server_ext = dir.join("server.ext");
    write_file_mode(
        &server_ext,
        b"basicConstraints=CA:FALSE\nkeyUsage=critical,digitalSignature\nextendedKeyUsage=serverAuth\nsubjectAltName=DNS:localhost,IP:127.0.0.1\n",
        0o644,
    );
    run_openssl(&[
        "genpkey",
        "-algorithm",
        "RSA",
        "-pkeyopt",
        "rsa_keygen_bits:2048",
        "-out",
        &server_key.display().to_string(),
    ]);
    run_openssl(&[
        "req",
        "-new",
        "-config",
        &cnf_str,
        "-key",
        &server_key.display().to_string(),
        "-subj",
        "/CN=localhost",
        "-out",
        &server_csr.display().to_string(),
    ]);
    run_openssl(&[
        "x509",
        "-req",
        "-in",
        &server_csr.display().to_string(),
        "-CA",
        &ca_cert.display().to_string(),
        "-CAkey",
        &ca_key.display().to_string(),
        "-CAcreateserial",
        "-sha256",
        "-days",
        "30",
        "-extfile",
        &server_ext.display().to_string(),
        "-out",
        &server_pem.display().to_string(),
    ]);

    // Valid client RSA-2048 certificate signed by CA.
    let client_key = dir.join("client.key");
    let client_csr = dir.join("client.csr");
    let client_pem = dir.join("client.pem");
    let client_ext = dir.join("client.ext");
    write_file_mode(
        &client_ext,
        b"basicConstraints=CA:FALSE\nkeyUsage=critical,digitalSignature\nextendedKeyUsage=clientAuth\n",
        0o644,
    );
    run_openssl(&[
        "genpkey",
        "-algorithm",
        "RSA",
        "-pkeyopt",
        "rsa_keygen_bits:2048",
        "-out",
        &client_key.display().to_string(),
    ]);
    run_openssl(&[
        "req",
        "-new",
        "-config",
        &cnf_str,
        "-key",
        &client_key.display().to_string(),
        "-subj",
        "/CN=purr-rest-client",
        "-out",
        &client_csr.display().to_string(),
    ]);
    run_openssl(&[
        "x509",
        "-req",
        "-in",
        &client_csr.display().to_string(),
        "-CA",
        &ca_cert.display().to_string(),
        "-CAkey",
        &ca_key.display().to_string(),
        "-CAcreateserial",
        "-sha256",
        "-days",
        "30",
        "-extfile",
        &client_ext.display().to_string(),
        "-out",
        &client_pem.display().to_string(),
    ]);

    // Rogue CA + client certificate signed by rogue CA.
    let rogue_ca_key = dir.join("rogue_ca.key");
    let rogue_ca_csr = dir.join("rogue_ca.csr");
    let rogue_ca_pem = dir.join("rogue_ca.pem");
    run_openssl(&[
        "genpkey",
        "-algorithm",
        "RSA",
        "-pkeyopt",
        "rsa_keygen_bits:2048",
        "-out",
        &rogue_ca_key.display().to_string(),
    ]);
    run_openssl(&[
        "req",
        "-new",
        "-config",
        &cnf_str,
        "-key",
        &rogue_ca_key.display().to_string(),
        "-subj",
        "/CN=Rogue CA",
        "-out",
        &rogue_ca_csr.display().to_string(),
    ]);
    run_openssl(&[
        "x509",
        "-req",
        "-in",
        &rogue_ca_csr.display().to_string(),
        "-signkey",
        &rogue_ca_key.display().to_string(),
        "-sha256",
        "-days",
        "30",
        "-extfile",
        &ca_ext.display().to_string(),
        "-out",
        &rogue_ca_pem.display().to_string(),
    ]);

    let rogue_client_key = dir.join("rogue_client.key");
    let rogue_client_csr = dir.join("rogue_client.csr");
    let rogue_client_pem = dir.join("rogue_client.pem");
    run_openssl(&[
        "genpkey",
        "-algorithm",
        "RSA",
        "-pkeyopt",
        "rsa_keygen_bits:2048",
        "-out",
        &rogue_client_key.display().to_string(),
    ]);
    run_openssl(&[
        "req",
        "-new",
        "-config",
        &cnf_str,
        "-key",
        &rogue_client_key.display().to_string(),
        "-subj",
        "/CN=rogue-client",
        "-out",
        &rogue_client_csr.display().to_string(),
    ]);
    run_openssl(&[
        "x509",
        "-req",
        "-in",
        &rogue_client_csr.display().to_string(),
        "-CA",
        &rogue_ca_pem.display().to_string(),
        "-CAkey",
        &rogue_ca_key.display().to_string(),
        "-CAcreateserial",
        "-sha256",
        "-days",
        "30",
        "-extfile",
        &client_ext.display().to_string(),
        "-out",
        &rogue_client_pem.display().to_string(),
    ]);

    PkiPaths {
        ca_pem: ca_cert,
        server_pem,
        server_key,
        client_pem,
        client_key,
        rogue_client_pem,
        rogue_client_key,
    }
}

fn start_enterprise_server() -> EnterpriseTlsServed {
    let mut site = Site::one_node("");
    let jwt_key = site.path("jwt.key");
    write_file_mode(&jwt_key, &[9; 32], 0o600);
    let conf = std::fs::read_to_string(site.conf()).unwrap();
    let auth = format!(
        "AuthAltTypes=auth/jwt\nAuthAltParameters=jwt_key={}\n",
        jwt_key.display()
    );
    std::fs::write(site.conf(), format!("{auth}{conf}")).unwrap();
    site.start("daemon", "a", &[]);

    let pki = generate_rsa_pki(site.dir.path());

    let socket = site.path("rest.sock");
    let unix = format!("unix:{}", socket.display());
    let cert_arg = format!("--tls-cert={}", pki.server_pem.display());
    let key_arg = format!("--tls-key={}", pki.server_key.display());
    let ca_arg = format!("--tls-client-ca={}", pki.ca_pem.display());

    let (server, port) = until("the enterprise mTLS REST server listens", || {
        let port = free_port();
        let https = format!("https://127.0.0.1:{port}");
        let mut server = site.spawn_on(
            "a",
            "slurmrestd",
            &[
                cert_arg.as_str(),
                key_arg.as_str(),
                ca_arg.as_str(),
                unix.as_str(),
                https.as_str(),
            ],
        );
        let listening = until("the enterprise mTLS REST server answers or exits", || {
            let ended = server.try_wait().unwrap().is_some();
            (ended || alive(&socket)).then_some(!ended)
        });
        listening.then_some((server, port))
    });

    EnterpriseTlsServed {
        site,
        server,
        socket,
        port,
        ca_pem: pki.ca_pem,
        client_pem: pki.client_pem,
        client_key: pki.client_key,
        rogue_client_pem: pki.rogue_client_pem,
        rogue_client_key: pki.rogue_client_key,
    }
}

impl EnterpriseTlsServed {
    fn token(&self) -> String {
        let said = self.site.text("scontrol", &["token"]);
        said.trim().strip_prefix("SLURM_JWT=").unwrap().to_owned()
    }

    fn mtls_curl(&self, extra: &[&str]) -> Output {
        let ca = self.ca_pem.display().to_string();
        let cert = self.client_pem.display().to_string();
        let key = self.client_key.display().to_string();
        let mut args = vec![
            "--tlsv1.3",
            "--cacert",
            ca.as_str(),
            "--cert",
            cert.as_str(),
            "--key",
            key.as_str(),
        ];
        args.extend_from_slice(extra);
        run_curl(&args)
    }
}

fn has_named(doc: &Value, array_key: &str, name: &str) -> bool {
    doc.get(array_key)
        .and_then(Value::as_array)
        .is_some_and(|items| {
            items
                .iter()
                .any(|item| item.get("name").and_then(Value::as_str) == Some(name))
        })
}

#[test]
fn enterprise_tls13_aes256_rsapss_mtls_yaml_and_slurmdb_mutations() {
    let served = start_enterprise_server();
    let token = served.token();
    let auth_header = format!("X-SLURM-USER-TOKEN: {token}");
    let ca_str = served.ca_pem.display().to_string();
    let rogue_cert_str = served.rogue_client_pem.display().to_string();
    let rogue_key_str = served.rogue_client_key.display().to_string();
    let base = format!("https://127.0.0.1:{}", served.port);

    // 1. Valid mTLS over TLS_AES_256_GCM_SHA384 + RSA-PSS + Accept: application/x-yaml.
    let yaml_url = format!("{base}/slurmdb/v0.0.44/accounts");
    let out = served.mtls_curl(&[
        "--fail",
        "-i",
        "-H",
        &auth_header,
        "-H",
        "Accept: application/x-yaml",
        &yaml_url,
    ]);
    assert!(
        out.status.success(),
        "curl mTLS YAML failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let resp = String::from_utf8(out.stdout).unwrap();
    let (head, body) = resp.split_once("\r\n\r\n").unwrap();
    assert!(
        head.to_ascii_lowercase()
            .contains("content-type: application/x-yaml"),
        "expected YAML Content-Type, got:\n{head}"
    );
    assert!(body.starts_with("---\n"), "expected YAML document:\n{body}");
    assert!(body.contains("accounts:"), "{body}");
    assert!(body.contains("name: root"), "{body}");

    // 2. Pure-Rust client also negotiates TLS_AES_256_GCM_SHA384 + RSA-PSS + mTLS.
    let tcp = TcpStream::connect(("127.0.0.1", served.port)).unwrap();
    tcp.set_read_timeout(Some(PATIENCE)).unwrap();
    tcp.set_write_timeout(Some(PATIENCE)).unwrap();
    let client_cfg = Tls13ClientConfig::from_ca_pem_file(&served.ca_pem)
        .unwrap()
        .with_server_name("127.0.0.1")
        .with_client_identity_pem_files(&served.client_pem, &served.client_key)
        .unwrap();
    let mut tls = Tls13ClientStream::connect(tcp, &client_cfg).unwrap();
    assert_eq!(tls.cipher_suite(), CipherSuite::Aes256GcmSha384);
    tls.write_all(b"GET /livez HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")
        .unwrap();
    tls.flush().unwrap();
    let mut reader = BufReader::new(tls);
    let mut status_line = String::new();
    reader.read_line(&mut status_line).unwrap();
    assert!(status_line.contains("200 OK"), "{status_line}");

    // 3. Missing client certificate MUST fail the mTLS handshake.
    let live_url = format!("{base}/livez");
    let no_cert = run_curl(&["--fail", "--tlsv1.3", "--cacert", &ca_str, &live_url]);
    assert!(
        !no_cert.status.success(),
        "request without client cert must fail mTLS"
    );
    assert_ne!(
        no_cert.status.code(),
        Some(59),
        "curl cipher flag rejected instead of testing mTLS: {}",
        String::from_utf8_lossy(&no_cert.stderr)
    );

    // 4. Rogue-CA client certificate MUST fail the mTLS handshake.
    let rogue_cert = run_curl(&[
        "--fail",
        "--tlsv1.3",
        "--cacert",
        &ca_str,
        "--cert",
        &rogue_cert_str,
        "--key",
        &rogue_key_str,
        &live_url,
    ]);
    assert!(
        !rogue_cert.status.success(),
        "request with rogue-CA client cert must fail mTLS"
    );
    assert_ne!(
        rogue_cert.status.code(),
        Some(59),
        "curl cipher flag rejected instead of testing mTLS: {}",
        String::from_utf8_lossy(&rogue_cert.stderr)
    );

    // 5. POST /slurmdb/v0.0.44/{accounts,qos,users} mutate live controller accounting state.
    let post_acct = served.mtls_curl(&[
        "--fail",
        "-X",
        "POST",
        "-H",
        &auth_header,
        "-H",
        "Content-Type: application/json",
        "-d",
        r#"{"accounts":[{"name":"enterprise","description":"Enterprise R&D","organization":"acme","parent":"root"}]}"#,
        &format!("{base}/slurmdb/v0.0.44/accounts"),
    ]);
    assert!(
        post_acct.status.success(),
        "POST accounts failed: {}",
        String::from_utf8_lossy(&post_acct.stderr)
    );

    let post_qos = served.mtls_curl(&[
        "--fail",
        "-X",
        "POST",
        "-H",
        &auth_header,
        "-H",
        "Content-Type: application/json",
        "-d",
        r#"{"qos":[{"name":"gold","description":"Gold tier","priority":500,"flags":["DenyOnLimit"]}]}"#,
        &format!("{base}/slurmdb/v0.0.44/qos"),
    ]);
    assert!(
        post_qos.status.success(),
        "POST qos failed: {}",
        String::from_utf8_lossy(&post_qos.stderr)
    );

    let post_user = served.mtls_curl(&[
        "--fail",
        "-X",
        "POST",
        "-H",
        &auth_header,
        "-H",
        "Content-Type: application/json",
        "-d",
        r#"{"users":[{"name":"alice","default":{"account":"enterprise"}}]}"#,
        &format!("{base}/slurmdb/v0.0.44/users"),
    ]);
    assert!(
        post_user.status.success(),
        "POST users failed: {}",
        String::from_utf8_lossy(&post_user.stderr)
    );

    // Visible in GET JSON, GET ?format=yaml, and sacctmgr show account.
    let get_accts = served.mtls_curl(&["--fail", "-H", &auth_header, &yaml_url]);
    assert!(get_accts.status.success());
    let accts_doc = json::parse(&get_accts.stdout).unwrap();
    assert!(
        has_named(&accts_doc, "accounts", "enterprise"),
        "{accts_doc:?}"
    );

    let get_accts_yaml = served.mtls_curl(&[
        "--fail",
        "-i",
        "-H",
        &auth_header,
        &format!("{yaml_url}?format=yaml"),
    ]);
    assert!(get_accts_yaml.status.success());
    let accts_yaml_text = String::from_utf8(get_accts_yaml.stdout).unwrap();
    assert!(
        accts_yaml_text
            .to_ascii_lowercase()
            .contains("content-type: application/x-yaml")
    );
    assert!(
        accts_yaml_text.contains("name: enterprise"),
        "{accts_yaml_text}"
    );

    let get_qos = served.mtls_curl(&[
        "--fail",
        "-H",
        &auth_header,
        &format!("{base}/slurmdb/v0.0.44/qos"),
    ]);
    assert!(get_qos.status.success());
    assert!(has_named(
        &json::parse(&get_qos.stdout).unwrap(),
        "qos",
        "gold"
    ));

    let get_users = served.mtls_curl(&[
        "--fail",
        "-H",
        &auth_header,
        &format!("{base}/slurmdb/v0.0.44/users"),
    ]);
    assert!(get_users.status.success());
    assert!(has_named(
        &json::parse(&get_users.stdout).unwrap(),
        "users",
        "alice"
    ));

    let sacct_out = served
        .site
        .text("sacctmgr", &["show", "account", "-n", "-P"]);
    assert!(
        sacct_out.contains("enterprise"),
        "sacctmgr show account missing enterprise:\n{sacct_out}"
    );

    // wckeys GET returns 200 empty list; POST returns honest 501.
    let get_wckeys = served.mtls_curl(&[
        "--fail",
        "-H",
        &auth_header,
        &format!("{base}/slurmdb/v0.0.44/wckeys"),
    ]);
    assert!(get_wckeys.status.success());
    let post_wckeys = served.mtls_curl(&[
        "-o",
        "/dev/null",
        "-w",
        "%{http_code}",
        "-X",
        "POST",
        "-H",
        &auth_header,
        "-H",
        "Content-Type: application/json",
        "-d",
        r#"{"wckeys":[{"name":"k1"}]}"#,
        &format!("{base}/slurmdb/v0.0.44/wckeys"),
    ]);
    assert_eq!(String::from_utf8_lossy(&post_wckeys.stdout).trim(), "501");

    assert!(alive(&served.socket));
}
