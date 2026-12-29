//! Who may write what a daemon is about to run: a plugin, or the script of one.

use std::os::unix::fs::MetadataExt;
use std::path::Path;

#[cfg(test)]
mod tests;

/// Whether `path` may be run on behalf of `owners`, root being one of them in any case. It and
/// every directory above it have to belong to one of them, and nobody else may write to them:
/// a group only if it is one of `groups`, everybody only to a directory in which nobody can
/// remove or rename what is another's (the sticky bit).
pub fn check(path: &Path, owners: &[u32], groups: &[u32]) -> Result<(), String> {
    let said = |part: &Path, what: &str| Err(format!("{} {what}", part.display()));
    if !path.is_absolute() {
        return said(path, "is not an absolute path");
    }
    let resolved = path
        .canonicalize()
        .map_err(|e| format!("{}: {e}", path.display()))?;
    if !resolved.is_file() {
        return said(path, "is not a file");
    }
    // As written and as it leads: whoever can change a link on the way chooses what runs.
    for chain in [path, &resolved] {
        for part in chain.ancestors() {
            let meta =
                std::fs::symlink_metadata(part).map_err(|e| format!("{}: {e}", part.display()))?;
            if meta.uid() != 0 && !owners.contains(&meta.uid()) {
                return said(part, "belongs to another user");
            }
            // A link has no rights of its own.
            if meta.is_symlink() {
                continue;
            }
            let (mode, sticky) = (meta.mode(), meta.is_dir() && meta.mode() & 0o1000 != 0);
            if mode & 0o002 != 0 && !sticky {
                return said(part, "can be written to by anybody");
            }
            if mode & 0o020 != 0 && !groups.contains(&meta.gid()) && !sticky {
                return said(part, "can be written to by its group");
            }
        }
    }
    Ok(())
}

/// Checks a program with its arguments: the program, and every argument that names a file,
/// such as the script of an interpreter.
pub fn check_command(command: &[String], owners: &[u32], groups: &[u32]) -> Result<(), String> {
    let Some((program, args)) = command.split_first() else {
        return Err("no program is named".to_owned());
    };
    check(Path::new(program), owners, groups)?;
    args.iter()
        .map(Path::new)
        .filter(|a| a.is_absolute() && a.is_file())
        .try_for_each(|a| check(a, owners, groups))
}
