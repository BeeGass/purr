//! Node-daemon leader epoch fencing against stale controllers (`T5.1.3.2`).
//!
//! Single-node mode operates at `epoch = 0` and accepts all orders from epoch `0`.
//! In HA mode (`epoch >= 1`), any strictly older epoch is refused before executing
//! `Launch`, `End`, `Signal`, `Freeze`, or `Limit`.

use std::fs;
use std::io;
use std::path::Path;

use crate::spool;

const EPOCH_FILE: &str = "ha_epoch";

/// Durable monotonic leader epoch guard held by `purr-node`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LeaderFence {
    observed_epoch: u64,
}

impl LeaderFence {
    /// Load persisted `observed_epoch` from `spool_dir` (defaults to `0` if absent).
    #[must_use]
    pub fn load(spool_dir: &Path) -> Self {
        let path = spool_dir.join(EPOCH_FILE);
        let observed_epoch = fs::read(path)
            .ok()
            .and_then(|b| <[u8; 8]>::try_from(b).ok())
            .map_or(0, u64::from_le_bytes);
        Self { observed_epoch }
    }

    /// Return the highest leader epoch accepted so far.
    #[must_use]
    pub const fn observed(self) -> u64 {
        self.observed_epoch
    }

    /// Check `incoming_epoch` against the fenced watermark, persisting any advance.
    ///
    /// Returns `Ok(())` when `incoming_epoch >= observed_epoch`, and `Err(PermissionDenied)`
    /// when a stale leader attempts to issue an order.
    ///
    /// # Errors
    ///
    /// Returns [`io::ErrorKind::PermissionDenied`] if `incoming_epoch` is strictly older than
    /// the persisted `observed_epoch`, or an I/O error if writing `ha_epoch` fails.
    pub fn accept(&mut self, spool_dir: &Path, incoming_epoch: u64) -> io::Result<()> {
        if incoming_epoch < self.observed_epoch {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "refused stale leader epoch {incoming_epoch} < observed {}",
                    self.observed_epoch
                ),
            ));
        }
        if incoming_epoch > self.observed_epoch {
            spool::write(&spool_dir.join(EPOCH_FILE), &incoming_epoch.to_le_bytes())?;
            self.observed_epoch = incoming_epoch;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn leader_fence_persists_and_rejects_stale_epochs() {
        let dir = tempdir().unwrap();
        let mut fence = LeaderFence::load(dir.path());
        assert_eq!(fence.observed(), 0);
        // Single-node epoch 0 always passes.
        assert!(fence.accept(dir.path(), 0).is_ok());
        // Advance to epoch 3 and persist.
        assert!(fence.accept(dir.path(), 3).is_ok());
        assert_eq!(fence.observed(), 3);
        // Reload survives daemon restart.
        let mut reloaded = LeaderFence::load(dir.path());
        assert_eq!(reloaded.observed(), 3);
        // Stale epochs 0, 1, 2 are rejected.
        for stale in [0, 1, 2] {
            assert_eq!(
                reloaded.accept(dir.path(), stale).unwrap_err().kind(),
                io::ErrorKind::PermissionDenied
            );
        }
        // Same epoch 3 and higher epoch 4 pass.
        assert!(reloaded.accept(dir.path(), 3).is_ok());
        assert!(reloaded.accept(dir.path(), 4).is_ok());
        assert_eq!(LeaderFence::load(dir.path()).observed(), 4);
    }
}
