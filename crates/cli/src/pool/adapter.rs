//! Runs on the compute host after ordinary job setup and any private mounts.
//! The command in the disposable mode receives one input and then exits.

use std::io::{self, BufRead, Read, Write};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::process::{Command, Stdio};

use super::{CMD, MAX_LINE, MAX_OUTPUT, zeroize_string, zeroize_vec};

struct SecretBytes(Vec<u8>);

impl Drop for SecretBytes {
    fn drop(&mut self) {
        zeroize_vec(&mut self.0);
    }
}

struct SecretString(String);

impl Drop for SecretString {
    fn drop(&mut self) {
        zeroize_string(&mut self.0);
    }
}

/// On Linux a killed client cannot leave a launcher and its idle job behind.
pub(super) fn launch(args: &[String]) -> i32 {
    let [parent, args @ ..] = args else { return 1 };
    #[cfg(target_os = "linux")]
    {
        use rustix::process::{Signal, getppid, set_parent_process_death_signal};
        if set_parent_process_death_signal(Some(Signal::KILL)).is_err()
            || getppid()
                .map(|p| p.as_raw_nonzero().get().to_string())
                .as_ref()
                != Some(parent)
        {
            return 1;
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = parent;
    let e = Command::new(purr_sys::os::this_program())
        .arg0("srun")
        .args(args)
        .exec();
    crate::complain!(CMD, "cannot start a slot: {e}");
    1
}

fn raw(argv: &[String]) -> io::Result<()> {
    let mut input = io::stdin().lock();
    let mut stdout = io::stdout().lock();
    writeln!(stdout, "READY 1")?;
    stdout.flush()?;
    let mut header = SecretString(String::new());
    let n = input.by_ref().take(160).read_line(&mut header.0)?;
    if n == 0 {
        return Ok(());
    }
    let words = header.0.split_ascii_whitespace().collect::<Vec<_>>();
    let ["CALL", number, bytes] = words.as_slice() else {
        return Err(io::Error::other("expected a request"));
    };
    let id = number.parse::<u64>().map_err(io::Error::other)?;
    let count = bytes.parse::<usize>().map_err(io::Error::other)?;
    drop(header);
    if count > MAX_LINE {
        return Err(io::Error::other("request too long"));
    }
    let mut payload = SecretBytes(vec![0; count]);
    input.read_exact(&mut payload.0)?;
    payload.0.push(b'\n');
    let mut child = Command::new(&argv[0])
        .args(&argv[1..])
        .env("PURR_POOL_REQUEST", id.to_string())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let mut sink = child.stdin.take().ok_or(io::ErrorKind::BrokenPipe)?;
    let source = child.stdout.take().ok_or(io::ErrorKind::BrokenPipe)?;
    let writer = std::thread::spawn(move || {
        let written = sink.write_all(&payload.0);
        drop(payload);
        written
    });
    let mut data = SecretBytes(Vec::new());
    source
        .take(MAX_OUTPUT as u64 + 1)
        .read_to_end(&mut data.0)?;
    if data.0.len() > MAX_OUTPUT {
        // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort kill on oversized output before returning Err
        let _ = child.kill();
        // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort reap on oversized output before returning Err
        let _ = child.wait();
        return Err(io::Error::other("sandbox output too long"));
    }
    let exit = child.wait()?;
    match writer
        .join()
        .map_err(|_| io::Error::other("input failed"))?
    {
        Err(e) if e.kind() != io::ErrorKind::BrokenPipe => return Err(e),
        _ => {}
    }
    let code = exit
        .code()
        .unwrap_or_else(|| 128 + exit.signal().unwrap_or(0));
    writeln!(stdout, "RESULT {id} {code} {}", data.0.len())?;
    stdout.write_all(&data.0)?;
    stdout.flush()
}

fn enter(args: &[String]) -> io::Result<()> {
    let [mode, token, _, ..] = args else {
        return Err(io::Error::other("no worker command"));
    };
    let command = &args[2..];
    let run = crate::work::own().map_err(io::Error::other)?;
    let uid = rustix::process::getuid().as_raw();
    if mode == "tenant"
        && (uid < 65536
            || std::env::var("PURR_TENANT_UID")
                .ok()
                .and_then(|s| s.parse::<u32>().ok())
                != Some(uid)
            || std::env::var_os("PURR_SPIFFE_ID").is_none()
            || !std::path::Path::new("/run/svid.pem").is_file())
    {
        return Err(io::Error::other("missing protected worker identity"));
    }
    {
        let mut out = io::stdout().lock();
        writeln!(out, "SLOT {token} {uid} {} {}", run.job, run.attempt)?;
        out.flush()?;
    }
    if mode == "backend" {
        return Err(Command::new(&command[0]).args(&command[1..]).exec());
    }
    if !matches!(mode.as_str(), "sandbox" | "tenant") {
        return Err(io::Error::other("invalid pool mode"));
    }
    raw(command)
}

pub(super) fn run(args: &[String]) -> i32 {
    enter(args).map_or_else(
        |e| {
            crate::complain!(CMD, "worker setup failed: {e}");
            1
        },
        |()| 0,
    )
}
