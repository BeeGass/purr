//! Node-side burst-buffer hook execution and failure fencing (`T6.2.3.2`).
//!
//! Validates absolute hook paths, executes stage-in/stage-out/teardown commands
//! without shell interpolation, and fences teardown after stage-out failure.

use std::io;
use std::path::Path;
use std::process::Command;

use purr_core::ids::JobId;

/// Hook phase executed on a compute node for burst-buffer storage.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HookPhase {
    /// Stage input data before launching job tasks.
    StageIn,
    /// Stage output data after job exit.
    StageOut,
    /// Tear down transient storage reservation.
    Teardown,
}

impl HookPhase {
    const fn as_arg(self) -> &'static str {
        match self {
            Self::StageIn => "stage-in",
            Self::StageOut => "stage-out",
            Self::Teardown => "teardown",
        }
    }
}

/// Validates and runs one burst-buffer hook, refusing relative paths and unsafe teardown.
///
/// # Errors
///
/// Returns an [`io::Error`] if `program` is not an absolute path, if automatic teardown is
/// requested after stage-out failure without `force`, or if spawning/executing the hook fails.
pub fn run_hook(
    program: &Path,
    phase: HookPhase,
    job: JobId,
    pool: &str,
    stage_out_failed: bool,
    force: bool,
) -> io::Result<()> {
    if !program.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "burst-buffer hook path must be absolute",
        ));
    }
    if phase == HookPhase::Teardown && stage_out_failed && !force {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "refusing automatic burst-buffer teardown after stage-out failure",
        ));
    }
    let status = Command::new(program)
        .arg(phase.as_arg())
        .arg(job.0.to_string())
        .arg(pool)
        .status()?;
    if !status.success() {
        return Err(io::Error::other(format!(
            "burst-buffer {} hook exited with {status}",
            phase.as_arg()
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hook_rejects_relative_path_and_fences_failed_stage_out_teardown() {
        assert_eq!(
            run_hook(
                Path::new("relative.sh"),
                HookPhase::StageIn,
                JobId(1),
                "nvme",
                false,
                false
            )
            .unwrap_err()
            .kind(),
            io::ErrorKind::InvalidInput
        );
        assert_eq!(
            run_hook(
                Path::new("/usr/bin/true"),
                HookPhase::Teardown,
                JobId(1),
                "nvme",
                true,
                false
            )
            .unwrap_err()
            .kind(),
            io::ErrorKind::PermissionDenied
        );
        // Operator force override allows teardown.
        assert!(
            run_hook(
                Path::new("/usr/bin/true"),
                HookPhase::Teardown,
                JobId(1),
                "nvme",
                true,
                true
            )
            .is_ok()
        );
    }
}
