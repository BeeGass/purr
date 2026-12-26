//! Which commit is checked out in a directory, read from the files that git keeps.

use std::path::{Path, PathBuf};

/// The id of the commit that is checked out around `dir`, if there is a checkout.
pub(crate) fn head(dir: &Path) -> Option<String> {
    let (git, common) = dir.ancestors().find_map(repository)?;
    let head = read(&git.join("HEAD"))?;
    let Some(branch) = head.strip_prefix("ref:") else {
        return commit(&head);
    };
    let branch = branch.trim();
    let loose = read(&git.join(branch)).or_else(|| read(&common.join(branch)));
    if let Some(loose) = loose {
        return commit(&loose);
    }
    let packed = read(&common.join("packed-refs"))?;
    packed.lines().find_map(|line| {
        let (id, of) = line.split_once(' ')?;
        commit(id).filter(|_| of == branch)
    })
}

/// The directory with the `HEAD` of a checkout, and the one with its branches.
fn repository(dir: &Path) -> Option<(PathBuf, PathBuf)> {
    let dot = dir.join(".git");
    let git = if dot.is_dir() {
        dot
    } else {
        // A worktree or a submodule has a file that says where.
        dir.join(read(&dot)?.strip_prefix("gitdir:")?.trim())
    };
    let common = read(&git.join("commondir"));
    let common = common.map_or_else(|| git.clone(), |c| git.join(c));
    Some((git, common))
}

/// What is in a file, without the blank at its end.
fn read(path: &Path) -> Option<String> {
    // Anything but a file could keep us waiting.
    let text = path
        .is_file()
        .then(|| std::fs::read_to_string(path).ok())??;
    Some(text.trim_end().to_owned())
}

/// The text, if it is the id of a commit.
fn commit(text: &str) -> Option<String> {
    let whole = matches!(text.len(), 40 | 64) && text.bytes().all(|b| b.is_ascii_hexdigit());
    whole.then(|| text.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: &str = "0123456789012345678901234567890123456789";
    const B: &str = "abcdefabcdefabcdefabcdefabcdefabcdefabcd";

    fn file(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, format!("{text}\n")).unwrap();
    }

    #[test]
    fn the_commit_is_found_however_git_keeps_it() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("repo");
        let git = root.join(".git");
        let deep = root.join("src/deep");
        std::fs::create_dir_all(&deep).unwrap();

        file(&git.join("HEAD"), "ref: refs/heads/main");
        assert_eq!(head(&deep), None, "no commit yet");
        file(
            &git.join("packed-refs"),
            &format!("# pack-refs\n{B} refs/heads/other\n{A} refs/heads/main\n^{B}"),
        );
        assert_eq!(head(&deep).as_deref(), Some(A));
        // What is not packed counts.
        file(&git.join("refs/heads/main"), B);
        assert_eq!(head(&deep).as_deref(), Some(B));
        // Detached.
        file(&git.join("HEAD"), A);
        assert_eq!(head(&root).as_deref(), Some(A));

        // A worktree elsewhere, which keeps its branches with the repository.
        let tree = dir.path().join("tree");
        let own = git.join("worktrees/tree");
        file(&tree.join(".git"), &format!("gitdir: {}", own.display()));
        file(&own.join("commondir"), "../..");
        file(&own.join("HEAD"), "ref: refs/heads/main");
        assert_eq!(head(&tree).as_deref(), Some(B));
    }

    #[test]
    fn only_ids_are_taken() {
        let dir = tempfile::tempdir().unwrap();
        file(&dir.path().join(".git/HEAD"), "ref: ../secret");
        file(&dir.path().join("secret"), "password");
        assert_eq!(head(dir.path()), None);
        assert_eq!(commit(&A[1..]), None);
        assert_eq!(commit(&"g".repeat(40)), None);
    }
}
