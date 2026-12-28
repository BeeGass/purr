//! Attach a bounded input to the already authenticated script blob. The
//! controller has all bytes before admission. A private copy is materialized
//! by the batch user before its original script is invoked.

use std::fmt::Write as _;
use std::io::Read as _;
use std::os::unix::fs::OpenOptionsExt as _;

use sha2::{Digest, Sha256};

const MOST: usize = 512 << 10;

/// Octal escapes contain neither shell syntax nor unquoted user input.
fn write(out: &mut String, name: &str, bytes: &[u8]) {
    let _ = writeln!(out, ": > \"$d/{name}\"");
    for chunk in bytes.chunks(8192) {
        out.push_str("printf '%b' '");
        for byte in chunk {
            let _ = write!(out, "\\0{byte:03o}");
        }
        let _ = writeln!(out, "' >> \"$d/{name}\"");
    }
}

pub(super) fn bundle(script: &[u8], input: &str) -> Result<Vec<u8>, String> {
    let error = |why: std::io::Error| format!("stage {input}: {why}");
    let file = std::fs::File::options()
        .read(true)
        .custom_flags(rustix::fs::OFlags::NONBLOCK.bits() as i32)
        .open(input)
        .map_err(error)?;
    if !file.metadata().map_err(error)?.is_file() {
        return Err("the staged input must be a regular file".into());
    }
    let mut bytes = Vec::new();
    file.take(MOST as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(error)?;
    if bytes.len() > MOST || bytes.len() + script.len() > 768 << 10 {
        return Err(
            "staging accepts 512 KiB of input and 768 KiB including the batch script".into(),
        );
    }
    let mut out = String::from(
        "#!/bin/sh\nset -eu\numask 077\nd=$(/usr/bin/mktemp -d /tmp/purr-stage.XXXXXXXX)\ntrap '/usr/bin/rm -f -- \"$d/input\" \"$d/job\"; /usr/bin/rmdir -- \"$d\"' EXIT\n",
    );
    write(&mut out, "input", &bytes);
    write(&mut out, "job", script);
    let mut hash = String::new();
    for byte in Sha256::digest(&bytes) {
        let _ = write!(hash, "{byte:02x}");
    }
    let _ = writeln!(
        out,
        "printf '%s  %s\\n' '{hash}' \"$d/input\" | /usr/bin/sha256sum --check --status"
    );
    out.push_str(
        "/usr/bin/chmod 700 \"$d/job\"\nexport PURR_STAGED_INPUT=\"$d/input\"\n\"$d/job\" \"$@\"\n",
    );
    Ok(out.into_bytes())
}
