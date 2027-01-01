//! Apply the mode after each fixture has finished writing its own settings.

use std::fs;
use std::io::{ErrorKind, Write};
use std::path::Path;

use purr_core::cluster::CommitMode;

pub(super) fn configure(path: &Path) {
    if let Ok(value) = std::env::var("PURR_TEST_COMMIT_MODE") {
        let mode = CommitMode::parse(&value).expect("valid test CommitMode");
        install(path, mode);
    }
}

pub(super) fn install(path: &Path, mode: CommitMode) {
    let settings = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == ErrorKind::NotFound => String::new(),
        Err(error) => panic!("reading {}: {error}", path.display()),
    };
    for line in settings.lines() {
        if let Some((key, value)) = line.split_once('=')
            && key.trim().eq_ignore_ascii_case("CommitMode")
        {
            assert_eq!(CommitMode::parse(value.trim()), Some(mode), "{line}");
            return;
        }
    }
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .unwrap();
    if !settings.is_empty() && !settings.ends_with('\n') {
        writeln!(file).unwrap();
    }
    writeln!(file, "CommitMode={}", mode.name()).unwrap();
}
