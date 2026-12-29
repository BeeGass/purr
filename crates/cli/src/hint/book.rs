//! What was looked up and said, so that neither happens more than once a day for the same work.
//! It is a small file of the user's cache.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use purr_core::time::Time;

use crate::text;

/// In milliseconds.
const DAY: i64 = 86_400_000;

/// What is known of one work: the jobs of a cluster with one name.
struct Entry {
    /// When a note was last shown, and when it was last looked for.
    told: i64,
    looked: i64,
    /// What was asked for then.
    asked: String,
    cluster: String,
    name: String,
}

/// The file and what it says.
pub(super) struct Book {
    path: PathBuf,
    entries: Vec<Entry>,
}

/// `told`, `looked`, what was asked, the cluster and the name, between tabs.
fn entry(line: &str) -> Option<Entry> {
    let mut fields = line.splitn(5, '\t');
    Some(Entry {
        told: fields.next()?.parse().ok()?,
        looked: fields.next()?.parse().ok()?,
        asked: fields.next()?.to_owned(),
        cluster: fields.next()?.to_owned(),
        name: fields.next()?.to_owned(),
    })
}

impl Book {
    /// The book of the user; `None` if there is no place for it.
    pub(super) fn open() -> Option<Self> {
        let var = |name: &str| std::env::var_os(name).filter(|v| !v.is_empty());
        let cache = var("XDG_CACHE_HOME")
            .map(PathBuf::from)
            .or_else(|| var("HOME").map(|home| Path::new(&home).join(".cache")))?;
        Some(Self::read(cache.join("purr/hints")))
    }

    pub(super) fn read(path: PathBuf) -> Self {
        let said = std::fs::read_to_string(&path).unwrap_or_default();
        let entries = said.lines().filter_map(entry).collect();
        Self { path, entries }
    }

    fn find(&self, cluster: &str, name: &str) -> Option<usize> {
        let name = text::safe(name);
        let of = |e: &Entry| e.cluster == cluster && e.name == name;
        self.entries.iter().position(of)
    }

    /// Whether to look: a note was not shown within the last day, and it was not looked for
    /// with this request either.
    pub(super) fn due(&self, cluster: &str, name: &str, asked: &str, now: Time) -> bool {
        self.find(cluster, name).is_none_or(|i| {
            let e = &self.entries[i];
            now.0 - e.told >= DAY && (now.0 - e.looked >= DAY || e.asked != asked)
        })
    }

    pub(super) fn looked(&mut self, cluster: &str, name: &str, asked: &str, now: Time) {
        if let Some(i) = self.find(cluster, name) {
            let e = &mut self.entries[i];
            (e.looked, e.asked) = (now.0, asked.to_owned());
        } else {
            self.entries.push(Entry {
                told: 0,
                looked: now.0,
                asked: asked.to_owned(),
                cluster: cluster.to_owned(),
                name: text::safe(name).into_owned(),
            });
        }
        self.write(now);
    }

    pub(super) fn told(&mut self, cluster: &str, name: &str, now: Time) {
        if let Some(i) = self.find(cluster, name) {
            self.entries[i].told = now.0;
            self.write(now);
        }
    }

    /// Writes what is not yet a day old. A cache that cannot be written costs only that the
    /// note may come again.
    fn write(&self, now: Time) {
        let mut out = String::new();
        let young = |e: &&Entry| now.0 - e.looked.max(e.told) < DAY;
        for e in self.entries.iter().filter(young) {
            let Entry {
                told,
                looked,
                asked,
                cluster,
                name,
            } = e;
            let _ = writeln!(out, "{told}\t{looked}\t{asked}\t{cluster}\t{name}");
        }
        let Some(dir) = self.path.parent() else {
            return;
        };
        // Put in place as a whole, as two submissions may write at once.
        let new = dir.join(format!("hints.{}", std::process::id()));
        let written = std::fs::create_dir_all(dir)
            .and_then(|()| std::fs::write(&new, out))
            .and_then(|()| std::fs::rename(&new, &self.path));
        if written.is_err() {
            // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort temp file cleanup after failed cache write
            let _ = std::fs::remove_file(new);
        }
    }
}
