//! Keeps commits where the end of this process does not reach them, before the disk has them.
//!
//! In `crash` and `fast`, the controller can acknowledge a complete prefix in its runtime
//! directory. Only the same store instance on the same boot may recover those files.
//! A copy or a new boot starts from the persistent log alone.
//!
//! The files are used in turn: once the disk has everything in one, it is written to anew.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, Write};
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use crate::format::{Frames, HEAD, HEADER, Kind, Next, header, le64, note, random, seal};
use crate::writer::PREFIX;

pub(crate) mod binding;
use binding::Binding;

/// The other file is used once one is this long.
const LIMIT: u64 = 64 << 10;

#[derive(Debug)]
struct Half {
    file: File,
    salt: u32,
    len: u64,
    /// The last commit in it.
    last: u64,
}

/// The two files of an open store.
#[derive(Debug)]
pub(crate) struct Front {
    store: PathBuf,
    binding: Binding,
    halves: [Half; 2],
    /// The one that is being written to.
    at: usize,
}

impl Front {
    /// Makes empty files in `dir`. What was in them has to be on disk.
    pub(crate) fn open(store: &Path, dir: &Path) -> io::Result<Self> {
        let binding = Binding::new(store, dir)?;
        let half = |i| {
            let salt = u32::from_le_bytes(random()?);
            let mut file = File::options()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(binding.path(i))?;
            file.write_all(&header(Kind::Front, binding.number(i), salt))?;
            Ok::<_, io::Error>(Half {
                file,
                salt,
                len: HEADER as u64,
                last: 0,
            })
        };
        let halves = [half(0)?, half(1)?];
        binding.publish(store)?;
        Ok(Self {
            store: store.to_owned(),
            binding,
            halves,
            at: 0,
        })
    }

    /// Called only after the writer has made every submitted commit durable.
    pub(crate) fn retire(&self) -> io::Result<()> {
        self.binding.retire(&self.store)
    }

    /// Keeps a commit, which is [`PREFIX`] free bytes and its records. False if it cannot be
    /// kept: then the disk has to be waited for.
    pub(crate) fn keep(&mut self, commit: &mut [u8], ticket: u64, durable: u64) -> bool {
        let other = 1 - self.at;
        if self.halves[self.at].len >= LIMIT && self.halves[other].last <= durable {
            let half = &mut self.halves[other];
            if half.file.set_len(HEADER as u64).is_err() {
                return false;
            }
            half.len = HEADER as u64;
            self.at = other;
        }
        let half = &mut self.halves[self.at];
        commit[HEAD..HEAD + 8].copy_from_slice(&ticket.to_le_bytes());
        commit[HEAD + 8..PREFIX].copy_from_slice(&ticket.to_le_bytes());
        seal(commit, half.salt);
        // What a failed attempt leaves is written over by the next.
        if half.file.write_all_at(commit, half.len).is_err() {
            return false;
        }
        half.len += commit.len() as u64;
        half.last = ticket;
        true
    }
}

/// What a store that ended found no time to put into its log.
#[derive(Debug, Default)]
pub(crate) struct Left {
    binding: Option<(PathBuf, Binding)>,
    version: u32,
    /// The records of each commit.
    commits: BTreeMap<u64, Vec<u8>>,
}

impl Left {
    /// What there is for the store in `store`.
    pub(crate) fn read(store: &Path) -> io::Result<Self> {
        let Some(binding) = Binding::read(store)? else {
            return Ok(Self::default());
        };
        let mut left = Self::default();
        if !binding.belongs_to(store)? {
            // A snapshot owns its local marker, never the referenced files.
            left.binding = Some((store.to_owned(), binding));
            return Ok(left);
        }
        for half in 0..2 {
            let mut frames = Frames::open(&binding.path(half), Kind::Front, binding.number(half))
                .map_err(io::Error::other)?;
            if half != 0 && frames.version != left.version {
                return Err(io::Error::other("runtime log versions disagree"));
            }
            left.version = frames.version;
            loop {
                match frames.next()? {
                    Next::End => break,
                    Next::Bad(at) => {
                        // A killed writer may leave a partial last frame. Never treat damage
                        // in front of another complete commit as an ordinary end of file.
                        let file = crate::format::OpenFile::open(binding.path(half))?;
                        if crate::recover::intact_after(&file, at, frames.salt)? {
                            return Err(io::Error::other(
                                "damaged runtime log before a valid commit",
                            ));
                        }
                        break;
                    }
                    Next::Frame(_) => {
                        let records = frames
                            .body
                            .get(PREFIX - HEAD..)
                            .ok_or_else(|| io::Error::other("short runtime commit"))?;
                        let ticket = le64(&frames.body);
                        if ticket == 0
                            || ticket != le64(&frames.body[8..])
                            || left.commits.insert(ticket, records.to_vec()).is_some()
                        {
                            return Err(io::Error::other("invalid or duplicate runtime ticket"));
                        }
                    }
                }
            }
        }
        left.binding = Some((store.to_owned(), binding));
        Ok(left)
    }

    /// Compares it with the commits `first` to `last` of the log. If another program has gone on
    /// with the log since, as an older one that knows nothing of this, this is worth nothing.
    pub(crate) fn compare(&mut self, first: u64, last: u64, records: &[u8]) {
        let here = self.commits.range(first..=last);
        if here.clone().count() as u64 != last - first + 1 {
            return;
        }
        let mut rest = Some(records);
        for (_, commit) in here {
            rest = rest.and_then(|rest| rest.strip_prefix(commit.as_slice()));
        }
        if rest != Some(&[]) {
            note(format_args!(
                "the log went on without the last commits of a crash, which are dropped"
            ));
            self.commits.clear();
        }
    }

    /// Refuse to retire an unmatched suffix. The writer can leave gaps only
    /// behind the durable prefix, never among acknowledged runtime-only records.
    pub(crate) fn recoverable(&self, last: u64, version: u32) -> io::Result<Option<Vec<u8>>> {
        let body = self.after(last, version);
        let end = body.as_ref().map_or(last, |b| le64(&b[8..]));
        if self.commits.last_key_value().is_some_and(|(&n, _)| n > end) {
            return Err(io::Error::other(
                "noncontiguous or incompatible runtime log",
            ));
        }
        Ok(body)
    }

    /// The body of the log frame with everything that follows commit `last`.
    pub(crate) fn after(&self, last: u64, version: u32) -> Option<Vec<u8>> {
        let mut body = vec![0; PREFIX - HEAD];
        let mut upto = last;
        for (&ticket, records) in self.commits.range(last + 1..) {
            if ticket != upto + 1 {
                break;
            }
            body.extend_from_slice(records);
            upto = ticket;
        }
        body[..8].copy_from_slice(&(last + 1).to_le_bytes());
        body[8..16].copy_from_slice(&upto.to_le_bytes());
        (upto > last && version == self.version).then_some(body)
    }

    /// Removes the files, once the log has what was in them.
    pub(crate) fn remove(&self) -> io::Result<()> {
        self.binding
            .as_ref()
            .map_or(Ok(()), |(store, binding)| binding.retire(store))
    }
}

#[cfg(test)]
mod tests {
    use std::fmt::Write as _;
    use std::process::{Command, Stdio};

    use std::sync::mpsc;

    use purr_core::event::{Event, NameKind};

    use super::*;
    use crate::format::VERSION;
    use crate::{Commits, Options, Store};

    /// `a_gap_mixes_two_pasts` in the Lean model: what follows a commit that could not be kept is
    /// not kept either, until the disk has everything before it.
    #[test]
    fn nothing_is_kept_behind_a_gap() {
        let base = tempfile::tempdir().unwrap();
        let (go, held) = mpsc::channel::<()>();
        let commits = Commits {
            front: Some(base.path()),
            ..Commits::default()
        };
        let notify = move || held.recv().unwrap_or_default();
        let dir = base.path().join("state");
        let (mut store, _) =
            Store::open_as(&dir, Options::default(), false, None, commits, notify).unwrap();
        // It goes before the store does, which waits for its writer, if an assertion fails.
        let go = go;
        let commit = |store: &mut Store| {
            store.append(&Event::Named(NameKind::Gres, vec!["x".into()]));
            store.commit()
        };
        let file = |store: &mut Store, mut other: File| {
            let front = store.front.as_mut().unwrap();
            std::mem::swap(&mut front.halves[front.at].file, &mut other);
            other
        };
        assert_eq!((commit(&mut store), store.written()), (1, 1));
        while store.durable() < 1 {
            std::thread::yield_now();
        }
        // The writer is held here, so the disk does not get any further.
        let whole = file(&mut store, File::open("/dev/null").unwrap());
        assert_eq!((commit(&mut store), store.written()), (2, 1));
        file(&mut store, whole);
        assert_eq!((commit(&mut store), store.written()), (3, 1));
        let left = Left::read(&dir).unwrap();
        assert!(left.commits.keys().all(|&n| n == 1), "{left:?}");
        drop(go);
        while store.durable() < 3 {
            std::thread::yield_now();
        }
        assert_eq!((commit(&mut store), store.written()), (4, 4));
    }

    #[test]
    fn torn_tail_and_damaged_interior_are_distinct() {
        let dir = tempfile::tempdir().unwrap();
        let mut front = Front::open(dir.path(), dir.path()).unwrap();
        let mut frame = [0; PREFIX + 8];
        assert!(front.keep(&mut frame, 1, 0));
        assert!(front.keep(&mut frame, 2, 0));
        let file = &front.halves[0].file;
        let first = HEADER as u64;
        file.write_all_at(&[0xff], first).unwrap();
        assert!(Left::read(dir.path()).is_err());
        file.write_all_at(&[(frame.len() - HEAD) as u8], first)
            .unwrap();
        file.set_len(first + frame.len() as u64 * 2 - 3).unwrap();
        let left = Left::read(dir.path()).unwrap();
        assert_eq!(left.commits.keys().copied().collect::<Vec<_>>(), [1]);
        let mut left = left;
        left.commits.insert(3, vec![]);
        assert!(left.recoverable(0, VERSION).is_err());
        assert!(left.recoverable(2, VERSION).unwrap().is_some());
    }

    /// Enough to try many orders, and the same ones each time.
    struct Dice(u64);

    impl Dice {
        fn below(&mut self, n: u64) -> u64 {
            self.0 = self
                .0
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            (self.0 >> 33) % n
        }
    }

    #[test]
    fn keeping_and_starting_match_the_lean_model() {
        let (mut inputs, mut outputs) = (String::new(), String::new());
        for flags in 0..8 {
            let (owned, intact, current) = (flags & 1, (flags >> 1) & 1, (flags >> 2) & 1);
            let source = tempfile::tempdir().unwrap();
            let copy = tempfile::tempdir().unwrap();
            let memory = tempfile::tempdir().unwrap();
            let mut front = Front::open(source.path(), memory.path()).unwrap();
            assert!(front.keep(&mut [0; PREFIX + 1], 2, 1));
            let path = front.binding.path(0);
            if intact == 0 {
                front.halves[0].file.set_len(0).unwrap();
            }
            let dir = if owned == 1 {
                source.path()
            } else {
                std::fs::copy(source.path().join("front"), copy.path().join("front")).unwrap();
                copy.path()
            };
            let observed = Left::read(dir);
            if current == 0 {
                Binding::new(dir, memory.path())
                    .unwrap()
                    .publish(dir)
                    .unwrap();
            }
            let result = match observed {
                Ok(left) => {
                    let recovered = left
                        .recoverable(1, VERSION)
                        .unwrap()
                        .map_or(1, |b| le64(&b[8..]));
                    assert_eq!(left.remove().is_ok(), current == 1);
                    recovered.to_string()
                }
                Err(_) => "-".to_owned(),
            };
            writeln!(inputs, "front-recovery {owned} {intact} {current} 1 1 2").unwrap();
            writeln!(outputs, "{result} {}", u8::from(!path.exists())).unwrap();
            assert_eq!(path.exists(), flags != 7);
        }
        let base = tempfile::tempdir().unwrap();
        let mut dice = Dice(5);
        for _ in 0..40 {
            let mut front = Front::open(base.path(), base.path()).unwrap();
            let (mut durable, mut steps, mut shown) = (0, Vec::new(), String::new());
            for ticket in 1..=60 {
                durable += dice.below(ticket - durable);
                let size = PREFIX + dice.below(30_000) as usize;
                assert!(front.keep(&mut vec![7; size], ticket, durable));
                let now = &front.halves[front.at];
                steps.push((durable, size));
                write!(shown, "{}:{}:{} ", front.at, now.len, now.last).unwrap();
                assert!(now.file.metadata().unwrap().len() >= now.len);

                // What the disk does not have is there, which is `Good.whole`.
                let left = Left::read(base.path()).unwrap();
                let after = left
                    .after(durable, VERSION)
                    .map_or(durable, |b| le64(&b[8..]));
                assert_eq!(after, ticket);
            }
            front.retire().unwrap();
            let list = |values: Vec<u64>| {
                let values: Vec<String> = values.iter().map(u64::to_string).collect();
                format!("{} {}", values.len(), values.join(" "))
            };
            let (durables, sizes) = steps.iter().map(|&(d, s)| (d, s as u64)).unzip();
            let (durables, sizes) = (list(durables), list(sizes));
            writeln!(inputs, "front-files {LIMIT} {durables} {sizes}").unwrap();
            writeln!(outputs, "{}", shown.trim_end()).unwrap();

            let mut commits = BTreeMap::new();
            for ticket in 1..12 {
                if dice.below(4) > 0 {
                    commits.insert(ticket, vec![ticket as u8]);
                }
            }
            let kept: Vec<u64> = commits.keys().copied().collect();
            let left = Left {
                version: VERSION,
                commits,
                ..Left::default()
            };
            for last in 0..12 {
                let upto = left.after(last, VERSION).map_or(last, |b| le64(&b[8..]));
                writeln!(inputs, "front-start {last} {}", list(kept.clone())).unwrap();
                writeln!(outputs, "{upto}").unwrap();
            }
        }
        if let Some(program) = std::env::var_os("PURR_CONFORM") {
            let mut process = Command::new(program)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            let mut stdin = process.stdin.take().unwrap();
            let writer = std::thread::spawn(move || stdin.write_all(inputs.as_bytes()).unwrap());
            let output = process.wait_with_output().unwrap();
            writer.join().unwrap();
            assert!(output.status.success());
            assert_eq!(String::from_utf8(output.stdout).unwrap(), outputs);
        }
    }
}
