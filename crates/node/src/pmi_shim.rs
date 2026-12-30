// GUARDRAIL-ALLOW(DESIGN-PARSE-DONT-VALIDATE): owner=T17.2.2 reason=boundary OS environment slice inspection for LD_LIBRARY_PATH and PMI_FD
//! Clean-room discovery and `LD_LIBRARY_PATH` injection for Purr's PMI shim libraries
//! (`libpmi.so` / `libpmi2.so`).
//!
//! Checks `PURR_PMI_LIB_DIR` first and then `<exe_dir>/../lib/purr/pmi`. When a valid
//! directory is present, prepends it to `LD_LIBRARY_PATH` for PMI-1 / PMI-2 steps without
//! clobbering any user-supplied entries.

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

/// Environment variable overriding the directory containing Purr's `libpmi`/`libpmi2` shims.
pub const ENV_DIR_VAR: &str = "PURR_PMI_LIB_DIR";

/// Relative suffix resolved from `<exe_dir>/..` when [`ENV_DIR_VAR`] is unset or invalid.
const RELATIVE_SHIM_SUBDIR: &str = "lib/purr/pmi";

/// Returns `true` if a task environment represents a socket-backed PMI-1 or PMI-2 step
/// rather than a PMIx or non-MPI step.
#[must_use]
pub fn is_pmi_step(has_pmi_fd: bool, mpi_type: Option<&[u8]>) -> bool {
    if !has_pmi_fd {
        return false;
    }
    !mpi_type.is_some_and(|raw| {
        raw.eq_ignore_ascii_case(b"pmix")
            || raw
                .get(..5)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"pmix."))
            || raw
                .get(..5)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"pmix_"))
    })
}

/// Resolves Purr's PMI shim directory from an explicit override or `<exe_dir>/../lib/purr/pmi`.
#[must_use]
pub fn discover_from(explicit: Option<&OsStr>, exe_path: Option<&Path>) -> Option<PathBuf> {
    if let Some(raw) = explicit.filter(|s| !s.is_empty()) {
        let path = PathBuf::from(raw);
        if path.is_dir() {
            return Some(path);
        }
    }
    let exe = exe_path?;
    let candidate = exe.parent()?.parent()?.join(RELATIVE_SHIM_SUBDIR);
    candidate.is_dir().then_some(candidate)
}

/// Discovers Purr's PMI shim directory from the current process environment and executable path.
#[must_use]
pub fn discover() -> Option<PathBuf> {
    discover_from(
        std::env::var_os(ENV_DIR_VAR).as_deref(),
        std::env::current_exe().ok().as_deref(),
    )
}

/// Discovers Purr's PMI shim directory for a spawned task, honoring the node daemon's
/// `PURR_PMI_LIB_DIR`, then `<exe_dir>/../lib/purr/pmi`, and finally a task-supplied
/// `PURR_PMI_LIB_DIR` directory if present.
pub(crate) fn discover_for_task(task_explicit: Option<&[u8]>) -> Option<PathBuf> {
    if let Some(found) = discover() {
        return Some(found);
    }
    let raw = task_explicit.filter(|bytes| !bytes.is_empty())?;
    let path = PathBuf::from(OsStr::from_bytes(raw));
    path.is_dir().then_some(path)
}

/// Prepends `shim_dir` to an optional `:`-separated `LD_LIBRARY_PATH` byte slice without
/// clobbering existing entries or duplicating `shim_dir` if already listed.
#[must_use]
pub fn prepend_ld_library_path(existing: Option<&[u8]>, shim_dir: &Path) -> Vec<u8> {
    let dir_bytes = shim_dir.as_os_str().as_bytes();
    if dir_bytes.is_empty() {
        return existing.unwrap_or_default().to_vec();
    }
    let Some(current) = existing.filter(|bytes| !bytes.is_empty()) else {
        return dir_bytes.to_vec();
    };
    if current
        .split(|&b| b == b':')
        .any(|entry| entry == dir_bytes)
    {
        return current.to_vec();
    }
    let mut combined = Vec::with_capacity((dir_bytes.len() + 1 + current.len()).min(1 << 20));
    combined.extend_from_slice(dir_bytes);
    combined.push(b':');
    combined.extend_from_slice(current);
    combined
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::env::Env;

    #[test]
    fn discovers_explicit_and_relative_shim_directories() {
        let dir = tempfile::tempdir();
        assert!(dir.is_ok(), "tempdir failed");
        let Ok(dir) = dir else {
            return;
        };
        let explicit = dir.path().join("custom_pmi");
        assert!(std::fs::create_dir_all(&explicit).is_ok());
        let missing = dir.path().join("missing");

        assert_eq!(
            discover_from(Some(explicit.as_os_str()), None),
            Some(explicit.clone())
        );

        let prefix = dir.path().join("opt/purr");
        let bin_exe = prefix.join("bin/purr");
        let relative = prefix.join("lib/purr/pmi");
        assert!(std::fs::create_dir_all(&relative).is_ok());

        // Missing explicit override falls back to `<exe_dir>/../lib/purr/pmi`.
        assert_eq!(
            discover_from(Some(missing.as_os_str()), Some(&bin_exe)),
            Some(relative.clone())
        );
        assert_eq!(discover_from(None, Some(&bin_exe)), Some(relative));
        assert_eq!(
            discover_from(Some(explicit.as_os_str()), Some(&bin_exe)),
            Some(explicit)
        );
        assert_eq!(
            discover_from(None, Some(Path::new("/nonexistent/bin/purr"))),
            None
        );
    }

    #[test]
    fn prepends_without_clobbering_or_duplicating() {
        let shim = Path::new("/opt/purr/lib/purr/pmi");
        assert_eq!(
            prepend_ld_library_path(None, shim),
            b"/opt/purr/lib/purr/pmi"
        );
        assert_eq!(
            prepend_ld_library_path(Some(b""), shim),
            b"/opt/purr/lib/purr/pmi"
        );
        assert_eq!(
            prepend_ld_library_path(Some(b"/user/lib:/other"), shim),
            b"/opt/purr/lib/purr/pmi:/user/lib:/other"
        );
        assert_eq!(
            prepend_ld_library_path(Some(b"/user/lib:/opt/purr/lib/purr/pmi:/other"), shim),
            b"/user/lib:/opt/purr/lib/purr/pmi:/other"
        );
    }

    #[test]
    fn env_strings_injects_only_for_pmi_steps() {
        let dir = tempfile::tempdir();
        assert!(dir.is_ok(), "tempdir failed");
        let Ok(dir) = dir else {
            return;
        };
        let shim = dir.path().join("pmi");
        assert!(std::fs::create_dir_all(&shim).is_ok());

        let mut env = Env::default();
        env.set(ENV_DIR_VAR, shim.as_os_str().as_bytes());
        env.set("LD_LIBRARY_PATH", b"/custom/lib");
        let (non_pmi, _) = env.strings(["LD_LIBRARY_PATH"]);
        assert!(
            non_pmi
                .iter()
                .any(|s| s.as_bytes() == b"LD_LIBRARY_PATH=/custom/lib")
        );

        env.set("PMI_FD", b"7");
        env.set("SLURM_MPI_TYPE", b"pmi2");
        let (pmi, [ld_idx]) = env.strings(["LD_LIBRARY_PATH"]);
        let want = format!("LD_LIBRARY_PATH={}:/custom/lib", shim.display());
        assert_eq!(
            ld_idx
                .and_then(|i| pmi.get(i))
                .map(std::ffi::CString::as_bytes),
            Some(want.as_bytes())
        );

        env.set("SLURM_MPI_TYPE", b"pmix_v4");
        let (pmix, _) = env.strings(["LD_LIBRARY_PATH"]);
        assert!(
            pmix.iter()
                .any(|s| s.as_bytes() == b"LD_LIBRARY_PATH=/custom/lib")
        );

        // Also injects when LD_LIBRARY_PATH was previously unset.
        env.set("SLURM_MPI_TYPE", b"pmi2");
        env.unset("LD_LIBRARY_PATH");
        let (added, [added_idx]) = env.strings(["LD_LIBRARY_PATH"]);
        let want_added = format!("LD_LIBRARY_PATH={}", shim.display());
        assert_eq!(
            added_idx
                .and_then(|i| added.get(i))
                .map(std::ffi::CString::as_bytes),
            Some(want_added.as_bytes())
        );
    }
}
