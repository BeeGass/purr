//! Workload characterization keys (`wckey`) accounting and usage rollup (`T11.1.1`).
//!
//! Zero-I/O model tracking per-user `wckey` memberships, default selection, and
//! cumulative CPU-second / job-count rollups for `sacctmgr` and `sreport`.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use serde::{Deserialize, Serialize};

/// Key identifying a user's `wckey` entry.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct WckeyId {
    /// Owning username.
    pub user: String,
    /// Workload characterization key name (lowercase normalized).
    pub name: String,
}

/// Cumulative usage rollup for one `(user, wckey)`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WckeyUsage {
    /// Completed jobs charged to this key.
    pub jobs: u64,
    /// Cumulative allocated CPU-seconds.
    pub cpu_secs: u128,
}

/// Error returned when a `wckey` operation fails validation.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum WckeyError {
    /// Username or key name was empty or contained whitespace.
    InvalidName(String),
    /// Referenced `(user, wckey)` is not registered.
    NotFound(WckeyId),
}

impl fmt::Display for WckeyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidName(s) => write!(f, "invalid wckey identifier '{s}'"),
            Self::NotFound(id) => write!(f, "wckey '{}' not registered for '{}'", id.name, id.user),
        }
    }
}

impl std::error::Error for WckeyError {}

/// In-memory `wckey` registry and usage rollup book.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WckeyBook {
    entries: BTreeSet<WckeyId>,
    defaults: BTreeMap<String, String>,
    usage: BTreeMap<WckeyId, WckeyUsage>,
}

fn normalize(raw: &str) -> Result<String, WckeyError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_whitespace) {
        return Err(WckeyError::InvalidName(raw.to_owned()));
    }
    Ok(trimmed.to_ascii_lowercase())
}

impl WckeyBook {
    /// Register `(user, key)` and optionally make it `user`'s default.
    ///
    /// # Errors
    ///
    /// Returns [`WckeyError::InvalidName`] if `user` or `key` is empty or contains whitespace.
    pub fn add(
        &mut self,
        user: &str,
        key: &str,
        make_default: bool,
    ) -> Result<WckeyId, WckeyError> {
        let user_n = normalize(user)?;
        let key_n = normalize(key)?;
        let id = WckeyId {
            user: user_n.clone(),
            name: key_n.clone(),
        };
        self.entries.insert(id.clone());
        if make_default {
            self.defaults.insert(user_n, key_n);
        }
        Ok(id)
    }

    /// Resolve a job's effective `wckey` (explicit or user's configured default).
    #[must_use]
    pub fn resolve(&self, user: &str, requested: Option<&str>) -> Option<String> {
        let user_n = normalize(user).ok()?;
        if let Some(req) = requested {
            let key_n = normalize(req).ok()?;
            let id = WckeyId {
                user: user_n,
                name: key_n.clone(),
            };
            return self.entries.contains(&id).then_some(key_n);
        }
        self.defaults.get(&user_n).cloned()
    }

    /// Charge `cpu_secs` for one job to `(user, key)`.
    ///
    /// # Errors
    ///
    /// Returns [`WckeyError::InvalidName`] if an identifier is malformed or
    /// [`WckeyError::NotFound`] if `(user, key)` has not been registered.
    pub fn charge(&mut self, user: &str, key: &str, cpu_secs: u128) -> Result<(), WckeyError> {
        let id = WckeyId {
            user: normalize(user)?,
            name: normalize(key)?,
        };
        if !self.entries.contains(&id) {
            return Err(WckeyError::NotFound(id));
        }
        let slot = self.usage.entry(id).or_default();
        slot.jobs = slot.jobs.saturating_add(1);
        slot.cpu_secs = slot.cpu_secs.saturating_add(cpu_secs);
        Ok(())
    }

    /// Read cumulative usage for `(user, key)`.
    #[must_use]
    pub fn usage(&self, user: &str, key: &str) -> WckeyUsage {
        let (Ok(u), Ok(k)) = (normalize(user), normalize(key)) else {
            return WckeyUsage::default();
        };
        self.usage
            .get(&WckeyId { user: u, name: k })
            .copied()
            .unwrap_or_default()
    }

    /// Aggregate usage across all users grouped by `wckey` name (for `sreport`).
    #[must_use]
    pub fn report_by_key(&self) -> BTreeMap<String, WckeyUsage> {
        let mut out: BTreeMap<String, WckeyUsage> = BTreeMap::new();
        for (id, u) in &self.usage {
            let acc = out.entry(id.name.clone()).or_default();
            acc.jobs = acc.jobs.saturating_add(u.jobs);
            acc.cpu_secs = acc.cpu_secs.saturating_add(u.cpu_secs);
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wckey_registration_default_and_sreport_rollup() -> Result<(), WckeyError> {
        let mut book = WckeyBook::default();
        book.add("alice", "LLM-Train", true)?;
        book.add("bob", "llm-train", false)?;
        assert_eq!(book.resolve("alice", None).as_deref(), Some("llm-train"));
        assert_eq!(book.resolve("alice", Some("unknown")), None);
        assert!(book.charge("bob", "missing", 10).is_err());

        book.charge("alice", "llm-train", 3600)?;
        book.charge("bob", "llm-train", 7200)?;
        let report = book.report_by_key();
        assert_eq!(
            report.get("llm-train").copied(),
            Some(WckeyUsage {
                jobs: 2,
                cpu_secs: 10_800
            })
        );
        Ok(())
    }
}
