use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};

use super::*;

#[test]
#[ignore = "owner=DEFERRED_EXTERNAL(GIT_CHECKOUT_FIXTURES) requires two existing read-only checkout paths, one clean and one dirty"]
fn git_uses_tracked_bytes_only_and_rejects_dirty_work() {
    let clean = std::env::var_os("PURR_TEST_CLEAN_GIT").unwrap();
    let dirty = std::env::var_os("PURR_TEST_DIRTY_GIT").unwrap();
    let here = Path::new(&clean);
    let clean = source::snapshot(here, "git", None).unwrap();
    assert!(clean.commit.is_some());
    let copy = tempfile::tempdir().unwrap();
    let other = source::snapshot(here, "git", Some(copy.path())).unwrap();
    assert_eq!(clean.digest, other.digest);
    assert!(!copy.path().join(".git").exists());
    let refused = source::snapshot(Path::new(&dirty), "git", None);
    assert!(refused.err().unwrap().to_string().contains("dirty"));
}

#[test]
fn directory_input_is_a_verified_copy_in_stable_order() {
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join("src");
    fs::create_dir(&path).unwrap();
    fs::write(path.join("z"), b"end").unwrap();
    fs::create_dir(path.join("dir")).unwrap();
    fs::write(path.join("dir/a"), b"a").unwrap();
    let digest = || {
        source::snapshot(home.path(), "dir:src", None)
            .unwrap()
            .digest
    };
    let initial = digest();
    let copy = tempfile::tempdir().unwrap();
    let check = source::snapshot(home.path(), "dir:src", Some(copy.path())).unwrap();
    assert_eq!(check.digest, initial);
    fs::write(copy.path().join("dir/a"), b"changed").unwrap();
    assert_eq!(digest(), initial);
    fs::set_permissions(path.join("z"), fs::Permissions::from_mode(0o700)).unwrap();
    assert_ne!(digest(), initial);
    fs::set_permissions(path.join("z"), fs::Permissions::from_mode(0o600)).unwrap();
    fs::rename(path.join("z"), path.join("b")).unwrap();
    assert_ne!(digest(), initial);
    symlink("b", path.join("link")).unwrap();
    for input in ["dir:src", "dir:../", "dir:/", "dir:missing", "git"] {
        assert!(
            source::snapshot(home.path(), input, None).is_err(),
            "{input}"
        );
    }
}

#[test]
fn changing_an_argument_resource_or_environment_changes_the_key() {
    let home = tempfile::tempdir().unwrap();
    fs::create_dir(home.path().join("src")).unwrap();
    fs::create_dir(home.path().join(".purr")).unwrap();
    fs::write(home.path().join("src/file"), "hello").unwrap();
    let key = |env: &[u8], args: &[&str], cpus: u32| {
        let mut set = Settings::default();
        set.cache = Some("dir:src".into());
        set.cache_context = Some("test-toolchain".into());
        let mut spec = JobSpec {
            cwd: home.path().display().to_string(),
            tied: true,
            argv: args.iter().map(ToString::to_string).collect(),
            ..JobSpec::default()
        };
        spec.stdio.stdout = Some(".purr/slurm-%j.out".into());
        spec.res.cpus_per_task = Some(cpus);
        let mut script = b"#!/bin/sh\nexec 'true'\n".to_vec();
        prepare(&set, &mut spec, &mut script, &mut env.to_vec()).unwrap();
        spec.content_key().unwrap().to_owned()
    };
    let first = key(b"A=1\0B=secret\0", &["a", "b"], 1);
    assert_eq!(key(b"B=secret\0A=1\0", &["a", "b"], 1), first);
    assert_ne!(key(b"A=1\0B=secret\0", &["a b"], 1), first);
    assert_ne!(key(b"A=1\0B=secret\0", &["a", "b"], 2), first);
    assert_ne!(key(b"A=2\0B=secret\0", &["a", "b"], 1), first);
    assert!(canonical_environment(&mut b"A=1\0A=2\0".to_vec()).is_err());
}
