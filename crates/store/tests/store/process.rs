//! Real processes: one that is killed while it commits, one whose disk stops taking writes.

use std::env;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use purr_store::{Commits, Options, Store};
use tempfile::tempdir;

use crate::world::*;

const DIR: &str = "PURR_STORE_CHILD";
const BIG: &str = "PURR_STORE_CHILD_BIG";
/// It acknowledges what the kernel has.
const EARLY: &str = "PURR_STORE_CHILD_EARLY";

/// What the child says it is about to commit: the number of the commit and its content.
/// A process that is killed leaves this behind, unlike its memory.
fn oracle_add(path: &Path, number: usize, commit: &Commit) {
    let entry = postcard::to_stdvec(&(number, commit)).expect("encodes");
    let mut framed = (entry.len() as u32).to_le_bytes().to_vec();
    framed.extend(entry);
    let file = fs::OpenOptions::new().create(true).append(true).open(path);
    file.and_then(|mut f| f.write_all(&framed)).expect("writes");
}

/// What the notes say, and how long they are without the last one if that was cut short.
fn oracle(path: &Path) -> (Vec<Commit>, u64) {
    let data = fs::read(path).unwrap_or_default();
    let mut rest = &data[..];
    let mut log = Vec::new();
    while let Some((len, tail)) = rest.split_first_chunk::<4>() {
        let Some((entry, tail)) = tail.split_at_checked(u32::from_le_bytes(*len) as usize) else {
            break;
        };
        let (number, commit): (usize, Commit) = postcard::from_bytes(entry).expect("decodes");
        log.truncate(number - 1);
        log.push(commit);
        rest = tail;
    }
    (log, (data.len() - rest.len()) as u64)
}

/// Not a test of its own: the process that the others start and stop.
#[test]
fn writer_process() {
    let Some(dir) = env::var_os(DIR).map(PathBuf::from) else {
        return;
    };
    let big = env::var_os(BIG).is_some();
    let notes = dir.with_extension("oracle");
    let options = Options {
        sync: true,
        // With large blobs the log has to grow until a write fails.
        snapshot_after: if big { u64::MAX } else { 2000 },
    };
    let early = env::var_os(EARLY).is_some();
    let memory = dir.with_extension("memory");
    fs::create_dir_all(&memory).expect("a directory");
    let commits_are = Commits {
        front: early.then_some(memory.as_path()),
        ..Commits::default()
    };
    let (mut store, state) =
        Store::open_as(&dir, options, false, None, commits_are, || ()).expect("opens");
    let (mut log, whole) = oracle(&notes);
    if whole < notes.metadata().map_or(0, |m| m.len()) {
        // The kernel stops a write between two pages when the process is killed.
        cut(&notes, whole);
    }
    // The last ones may not have made it into the store.
    log.truncate(commits(&store));
    let seed = log.len() as u64 * 31 + 1;
    let mut world = World::resume(state, log, seed, &mut store);
    let started = Instant::now();
    // It never outlives a test that fails to stop it.
    while started.elapsed() < Duration::from_secs(60) {
        if big {
            let size = 8192 + world.log.len();
            store.put_blob(&vec![b'x'; size]);
        }
        world.advance(&mut store);
        oracle_add(&notes, world.log.len() + 1, &world.pending);
        world.commit(&mut store);
        if early {
            while store.written() < world.log.len() as u64 {
                thread::yield_now();
            }
        } else {
            wait(&store, world.log.len() as u64);
        }
        println!("ack {}", world.log.len());
        std::io::stdout().flush().expect("flushes");
        store.maybe_snapshot(&world.state);
    }
}

fn child(dir: &Path, limit: &str) -> Command {
    let mut command = Command::new("sh");
    let script = format!("trap '' XFSZ; ulimit -c 0; {limit} exec \"$0\" \"$@\"");
    command
        .args(["-c", &script])
        .arg(env::current_exe().expect("this test"))
        .args(["--exact", "process::writer_process", "--nocapture"])
        .env(DIR, dir)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
}

fn ack(line: &str) -> Option<usize> {
    line.strip_prefix("ack ")?.trim().parse().ok()
}

/// Kills the process when the test is over, however it ends.
struct Kill(Child);

impl Drop for Kill {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn killed_at_any_moment_it_keeps_what_it_acknowledged() {
    if quietly("process::killed_at_any_moment_it_keeps_what_it_acknowledged") {
        kill_often(None);
    }
}

/// It need not be on disk for that: the kernel has it, and outlives the process.
#[test]
fn killed_at_any_moment_it_keeps_what_it_acknowledged_early() {
    if quietly("process::killed_at_any_moment_it_keeps_what_it_acknowledged_early") {
        kill_often(Some(EARLY));
    }
}

fn kill_often(how: Option<&str>) {
    let base = tempdir().expect("a directory");
    let dir = base.path().join("state");
    let mut rng = Rng(17);
    let mut held = 0;
    for _ in 0..12 {
        let mut process = Kill(
            child(&dir, "")
                .envs(how.map(|how| (how, "1")))
                .stderr(Stdio::null())
                .spawn()
                .expect("starts"),
        );
        let stdout = process.0.stdout.take().expect("piped");
        let mut lines = BufReader::new(stdout).lines();
        let target = held + 1 + rng.below(40) as usize;
        let mut acked = lines
            .by_ref()
            .filter_map(|l| ack(&l.expect("reads")))
            .find(|&n| n >= target)
            .expect("the child runs until it is stopped");
        // Land anywhere within a commit or a snapshot.
        thread::sleep(Duration::from_micros(rng.below(3000)));
        process.0.kill().expect("kills");
        process.0.wait().expect("waits");
        acked = lines
            .filter_map(|l| ack(&l.expect("reads")))
            .fold(acked, usize::max);
        let (log, _) = oracle(&dir.with_extension("oracle"));
        held = assert_prefix(&dir, &log, acked);
    }
    assert!(held > 12);
}

#[test]
fn a_write_that_fails_aborts_and_loses_nothing_acknowledged() {
    if !quietly("process::a_write_that_fails_aborts_and_loses_nothing_acknowledged") {
        return;
    }
    let base = tempdir().expect("a directory");
    let dir = base.path().join("state");
    // Writes beyond the file size limit fail like writes to a full disk.
    let out = child(&dir, "ulimit -f 256;")
        .env(BIG, "1")
        .output()
        .expect("runs");
    let said = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.signal(), Some(6), "not aborted: {said}");
    assert!(
        said.contains("cannot write") && said.contains("aborting"),
        "{said}"
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let acked = stdout.lines().filter_map(ack).max().expect("some commits");
    assert!(acked > 3, "{acked}");
    let (log, _) = oracle(&dir.with_extension("oracle"));
    assert_prefix(&dir, &log, acked);
}
