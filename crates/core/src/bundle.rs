//! Pure decisions used by input capture, the receiving validator and rerun.

/// Controller script limit including the envelope.
pub const MAX_BYTES: usize = 4 << 20;
/// Count directories as well as files.
pub const MAX_ENTRIES: usize = 512;

/// Limits on a nonempty tree or an individual path.
#[must_use]
pub fn fits(paths: usize, bytes: usize, depth: usize) -> bool {
    (1..=MAX_ENTRIES).contains(&paths) && bytes <= MAX_BYTES && (1..=16).contains(&depth)
}

/// Whether to proceed to decoding. `Some` denotes comparison with an
/// external pin. Even a matching pin cannot waive a damaged body checksum.
#[must_use]
pub fn may_decode(verify: bool, checksummed: bool, matched: Option<bool>) -> bool {
    matched.unwrap_or(!verify || checksummed)
}
