//! Linux RAPL package energy snapshots from `/sys/class/powercap` (or `PURR_RAPL_SYSFS`).
//!
//! Snapshots are taken only on demand when a job or step starts and finishes, without spawning
//! any background thread or periodic polling loop. Subdomains (`intel-rapl:0:0`, `amd-rapl:0:0`,
//! etc.) and MMIO aliases (`intel-rapl-mmio:0`) are skipped so package counters are never
//! double-counted.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::Read as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};
use std::time::Instant;

use purr_core::job::Energy;

/// Default Linux powercap sysfs directory.
const DEFAULT_RAPL_SYSFS: &str = "/sys/class/powercap";
/// Environment override for pointing energy accounting at an alternate powercap tree.
const RAPL_SYSFS_ENV: &str = "PURR_RAPL_SYSFS";
/// Upper bound in bytes when reading `energy_uj` or `max_energy_range_uj`.
const MAX_RAPL_FILE_BYTES: u64 = 64;

/// A point-in-time reading of readable top-level RAPL package counters.
#[derive(Clone, Debug)]
pub(crate) struct RaplSnapshot {
    at: Instant,
    /// Maps top-level domain name (`intel-rapl:0`, `amd-rapl:0`, ...) to
    /// `(energy_uj, max_energy_range_uj)`.
    domains: BTreeMap<String, (u64, u64)>,
}

impl RaplSnapshot {
    /// Captures a snapshot from `PURR_RAPL_SYSFS` (when set and non-empty) or
    /// `/sys/class/powercap`. Returns `None` when no top-level package domain is readable.
    #[must_use]
    pub(crate) fn capture() -> Option<Self> {
        Self::capture_from(&rapl_root())
    }

    /// Captures a snapshot from the given powercap directory. Returns `None` when the directory
    /// is missing, unreadable, or exposes no readable top-level package domain.
    #[must_use]
    pub(crate) fn capture_from(root: &Path) -> Option<Self> {
        let entries = std::fs::read_dir(root).ok()?;
        let mut domains = BTreeMap::new();
        for entry in entries.flatten() {
            let file_name = entry.file_name();
            let Some(name) = file_name.to_str() else {
                continue;
            };
            if !is_package_domain(name) {
                continue;
            }
            let dir = entry.path();
            let Some(energy_uj) = read_u64(&dir.join("energy_uj")) else {
                continue;
            };
            let max_energy_range_uj =
                read_u64(&dir.join("max_energy_range_uj")).unwrap_or(u64::MAX);
            domains.insert(name.to_owned(), (energy_uj, max_energy_range_uj));
        }
        (!domains.is_empty()).then(|| Self {
            at: Instant::now(),
            domains,
        })
    }

    /// Computes the wrap-safe package energy delta attributed to a job or step holding
    /// `alloc_cpus` of `node_cpus` across domains present in both `self` and `later`.
    /// Returns `None` if no domain is common to both snapshots.
    #[must_use]
    pub(crate) fn delta_energy(
        &self,
        later: &Self,
        alloc_cpus: u32,
        node_cpus: u32,
    ) -> Option<Energy> {
        let mut total_delta_uj = 0_u128;
        let mut matched = false;
        for (name, &(prev_uj, prev_max_range)) in &self.domains {
            if let Some(&(cur_uj, later_max_range)) = later.domains.get(name) {
                matched = true;
                let max_range = if prev_max_range == u64::MAX {
                    later_max_range
                } else {
                    prev_max_range
                };
                total_delta_uj = total_delta_uj
                    .saturating_add(u128::from(domain_delta_uj(prev_uj, cur_uj, max_range)));
            }
        }
        if !matched {
            return None;
        }
        let total_cpus = u128::from(node_cpus.max(1));
        let held_cpus = u128::from(alloc_cpus.max(1)).min(total_cpus);
        let attributed_uj = total_delta_uj.saturating_mul(held_cpus) / total_cpus;
        let mj = u64::try_from(attributed_uj / 1_000).unwrap_or(u64::MAX);
        let observed_us = u64::try_from(later.at.saturating_duration_since(self.at).as_micros())
            .unwrap_or(u64::MAX);
        Some(Energy { mj, observed_us })
    }
}

fn rapl_root() -> PathBuf {
    std::env::var_os(RAPL_SYSFS_ENV)
        .filter(|value| !value.is_empty())
        .map_or_else(|| PathBuf::from(DEFAULT_RAPL_SYSFS), PathBuf::from)
}

/// Matches only top-level package entries (`intel-rapl:<N>`, `amd-rapl:<N>`) so subdomains
/// (`intel-rapl:0:0`) and MMIO aliases (`intel-rapl-mmio:0`) are never double-counted.
fn is_package_domain(name: &str) -> bool {
    let suffix = name
        .strip_prefix("intel-rapl:")
        .or_else(|| name.strip_prefix("amd-rapl:"));
    suffix.is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()))
}

fn domain_delta_uj(prev_uj: u64, cur_uj: u64, max_range: u64) -> u64 {
    if cur_uj >= prev_uj {
        cur_uj - prev_uj
    } else if max_range > prev_uj {
        (max_range - prev_uj).saturating_add(cur_uj)
    } else {
        0
    }
}

/// Opens a single sysfs counter leaf safely without following symlinks on the leaf itself or
/// blocking on non-regular files, reading at most `MAX_RAPL_FILE_BYTES`.
fn read_u64(path: &Path) -> Option<u64> {
    let flags = libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC;
    let file = File::options()
        .read(true)
        .custom_flags(flags)
        .open(path)
        .ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut text = String::new();
    file.take(MAX_RAPL_FILE_BYTES)
        .read_to_string(&mut text)
        .ok()?;
    text.trim().parse::<u64>().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_domain(
        root: &Path,
        name: &str,
        label: &str,
        energy_uj: &str,
        max_range: Option<&str>,
    ) {
        let dir = root.join(name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("name"), format!("{label}\n")).unwrap();
        std::fs::write(dir.join("energy_uj"), format!("{energy_uj}\n")).unwrap();
        if let Some(max_range) = max_range {
            std::fs::write(dir.join("max_energy_range_uj"), format!("{max_range}\n")).unwrap();
        }
    }

    #[test]
    fn multi_socket_sum_and_subdomain_deduplication() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write_domain(
            root,
            "intel-rapl:0",
            "package-0",
            "1000000",
            Some("262143328850"),
        );
        write_domain(
            root,
            "intel-rapl:1",
            "package-1",
            "2000000",
            Some("262143328850"),
        );
        write_domain(
            root,
            "intel-rapl:0:0",
            "core",
            "500000",
            Some("262143328850"),
        );
        write_domain(
            root,
            "intel-rapl:0:1",
            "dram",
            "250000",
            Some("262143328850"),
        );
        write_domain(
            root,
            "intel-rapl-mmio:0",
            "package-0",
            "1000000",
            Some("262143328850"),
        );
        write_domain(root, "intel-rapl:bad", "invalid", "100", None);

        let before = RaplSnapshot::capture_from(root).unwrap();
        assert_eq!(before.domains.len(), 2);
        assert!(before.domains.contains_key("intel-rapl:0"));
        assert!(before.domains.contains_key("intel-rapl:1"));

        std::fs::write(root.join("intel-rapl:0/energy_uj"), "3500000\n").unwrap();
        std::fs::write(root.join("intel-rapl:1/energy_uj"), "3500000\n").unwrap();
        std::fs::write(root.join("intel-rapl:0:0/energy_uj"), "99999999\n").unwrap();
        std::fs::write(root.join("intel-rapl:0:1/energy_uj"), "77777777\n").unwrap();
        std::fs::write(root.join("intel-rapl-mmio:0/energy_uj"), "88888888\n").unwrap();

        let after = RaplSnapshot::capture_from(root).unwrap();
        let energy = before.delta_energy(&after, 8, 8).unwrap();
        assert_eq!(energy.mj, 4_000);

        let amd = tempfile::tempdir().unwrap();
        write_domain(amd.path(), "amd-rapl:0", "package-0", "100000", None);
        write_domain(amd.path(), "amd-rapl:0:0", "core", "50000", None);
        let amd_before = RaplSnapshot::capture_from(amd.path()).unwrap();
        assert_eq!(amd_before.domains.len(), 1);
        std::fs::write(amd.path().join("amd-rapl:0/energy_uj"), "850000\n").unwrap();
        std::fs::write(amd.path().join("amd-rapl:0:0/energy_uj"), "999999\n").unwrap();
        let amd_after = RaplSnapshot::capture_from(amd.path()).unwrap();
        assert_eq!(amd_before.delta_energy(&amd_after, 4, 4).unwrap().mj, 750);
    }

    #[test]
    fn counter_wraparound_across_max_energy_range() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let max_range = 262_143_328_850_u64;
        write_domain(
            root,
            "intel-rapl:0",
            "package-0",
            "262143000000",
            Some(&max_range.to_string()),
        );
        let before = RaplSnapshot::capture_from(root).unwrap();
        std::fs::write(root.join("intel-rapl:0/energy_uj"), "671150\n").unwrap();
        let after = RaplSnapshot::capture_from(root).unwrap();

        // (262_143_328_850 - 262_143_000_000) + 671_150 = 1_000_000 uJ = 1_000 mJ.
        assert_eq!(before.delta_energy(&after, 4, 4).unwrap().mj, 1_000);
        assert_eq!(domain_delta_uj(500, 100, 500), 0);
        assert_eq!(domain_delta_uj(500, 100, 300), 0);
        assert_eq!(domain_delta_uj(500, 500, max_range), 0);
    }

    #[test]
    fn proportional_cpu_core_attribution() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write_domain(root, "intel-rapl:0", "package-0", "1000000", None);
        let before = RaplSnapshot::capture_from(root).unwrap();
        std::fs::write(root.join("intel-rapl:0/energy_uj"), "9000000\n").unwrap();
        let after = RaplSnapshot::capture_from(root).unwrap();

        assert_eq!(before.delta_energy(&after, 2, 8).unwrap().mj, 2_000);
        assert_eq!(before.delta_energy(&after, 16, 8).unwrap().mj, 8_000);
        assert_eq!(before.delta_energy(&after, 0, 0).unwrap().mj, 8_000);
    }

    #[test]
    fn missing_or_unreadable_sysfs_returns_none() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();

        assert!(RaplSnapshot::capture_from(&root.join("absent")).is_none());
        assert!(RaplSnapshot::capture_from(root).is_none());

        write_domain(root, "intel-rapl:0", "package-0", "not-a-number", None);
        assert!(RaplSnapshot::capture_from(root).is_none());

        let missing_leaf = root.join("intel-rapl:1");
        std::fs::create_dir_all(&missing_leaf).unwrap();
        assert!(RaplSnapshot::capture_from(root).is_none());

        // Leaf symlinks must be rejected by O_NOFOLLOW.
        let target = root.join("real_energy");
        std::fs::write(&target, "123456\n").unwrap();
        let sym_dir = root.join("intel-rapl:2");
        std::fs::create_dir_all(&sym_dir).unwrap();
        std::os::unix::fs::symlink(&target, sym_dir.join("energy_uj")).unwrap();
        assert!(RaplSnapshot::capture_from(root).is_none());

        // Directory symlinks (matching real Linux /sys/class/powercap layout) are followed.
        let real_pkg = root.join("devices/intel-rapl:3");
        write_domain(
            &root.join("devices"),
            "intel-rapl:3",
            "package-3",
            "42000",
            None,
        );
        let powercap = root.join("powercap");
        std::fs::create_dir_all(&powercap).unwrap();
        std::os::unix::fs::symlink(&real_pkg, powercap.join("intel-rapl:3")).unwrap();
        let snap = RaplSnapshot::capture_from(&powercap).unwrap();
        assert_eq!(snap.domains.get("intel-rapl:3"), Some(&(42_000, u64::MAX)));

        // Disjoint domains produce no delta.
        let other = tempfile::tempdir().unwrap();
        write_domain(other.path(), "intel-rapl:9", "package-9", "99000", None);
        let other_snap = RaplSnapshot::capture_from(other.path()).unwrap();
        assert!(snap.delta_energy(&other_snap, 1, 1).is_none());
    }
}
