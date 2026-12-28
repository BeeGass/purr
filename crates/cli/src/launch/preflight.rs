//! Explicit local checks. They must have no side effects on user streams.

use super::{Settings, directory_of};
use rustix::fs::{Access, access};
use std::path::Path;

fn executable(path: &Path) -> bool {
    path.is_file() && access(path, Access::EXEC_OK).is_ok()
}

pub(super) fn check(
    set: &Settings,
    cwd: &Path,
    name: Option<&str>,
    program: Option<&str>,
) -> Result<(), String> {
    if !cwd.is_dir() || access(cwd, Access::EXEC_OK).is_err() {
        return Err(format!(
            "{} is not an accessible working directory",
            cwd.display()
        ));
    }
    let user = purr_sys::user::by_uid(rustix::process::getuid().as_raw()).map(|u| u.name);
    for path in [&set.stdout, &set.stderr].into_iter().flatten() {
        let directory = if path.contains('/') {
            let dir = directory_of(path, user.as_deref(), name).ok_or_else(|| {
                format!("cannot resolve output directory for {path} before scheduling")
            })?;
            cwd.join(dir)
        } else {
            cwd.to_owned()
        };
        if !directory.is_dir() || access(&directory, Access::WRITE_OK | Access::EXEC_OK).is_err() {
            return Err(format!(
                "{} is not an accessible output directory",
                directory.display()
            ));
        }
        let output = cwd.join(path);
        if !path.contains('%')
            && output.exists()
            && (output.is_dir() || access(&output, Access::WRITE_OK).is_err())
        {
            return Err(format!(
                "{} is not a writable output file",
                output.display()
            ));
        }
    }
    if let Some(input) = &set.stdin
        && !matches!(input.as_str(), "none" | "all" | "0" | "/dev/null")
    {
        let path = cwd.join(input);
        if !path.is_file() || access(&path, Access::READ_OK).is_err() {
            return Err(format!("{} is not a readable input file", path.display()));
        }
    }
    if let Some(command) = program {
        let exists = if command.contains('/') {
            executable(&cwd.join(command))
        } else {
            let path = std::env::var_os("PATH").unwrap_or_default();
            std::env::split_paths(&path).any(|p| executable(&cwd.join(p).join(command)))
        };
        if !exists {
            return Err(format!(
                "{command} is missing or not executable on the submission host"
            ));
        }
    }
    Ok(())
}
