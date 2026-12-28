use std::os::unix::fs::MetadataExt;

use super::*;

fn spec(path: &Path, size: u64) -> FileSpec {
    FileSpec {
        path: path.display().to_string(),
        mode: 0o750,
        size,
        ..FileSpec::default()
    }
}

fn names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

#[test]
fn a_corrupt_layer_never_replaces_a_verified_one() {
    let dir = tempfile::tempdir().unwrap();
    let digest = "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824";
    let path = dir.path().join(digest);
    let mut spec = spec(&path, 5);
    spec.force = true;
    spec.mode = 0o400;
    let mut args = arguments(&spec);
    args.push(digest.into());
    accept(&args, &mut &b"hello"[..]).unwrap();
    for bad in [&b"other"[..], b"hell", b"hello!", b""] {
        assert!(accept(&args, &mut &bad[..]).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"hello");
        assert_eq!(names(dir.path()), [digest]);
    }
}

#[test]
fn the_arguments_say_the_same_again() {
    let spec = FileSpec {
        path: "/a b/c,d".into(),
        mode: 0o4755,
        size: 1 << 40,
        times: Some((-1, 1_700_000_000_123_456_789)),
        force: true,
        make_dir: false,
        ..FileSpec::default()
    };
    assert_eq!(parsed(&arguments(&spec)), Some(spec));
    assert_eq!(parsed(&["x".into()]), None);
}

#[test]
fn a_file_appears_whole_and_only_if_it_may() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("program");
    write(&spec(&path, 5), &mut &b"hello"[..]).unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), b"hello");
    assert_eq!(path.metadata().unwrap().mode() & 0o7777, 0o750);
    // What is there is not replaced unless asked for.
    let refused = write(&spec(&path, 3), &mut &b"new"[..]).unwrap_err();
    assert_eq!(words(&refused), "File exists");
    let forced = FileSpec {
        force: true,
        times: Some((1_000_000_000, 2_000_000_000)),
        ..spec(&path, 3)
    };
    write(&forced, &mut &b"new"[..]).unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), b"new");
    assert_eq!(path.metadata().unwrap().mtime(), 2);
    // Cut short or too long, nothing changes and nothing stays behind.
    for content in [&b"ne"[..], b"newer"] {
        let cut = write(&forced, &mut &content[..]).unwrap_err();
        assert_eq!(words(&cut), "the transfer was cut short");
    }
    assert_eq!(std::fs::read(&path).unwrap(), b"new");
    assert_eq!(names(dir.path()), ["program"]);
}

#[test]
fn a_directory_is_made_only_where_it_is_asked_for() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("libs/one.so");
    let missing = write(&spec(&path, 0), &mut io::empty()).unwrap_err();
    assert_eq!(words(&missing), "No such file or directory");
    let made = FileSpec {
        make_dir: true,
        ..spec(&path, 0)
    };
    write(&made, &mut io::empty()).unwrap();
    let longest = "x".repeat(255);
    write(&spec(&dir.path().join(&longest), 0), &mut io::empty()).unwrap();
    let ends = [
        path.display().to_string(),
        format!("{}/", dir.path().join("libs").display()),
        format!("{}/", dir.path().display()),
    ];
    assert_eq!(discard(&ends), 0);
    assert_eq!(
        names(dir.path()),
        [longest.as_str()],
        "what is not empty stays"
    );
}
