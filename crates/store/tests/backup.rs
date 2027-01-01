//! Copies must only recover their own persistent log, including on the same boot.
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::path::Path;
use std::time::{Duration, Instant};

use purr_core::event::{Event, NameKind};
use purr_store::{Commits, Options, Store};

fn commit(store: &mut Store, name: &str) {
    store.append(&Event::Named(NameKind::Gres, vec![name.into()]));
    let ticket = store.commit();
    let start = Instant::now();
    while store.durable() < ticket {
        assert!(start.elapsed() < Duration::from_secs(5));
        std::thread::yield_now();
    }
}

fn open(
    dir: &Path,
    runtime: Option<&Path>,
) -> Result<(Store, Vec<String>), purr_store::StoreError> {
    let mode = Commits {
        front: runtime,
        ..Commits::default()
    };
    let (store, state) = Store::open_as(dir, Options::default(), false, None, mode, || {})?;
    Ok((store, state.gres_names))
}

fn image(dir: &Path) -> std::io::Result<BTreeMap<OsString, Vec<u8>>> {
    fs::read_dir(dir)?
        .map(|entry| {
            let entry = entry?;
            Ok((entry.file_name(), fs::read(entry.path())?))
        })
        .collect()
}

fn restore(
    runtime: &Path,
    early: bool,
    copy_early: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let root = tempfile::tempdir()?;
    let dir = root.path().join("source");
    let copy = root.path().join("backup");
    let (mut source, _) = open(&dir, early.then_some(runtime))?;
    commit(&mut source, "at-backup");
    fs::create_dir(&copy)?;
    for (name, contents) in image(&dir)? {
        fs::write(copy.join(name), contents)?;
    }
    commit(&mut source, "after-backup");
    let before = image(runtime)?;
    let (mut restored, names) = open(&copy, copy_early.then_some(runtime))?;
    assert_eq!(names, ["at-backup"]);
    assert_eq!(restored.durable(), 1);
    commit(&mut restored, "copy-only");
    for (file, data) in &before {
        assert_eq!(&fs::read(runtime.join(file))?, data);
    }
    drop(restored);
    assert_eq!(image(runtime)?, before);
    commit(&mut source, "original-only");
    drop(source);
    assert_eq!(
        open(&dir, None)?.1,
        ["at-backup", "after-backup", "original-only"]
    );
    assert_eq!(open(&copy, None)?.1, ["at-backup", "copy-only"]);
    Ok(())
}

#[test]
fn restoring_a_snapshot_never_borrows_runtime_files() {
    for early in [false, true] {
        for copy_early in [false, true] {
            let runtime = tempfile::tempdir().unwrap();
            restore(runtime.path(), early, copy_early).unwrap();
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
fn restore_on_the_same_host_with_memory_backed_runtime() {
    let runtime = tempfile::tempdir_in("/dev/shm").unwrap();
    restore(runtime.path(), true, false).unwrap();
}
