//! Explicit input snapshots travel in the existing owner-only script blob.
//! Sizes, paths and ordering are checked again before materialization.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use purr_core::spec::{BUNDLE_LABEL, JobKind, JobSpec};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub use purr_core::bundle::{MAX_BYTES, MAX_ENTRIES, fits};
/// Label containing the hash of the batch script and selected inputs.
pub const LABEL: &str = "purr.inputs.v1";
/// Controller-generated identity of the actual submitted executable and arguments.
pub const PROGRAM: &str = "purr.program.v1";
/// Controller-generated identity of an authenticated scope generation.
pub const BRANCH: &str = "purr.branch.v1";
const MAGIC: &[u8] = b"purr pinned inputs 1\n";

/// Why an input is included. A manifest is a regular file, never a tree.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Kind {
    /// Working tree code, including local changes.
    Code,
    /// Data selected by the submitting user.
    Input,
    /// One image manifest, addressed by its digest.
    Image,
}

impl Kind {
    /// Name in a verification report.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Code => "code",
            Self::Input => "input",
            Self::Image => "image",
        }
    }
}

// GUARDRAIL-ALLOW(DESIGN-BOOL-STATE-MATRIX): owner=API-DESIGN reason=frozen serialized wire DTO with flags (selected, directory, executable)
/// The portable parts of a regular file or directory.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    /// Relative to the working directory.
    pub path: String,
    /// A command-line selection rather than a descendant.
    pub selected: bool,
    /// Purpose in the manifest.
    pub kind: Kind,
    /// Directory, with no payload.
    pub directory: bool,
    /// Whether the original file was executable.
    pub executable: bool,
    /// Exact bytes, independent of a checkout or revision.
    pub bytes: Vec<u8>,
}

/// The digest is for content identity and integrity. A trusted expected
/// value must come from outside an untrusted archive.
#[must_use]
pub fn digest(bytes: &[u8]) -> String {
    let mut hex = String::with_capacity(64);
    for byte in Sha256::digest(bytes) {
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

// GUARDRAIL-ALLOW(DESIGN-STRINGLY-ERR): owner=API-DESIGN reason=preserves cross-crate Result<_, String> error contract
/// Record the post-policy program and stable, non-secret branch identity.
/// Never include an access token. Reopened scopes with the same path have
/// different creation times. A client cannot choose either digest.
///
/// # Errors
/// Returns an error if the program or scope metadata fails to serialize.
pub fn stamp(
    spec: &mut JobSpec,
    bytes: &[u8],
    cluster: &str,
    opened: Option<purr_core::time::Time>,
) -> Result<(), String> {
    spec.labels.retain(|l| l.0 != PROGRAM && l.0 != BRANCH);
    if spec.kind != JobKind::Batch || !spec.audit_inputs() {
        return Ok(());
    }
    let program = crate::wire::to_vec(&("purr program 1", digest(bytes), &spec.argv))
        .map_err(|e| e.to_string())?;
    spec.labels.push((PROGRAM.into(), digest(&program)));
    if let (Some(path), Some(generation)) = (&spec.scope, opened) {
        let branch =
            crate::wire::to_vec(&("purr scope 1", cluster, spec.cred.uid, path, generation))
                .map_err(|e| e.to_string())?;
        spec.labels.push((BRANCH.into(), digest(&branch)));
    }
    Ok(())
}

/// Portable, unambiguous path components only. Hidden paths include
/// checkout metadata, credential directories, dotenv files and the
/// private script name used by the job-user helper.
#[must_use]
pub fn safe(path: &str) -> bool {
    path.len() <= 1024
        && fits(1, 0, path.split('/').count())
        && path.split('/').all(|name| {
            let lower = name.to_ascii_lowercase();
            !name.is_empty()
                && name.len() <= 255
                && !name.starts_with('.')
                && !name.contains('\\')
                && !name.chars().any(char::is_control)
                && !matches!(
                    lower.as_str(),
                    "credentials" | "id_rsa" | "id_ed25519" | "id_ecdsa" | "id_dsa"
                )
                && ![".key", ".p12", ".pfx", ".pem", ".bundle"]
                    .iter()
                    .any(|ext| lower.ends_with(ext))
        })
}

fn validate(entries: &[Entry]) -> Result<(), String> {
    let mut dirs = BTreeMap::new();
    let mut previous: Option<&str> = None;
    let mut image = false;
    for item in entries {
        let name = item.path.as_str();
        if !safe(name) || previous.is_some_and(|p| p >= name) {
            return Err("invalid, duplicate or unordered bundle input".into());
        }
        previous = Some(name);
        let parent = name.rsplit_once('/').map(|(p, _)| p);
        if item.selected {
            for (n, _) in name.match_indices('/') {
                if dirs.contains_key(&name[..n]) {
                    return Err("overlapping bundle inputs".into());
                }
            }
        } else if parent.and_then(|p| dirs.get(p)) != Some(&Some(item.kind)) {
            return Err("bundle input has no matching parent directory".into());
        }
        if item.kind == Kind::Image {
            if image || item.directory || item.bytes.is_empty() {
                return Err("supply a single nonempty image manifest".into());
            }
            image = true;
        }
        if item.directory && (!item.bytes.is_empty() || item.executable) {
            return Err("invalid bundle directory".into());
        }
        dirs.insert(name, item.directory.then_some(item.kind));
    }
    Ok(())
}

// GUARDRAIL-ALLOW(DESIGN-STRINGLY-ERR): owner=API-DESIGN reason=preserves cross-crate Result<_, String> error contract
/// Create one canonical record independent of filesystem traversal order.
///
/// # Errors
/// Returns an error if the script lacks a shebang, entries fail validation or limits, serialization fails, or the packed record exceeds `MAX_BYTES`.
pub fn pack(script: &[u8], entries: &[Entry]) -> Result<Vec<u8>, String> {
    if !fits(entries.len(), script.len(), 1) || !script.starts_with(b"#!") {
        return Err("invalid bundled script or number of inputs".into());
    }
    validate(entries)?;
    let mut out = MAGIC.to_vec();
    out.extend((script.len() as u32).to_le_bytes());
    out.extend(script);
    out.extend((entries.len() as u16).to_le_bytes());
    for entry in entries {
        out = postcard::to_extend(entry, out).map_err(|e| e.to_string())?;
        if out.len() > MAX_BYTES {
            return Err("bundled script, input bytes and metadata exceed 4 MiB".into());
        }
    }
    Ok(out)
}

fn split(bytes: &[u8]) -> Option<(&[u8], &[u8])> {
    let body = bytes.strip_prefix(MAGIC)?;
    let (len, data) = body.split_at_checked(4)?;
    let len = u32::from_le_bytes(len.try_into().ok()?) as usize;
    data.split_at_checked(len)
}

/// Site policies and script queries see the program, never the user's data.
#[must_use]
pub fn script(bytes: &[u8]) -> &[u8] {
    split(bytes).map_or(bytes, |(script, _)| script)
}

// GUARDRAIL-ALLOW(DESIGN-STRINGLY-ERR): owner=API-DESIGN reason=preserves cross-crate Result<_, String> error contract
/// Decode one bounded record at a time. There is no unbounded list length
/// to reserve before we know the number of entries.
///
/// # Errors
/// Returns an error if the size or digest fails, the header or entries are malformed, allocation is refused, trailing bytes remain, or entry validation fails.
pub fn unpack(bytes: &[u8], expected: &str) -> Result<Vec<Entry>, String> {
    if bytes.len() > MAX_BYTES || digest(bytes) != expected {
        return Err("bundle input digest mismatch".into());
    }
    let (script, rest) = split(bytes).ok_or("invalid bundle header")?;
    let (count, mut rest) = rest.split_at_checked(2).ok_or("missing bundle count")?;
    let count = u16::from_le_bytes(count.try_into().map_err(|_| "invalid count")?) as usize;
    if !script.starts_with(b"#!") || !fits(count, rest.len(), 1) {
        return Err("invalid bundled script or number of inputs".into());
    }
    let mut entries = Vec::new();
    entries
        .try_reserve_exact(count)
        .map_err(|_| "bundle entry allocation refused")?;
    for _ in 0..count {
        let (entry, tail) = postcard::take_from_bytes(rest).map_err(|_| "damaged bundle input")?;
        entries.push(entry);
        rest = tail;
    }
    if !rest.is_empty() {
        return Err("unexpected trailing bundle data".into());
    }
    validate(&entries)?;
    Ok(entries)
}

// GUARDRAIL-ALLOW(DESIGN-STRINGLY-ERR): owner=API-DESIGN reason=preserves cross-crate Result<_, String> error contract
/// Verify the relationship between the request and its content after plugins.
///
/// # Errors
/// Returns an error if the bundle label is missing, duplicated, or inconsistent with the script, or if [`unpack`] rejects the bundle.
pub fn checked(spec: &JobSpec, bytes: &[u8]) -> Result<Option<Vec<Entry>>, String> {
    let mut pins = spec.labels.iter().filter(|l| l.0 == LABEL);
    match pins.next() {
        None if !bytes.starts_with(MAGIC) => Ok(None),
        Some((_, pin))
            if pins.next().is_none()
                && spec.kind == JobKind::Batch
                && spec.labels.iter().any(|l| l.0 == BUNDLE_LABEL) =>
        {
            unpack(bytes, pin).map(Some)
        }
        _ => Err("invalid bundle input label or script".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use purr_core::time::Time;

    fn item(name: &str) -> Entry {
        Entry {
            path: name.into(),
            selected: true,
            kind: Kind::Input,
            directory: false,
            executable: false,
            bytes: vec![0, 1, 255],
        }
    }

    #[test]
    fn envelope_checks_paths_types_lengths_links_and_script_identity() {
        let script = b"#!/bin/sh\ntrue\n";
        let entries = [item("data/input")];
        let bytes = pack(script, &entries).unwrap();
        let pin = digest(&bytes);
        assert_eq!(unpack(&bytes, &pin).unwrap(), entries);
        let mut spec = JobSpec {
            kind: JobKind::Batch,
            ..JobSpec::default()
        };
        assert!(checked(&spec, &bytes).is_err());
        spec.labels = vec![
            (BUNDLE_LABEL.into(), "1".into()),
            (LABEL.into(), pin.clone()),
        ];
        assert!(checked(&spec, &bytes).is_ok());
        assert!(checked(&spec, script).is_err());
        let mut corrupt = bytes.clone();
        corrupt.push(0);
        assert!(unpack(&corrupt, &pin).is_err());
        assert!(unpack(&corrupt, &digest(&corrupt)).is_err());
        let mut crafted = bytes;
        let position = crafted
            .windows(10)
            .position(|w| w == b"data/input")
            .unwrap();
        crafted[position..position + 10].copy_from_slice(b"../outside");
        assert!(unpack(&crafted, &digest(&crafted)).is_err());
        for name in [
            "",
            ".",
            "/x",
            "a//b",
            "a/./c",
            "a/b/../c",
            "a\\b",
            ".git/HEAD",
            ".env",
            "id_ed25519",
            "secret.pem",
        ] {
            assert!(pack(script, &[item(name)]).is_err(), "{name}");
        }
        assert!(pack(script, &[item("a"), item("a/b")]).is_err());
        assert!(pack(script, &[item("a"), item("a")]).is_err());
        assert!(fits(512, MAX_BYTES, 16));
        assert!(!fits(513, MAX_BYTES, 16));
        assert!(!fits(512, MAX_BYTES + 1, 16));
        assert!(!fits(512, MAX_BYTES, 17));
    }

    #[test]
    fn parent_identity_uses_the_authenticated_scope_generation_and_arguments_are_framed() {
        let mut job = JobSpec {
            kind: JobKind::Batch,
            scope: Some("trial/a".into()),
            labels: vec![
                (PROGRAM.into(), "fake".into()),
                (BRANCH.into(), "fake".into()),
            ],
            argv: vec!["ab".into(), "c".into()],
            ..JobSpec::default()
        };
        stamp(&mut job, b"job", "alpha", Some(Time(1))).unwrap();
        let original = job.labels.clone();
        assert_eq!(original.len(), 2);
        assert!(original.iter().all(|l| l.1.len() == 64));
        job.argv = vec!["a".into(), "bc".into()];
        stamp(&mut job, b"job", "alpha", Some(Time(1))).unwrap();
        assert_ne!(original[0], job.labels[0]);
        assert_eq!(original[1], job.labels[1]);
        stamp(&mut job, b"job", "alpha", Some(Time(2))).unwrap();
        assert_ne!(original[1], job.labels[1]);
        job.scope = None;
        stamp(&mut job, b"job", "alpha", None).unwrap();
        assert_eq!(job.labels, []);
    }
}
