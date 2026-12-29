use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;

use super::*;

fn me() -> (u32, u32) {
    let uid = rustix::process::geteuid().as_raw();
    (uid, rustix::process::getegid().as_raw())
}

/// A directory below one that nobody else can write to, wherever tests put theirs.
struct Place(tempfile::TempDir);

impl Place {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        set(dir.path(), 0o755);
        Self(dir)
    }

    fn file(&self, name: &str, mode: u32) -> PathBuf {
        let path = self.0.path().join(name);
        std::fs::write(&path, "x").unwrap();
        set(&path, mode);
        path
    }
}

fn set(path: &Path, mode: u32) {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

/// What the directories above the temporary one allow is not up to these tests; with the
/// group and the owner of each of them trusted, only what is below counts.
fn trusted() -> (Vec<u32>, Vec<u32>) {
    let (uid, gid) = me();
    let (mut owners, mut groups) = (vec![uid], vec![gid, 0]);
    for part in std::env::temp_dir().ancestors() {
        let meta = std::fs::metadata(part).unwrap();
        owners.push(meta.uid());
        groups.push(meta.gid());
    }
    (owners, groups)
}

#[test]
fn only_what_nobody_else_can_change_is_run() {
    let place = Place::new();
    let (owners, groups) = trusted();
    let good = place.file("good", 0o755);
    assert_eq!(check(&good, &owners, &groups), Ok(()));
    let open = place.file("open", 0o757);
    assert!(
        check(&open, &owners, &groups)
            .unwrap_err()
            .contains("anybody")
    );
    let shared = place.file("shared", 0o775);
    assert_eq!(
        check(&shared, &owners, &groups),
        Ok(()),
        "its group is trusted"
    );
    let (_, gid) = me();
    let others: Vec<u32> = groups.iter().copied().filter(|&g| g != gid).collect();
    assert!(
        check(&shared, &owners, &others)
            .unwrap_err()
            .contains("group")
    );
    let why = check(&good, &[], &groups);
    let (uid, _) = me();
    assert_eq!(
        why.is_ok(),
        uid == 0,
        "it belongs to somebody else: {why:?}"
    );
}

#[test]
fn a_directory_that_anybody_can_write_to_spoils_what_is_in_it() {
    let place = Place::new();
    let (owners, groups) = trusted();
    let file = place.file("plugin", 0o755);
    set(place.0.path(), 0o777);
    assert!(
        check(&file, &owners, &groups)
            .unwrap_err()
            .contains("anybody")
    );
    // Unless nobody can replace what belongs to another there, as in /tmp.
    set(place.0.path(), 0o1777);
    assert_eq!(check(&file, &owners, &groups), Ok(()));
}

#[test]
fn links_are_followed_and_both_ways_are_checked() {
    let place = Place::new();
    let (owners, groups) = trusted();
    let bad = place.file("bad", 0o757);
    let link = place.0.path().join("link");
    std::os::unix::fs::symlink(&bad, &link).unwrap();
    assert!(
        check(&link, &owners, &groups)
            .unwrap_err()
            .contains("anybody")
    );
}

#[test]
fn only_a_file_at_an_absolute_path_is_run_and_its_scripts_count_too() {
    let place = Place::new();
    let (owners, groups) = trusted();
    let file = place.file("interpreter", 0o755);
    let script = place.file("script", 0o666);
    assert!(check(Path::new("interpreter"), &owners, &groups).is_err());
    assert!(check(place.0.path(), &owners, &groups).is_err());
    assert!(check(&place.0.path().join("absent"), &owners, &groups).is_err());
    let command = |args: &[&Path]| -> Vec<String> {
        let all = std::iter::once(file.as_path()).chain(args.iter().copied());
        all.map(|p| p.display().to_string()).collect()
    };
    assert_eq!(check_command(&command(&[]), &owners, &groups), Ok(()));
    let with = command(&[script.as_path()]);
    assert!(
        check_command(&with, &owners, &groups)
            .unwrap_err()
            .contains("script")
    );
    assert!(check_command(&[], &owners, &groups).is_err());
}
