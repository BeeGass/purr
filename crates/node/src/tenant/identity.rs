//! The node's issuer uses OpenSSL. The authority key stays on the node.
//! Only leaf credentials and the public issuer certificate enter the view.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt, chown};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use purr_core::tenant::Policy;
use purr_plugin::trust;

use super::Saved;

pub(super) fn trusted(policy: &Policy) -> io::Result<()> {
    for path in [
        &policy.program,
        &policy.openssl,
        &policy.ca_cert,
        &policy.ca_key,
    ] {
        trust::check(Path::new(path), &[], &[]).map_err(io::Error::other)?;
    }
    let key_file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&policy.ca_key)?;
    let key = key_file.metadata()?;
    if !key.is_file() || key.uid() != 0 || key.mode() & 0o077 != 0 || key.nlink() != 1 {
        return Err(io::Error::other(
            "tenant issuer key must be a root-private single-link regular file",
        ));
    }
    let runtime = Path::new(&policy.runtime);
    let meta = fs::metadata(runtime)?;
    if !meta.is_dir()
        || meta.uid() != 0
        || meta.mode() & 0o077 != 0
        || runtime.canonicalize()? != runtime
        || rustix::fs::statfs(runtime)?.f_type != libc::TMPFS_MAGIC
    {
        return Err(io::Error::other(
            "tenant runtime must be a root-private directory on tmpfs",
        ));
    }
    let root = Path::new(&policy.root);
    if root.canonicalize()? != root
        || runtime.starts_with(root)
        || [&policy.ca_cert, &policy.ca_key, &policy.program]
            .iter()
            .any(|p| {
                Path::new(p)
                    .canonicalize()
                    .is_ok_and(|p| p.starts_with(root))
            })
    {
        return Err(io::Error::other("unsafe tenant image or issuer path"));
    }
    for leaf in ["", "tmp", "run", "work", "dev", "dev/null"] {
        let path = root.join(leaf);
        let meta = fs::symlink_metadata(&path)?;
        if meta.uid() != 0
            || meta.mode() & 0o022 != 0
            || if leaf == "dev/null" {
                !meta.is_file()
            } else {
                !meta.is_dir()
            }
        {
            return Err(io::Error::other("unsafe tenant image mount point"));
        }
    }
    for path in root.ancestors().chain(runtime.ancestors()) {
        let meta = fs::symlink_metadata(path)?;
        let sticky = meta.mode() & 0o1000 != 0;
        if !meta.is_dir() || meta.uid() != 0 || (meta.mode() & 0o022 != 0 && !sticky) {
            return Err(io::Error::other("untrusted tenant path ancestor"));
        }
    }
    Ok(())
}

fn openssl(program: &str, files: &Path, args: &[&str]) -> io::Result<()> {
    let mut process = Command::new(program)
        .args(args)
        .current_dir(files)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("OPENSSL_CONF", "/dev/null")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()?;
    let start = Instant::now();
    loop {
        if let Some(status) = process.try_wait()? {
            return if status.success() {
                Ok(())
            } else {
                Err(io::Error::other(
                    "tenant certificate issuance or verification failed",
                ))
            };
        }
        if start.elapsed() >= Duration::from_secs(5) {
            // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort kill of timed-out openssl issuer process group
            let _ = purr_sys::process::kill(-(process.id() as i32), libc::SIGKILL);
            // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort reap of killed openssl issuer
            let _ = process.wait();
            return Err(io::Error::other("tenant issuer timed out"));
        }
        std::thread::sleep(Duration::from_millis(2));
    }
}

pub(super) fn issue(policy: &Policy, lease: &Saved, script: Option<&[u8]>) -> io::Result<()> {
    let files = lease.files();
    fs::create_dir(&files)?;
    fs::set_permissions(&files, fs::Permissions::from_mode(0o700))?;
    let serial = format!("0x{:032x}", lease.generation);
    let san = format!("subjectAltName=critical,URI:{}", lease.uri);
    let expires = purr_sys::localtime::utc_date(lease.end as i64)
        .ok_or_else(|| io::Error::other("invalid workload expiry"))?;
    openssl(
        &policy.openssl,
        &files,
        &[
            "req",
            "-new",
            "-x509",
            "-newkey",
            "ed25519",
            "-noenc",
            "-keyout",
            "key.pem",
            "-subj",
            "/",
            "-out",
            "svid.pem",
            "-CA",
            &policy.ca_cert,
            "-CAkey",
            &policy.ca_key,
            "-set_serial",
            &serial,
            "-not_after",
            &expires,
            "-addext",
            "basicConstraints=critical,CA:FALSE",
            "-addext",
            "keyUsage=critical,digitalSignature",
            "-addext",
            "extendedKeyUsage=clientAuth,serverAuth",
            "-addext",
            &san,
        ],
    )?;
    fs::copy(&policy.ca_cert, files.join("bundle.pem"))?;
    for purpose in ["sslclient", "sslserver"] {
        openssl(
            &policy.openssl,
            &files,
            &[
                "verify",
                "-trusted",
                "bundle.pem",
                "-purpose",
                purpose,
                "svid.pem",
            ],
        )?;
    }
    if let Some(script) = script {
        let batch_path = files.join("batch");
        let mut batch = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&batch_path)?;
        batch.write_all(script)?;
        batch.sync_all()?;
        fs::set_permissions(&batch_path, fs::Permissions::from_mode(0o555))?;
    }
    for name in ["key.pem", "svid.pem", "bundle.pem"] {
        let path = files.join(name);
        fs::set_permissions(&path, fs::Permissions::from_mode(0o400))?;
        chown(&path, Some(lease.uid), Some(lease.uid))?;
    }
    // Outside the job's bind mount, the root-only parent protects the directory.
    fs::set_permissions(&files, fs::Permissions::from_mode(0o755))?;
    Ok(())
}
