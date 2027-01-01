//! Command symlink table shared by `purr links` and Linux node daemon startup.

use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

/// Command names linked to the `purr` binary.
pub(crate) const LINKS: &[&str] = &[
    "purr",
    "sacct",
    "sacctmgr",
    "salloc",
    "sattach",
    "sbatch",
    "sbcast",
    "scancel",
    "scontrol",
    "scrontab",
    "sdebug",
    "sdiag",
    "sinfo",
    // For `slurmd -C` and `-G`, which say what a machine that runs jobs has.
    #[cfg(target_os = "linux")]
    "slurmd",
    #[cfg(target_os = "linux")]
    "slurmrestd",
    "sprio",
    "squeue",
    "sreport",
    "sshare",
    "srun",
    "sstat",
    "strigger",
];

/// Creates links to `target` in `dir`, one for each command in [`LINKS`]. Files that are not
/// links are left alone and are an error: they may be another installation's commands.
pub(crate) fn link_commands_to(dir: &Path, target: &Path) -> io::Result<()> {
    let own = std::fs::metadata(target)?;
    std::fs::create_dir_all(dir)?;
    for name in LINKS {
        let link = dir.join(name);
        match std::fs::symlink_metadata(&link) {
            // The binary itself, where it was installed.
            Ok(meta) if (meta.dev(), meta.ino()) == (own.dev(), own.ino()) => continue,
            Ok(meta) if meta.is_symlink() => std::fs::remove_file(&link)?,
            Ok(_) => {
                let why = format!("{} exists and is not a link", link.display());
                return Err(io::Error::other(why));
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        std::os::unix::fs::symlink(target, &link)?;
    }
    Ok(())
}
