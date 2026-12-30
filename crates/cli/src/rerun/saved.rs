//! What a batch job was made of, and the file that keeps it.

use std::io::{Read as _, Write as _};
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::Path;

use purr_core::ids::JobId;
use purr_core::job::Machine;
use purr_core::spec::JobSpec;
use purr_core::time::Time;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Starts a file. The number is that of the layout of what follows: a field added to the
/// stored records, such as to [`JobSpec`], needs a new one, and the old files still read.
const ORIGINAL: &[u8] = b"purr bundle 1\n";
const SECOND: &[u8] = b"purr bundle 2\n";
const THIRD: &[u8] = b"purr bundle 3\n";
const FOURTH: &[u8] = b"purr bundle 4\n";
const HEAD: &[u8] = b"purr bundle 5\n";
/// More than any script and environment take.
const MOST: u64 = 64 << 20;

/// Bind the layout as well as the body, so changing a checksummed
/// header cannot make a reader use a different JobSpec layout.
fn digest_v5(body: &[u8]) -> String {
    let mut hash = Sha256::new();
    hash.update(HEAD);
    hash.update(body);
    purr_net::layer::hex(&hash.finalize().into())
}

fn checked(bytes: &[u8]) -> Option<(u32, &[u8])> {
    bytes
        .strip_prefix(HEAD)
        .map(|b| (5, b))
        .or_else(|| bytes.strip_prefix(FOURTH).map(|b| (4, b)))
}

/// A batch job: how it was submitted, and what it ran on.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Saved {
    pub(super) job: JobId,
    /// The task of an array that was asked for, rather than the whole array.
    pub(super) task: Option<u32>,
    pub(super) user: String,
    pub(super) submitted: Time,
    pub(super) started: Option<Time>,
    pub(super) ended: Option<Time>,
    /// Where it stands, such as `COMPLETED`.
    pub(super) state: String,
    pub(super) nodes: Vec<String>,
    /// What it held, such as `cpu=8,mem=8G,node=1`.
    pub(super) held: String,
    pub(super) machines: Vec<Machine>,
    pub(super) spec: JobSpec,
    pub(super) script: Vec<u8>,
    /// NUL-terminated `NAME=value` strings.
    pub(super) env: Vec<u8>,
}

impl Saved {
    pub(super) fn encode(&self) -> Result<Vec<u8>, String> {
        let mut bytes = HEAD.to_vec();
        let body = purr_core::format::reply_as(5, || postcard::to_stdvec(self))
            .map_err(|e| e.to_string())?;
        bytes.extend(digest_v5(&body).as_bytes());
        bytes.extend(body);
        if bytes.len() as u64 > MOST {
            return Err("the bundle exceeds 64 MiB".into());
        }
        Ok(bytes)
    }

    pub(super) fn decode(bytes: &[u8]) -> Result<Self, String> {
        let (version, body) = if let Some(body) = bytes.strip_prefix(ORIGINAL) {
            (1, body)
        } else if let Some(body) = bytes.strip_prefix(SECOND) {
            // The second bundle layout includes the fields of storage version 3.
            (3, body)
        } else if let Some(body) = bytes.strip_prefix(THIRD) {
            (4, body)
        } else if let Some((version, record)) = checked(bytes) {
            let (digest, body) = record.split_at_checked(64).ok_or("missing bundle digest")?;
            let actual = if version == 4 {
                purr_net::bundle::digest(body)
            } else {
                digest_v5(body)
            };
            if digest != actual.as_bytes() {
                return Err("bundle digest mismatch".into());
            }
            (version, body)
        } else {
            let what = if bytes.starts_with(b"purr bundle ") {
                "it was saved by a later version of purr"
            } else {
                "it is not a saved job"
            };
            return Err(what.to_owned());
        };
        purr_core::format::read_as(version, || match postcard::take_from_bytes(body) {
            Ok((saved, [])) => Ok(saved),
            _ => Err("it is damaged".to_owned()),
        })
    }

    /// Writes a new file that only the owner can read: the environment holds secrets.
    pub(super) fn write(&self, path: &Path) -> Result<(), String> {
        let bytes = self.encode()?;
        let written = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
            .and_then(|mut file| file.write_all(&bytes));
        written.map_err(|e| format!("cannot write {}: {e}", path.display()))
    }

    pub(super) fn read(
        path: &Path,
        verify: bool,
        expected: Option<&str>,
    ) -> Result<(Self, String), String> {
        use rustix::fs::OFlags;
        let fail = |why: String| format!("cannot read {}: {why}", path.display());
        let file = std::fs::File::options()
            .read(true)
            .custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32)
            .open(path)
            .map_err(|e| fail(e.to_string()))?;
        let size = file.metadata().map_err(|e| fail(e.to_string()))?;
        if !size.is_file() || size.len() > MOST {
            return Err(fail("it is not a saved job".to_owned()));
        }
        let mut bytes = Vec::new();
        file.take(MOST + 1)
            .read_to_end(&mut bytes)
            .map_err(|e| fail(e.to_string()))?;
        if bytes.len() as u64 != size.len() {
            return Err(fail("the file changed while being read".into()));
        }
        let digest = purr_net::bundle::digest(&bytes);
        let matched = expected.map(|want| want == digest);
        if !purr_core::bundle::may_decode(verify, checked(&bytes).is_some(), matched) {
            return Err(fail(if expected.is_some() {
                "the saved file differs from --expect".into()
            } else {
                "legacy bundles require an independent --expect digest for verification".into()
            }));
        }
        Ok((Self::decode(&bytes).map_err(fail)?, digest))
    }
}
