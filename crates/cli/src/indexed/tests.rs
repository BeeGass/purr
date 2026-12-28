use std::io::{Seek, SeekFrom, Write};
use std::os::unix::fs::{PermissionsExt, symlink};

use purr_core::ids::JobId;

use super::format::{Entry, Header, MAX_LINE, severity};
use super::read::Scan;
use super::*;
use crate::args::Args;

fn header() -> Header {
    Header {
        identity: Identity {
            cluster: "lab".into(),
            run: Run {
                job: JobId(42),
                attempt: 2,
            },
            started: Time(1234),
        },
        step: 3,
        nodes: vec!["n0".into(), "n1".into()],
    }
}

fn select(words: &[&str]) -> Selection {
    let args = Args::read(
        "logs",
        "rank= node= step= severity= stream= grep= raw:",
        words.iter().map(ToString::to_string).collect(),
        &[],
    )
    .unwrap();
    Selection::parse(&args).unwrap().unwrap()
}

#[test]
fn each_stream_keeps_its_tail_and_an_index_skips_other_ranks() {
    let home = tempfile::tempdir().unwrap();
    let h = header();
    let mut writer = Capture::create(home.path(), &h, false).unwrap();
    writer.record("n1", 3, true, b"[ERROR] dis").unwrap();
    writer
        .record("n0", 0, false, b"info: hello\nnext\n")
        .unwrap();
    let mut seen = Scan::default();
    let mut out = Vec::new();
    let pick = select(&[
        "--rank=3",
        "--severity",
        "error",
        "--grep",
        "disk [0-9]+$",
        "--raw",
    ]);
    seen.read(home.path(), &h.identity, &pick, false, &mut out)
        .unwrap();
    assert_eq!(out, b"");
    writer.record("n1", 3, true, b"k 9\nfatal:\xff").unwrap();
    writer.finish().unwrap();
    // Damage to an unselected payload is only discovered by a query that reads it.
    let dir = h.identity.directory(home.path(), false).unwrap();
    let mut file = OpenOptions::new()
        .write(true)
        .open(dir.join("3.data"))
        .unwrap();
    file.write_all(b"X").unwrap();
    for _ in 0..2 {
        seen.read(home.path(), &h.identity, &pick, true, &mut out)
            .unwrap();
    }
    assert_eq!(out, b"[ERROR] disk 9\n");
    let mut all = Scan::default();
    assert!(
        all.read(
            home.path(),
            &h.identity,
            &Selection::default(),
            true,
            &mut out
        )
        .is_err()
    );
    let mut only = Scan::default();
    let pick = select(&["--severity=critical", "--raw"]);
    let mut out = Vec::new();
    only.read(home.path(), &h.identity, &pick, true, &mut out)
        .unwrap();
    assert_eq!(out, b"fatal:\xff");
}

#[test]
fn interrupted_captures_and_corrupt_or_truncated_indexes_are_detected() {
    let home = tempfile::tempdir().unwrap();
    let h = header();
    let mut writer = Capture::create(home.path(), &h, false).unwrap();
    writer.record("n0", 0, false, b"first\n").unwrap();
    let dir = h.identity.directory(home.path(), false).unwrap();
    let checked = || {
        Scan::default().read(
            home.path(),
            &h.identity,
            &Selection::default(),
            true,
            &mut io::sink(),
        )
    };
    assert!(checked().is_err());
    writer.finish().unwrap();
    checked().unwrap();
    let path = dir.join("3.idx");
    let mut file = OpenOptions::new().write(true).open(path).unwrap();
    let size = file.metadata().unwrap().len();
    file.set_len(size - 1).unwrap();
    assert!(checked().is_err());
    file.seek(SeekFrom::Start(8)).unwrap();
    file.write_all(&u32::MAX.to_le_bytes()).unwrap();
    assert!(checked().is_err());

    let mut row = Entry {
        len: 1,
        ..Entry::default()
    }
    .encode();
    assert!(Entry::decode(&row, 1).is_err());
    row[16] ^= 1;
    assert!(Entry::decode(&row, 0).is_err());
}

#[test]
fn private_logs_cannot_be_replaced_or_read_through_a_link() {
    let home = tempfile::tempdir().unwrap();
    let mut h = header();
    Capture::create(home.path(), &h, false)
        .unwrap()
        .finish()
        .unwrap();
    assert!(Capture::create(home.path(), &h, false).is_err());
    let dir = h.identity.directory(home.path(), false).unwrap();
    symlink(dir.join("3.data"), dir.join("4.data")).unwrap();
    assert!(open(&dir, 4, "data", false).is_err());
    fs::set_permissions(dir.join("3.idx"), fs::Permissions::from_mode(0o644)).unwrap();
    assert!(open(&dir, 3, "idx", false).is_err());
    h.identity.run.attempt += 1;
    assert!(h.identity.directory(home.path(), false).is_err());
    h.identity.cluster = "../sibling".into();
    assert!(h.identity.directory(home.path(), true).is_err());
}

#[test]
fn long_lines_are_bounded_and_raw_output_is_lossless() {
    let home = tempfile::tempdir().unwrap();
    let h = header();
    let mut writer = Capture::create(home.path(), &h, false).unwrap();
    let data = vec![b'a'; MAX_LINE * 2 + 19];
    writer.record("n1", 0, false, &data).unwrap();
    writer.finish().unwrap();
    let mut out = Vec::new();
    Scan::default()
        .read(
            home.path(),
            &h.identity,
            &select(&["--raw"]),
            true,
            &mut out,
        )
        .unwrap();
    assert_eq!(out.len(), data.len());
    assert_eq!(out, data);
    assert_eq!(severity(b"  [Warning] hello"), 4);
    assert_eq!(severity(b"error_count=9"), 0);
}
