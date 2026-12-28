//! Filter the short index first. Read the payload of a line only if the metadata
//! matched. Follow uses one job subscription and looks for new local index entries.

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, BufReader, ErrorKind, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::Duration;

use purr_core::job::Job;
use regex_lite::{Regex, RegexBuilder};

use super::format::{Entry, Header, LEVELS, WIDTH, level};
use super::{Identity, invalid, open, state_home};
use crate::args::Args;
use crate::ctl::{Controller, Target};
use crate::{Stop, follow, text};

const CMD: &str = "purr logs";
const PAUSE: Duration = Duration::from_millis(200);
const MISSING: &str =
    "no indexed output here for this job and step (start srun with --indexed-logs)";

#[derive(Default)]
pub(crate) struct Selection {
    rank: Option<u32>,
    step: Option<u32>,
    node: Option<Vec<String>>,
    err: Option<bool>,
    severity: Option<u8>,
    grep: Option<Regex>,
    raw: bool,
    follow: bool,
}

impl Selection {
    pub(crate) fn parse(args: &Args) -> Result<Option<Self>, Stop> {
        let specific = [
            "indexed", "step", "rank", "node", "stream", "severity", "grep", "raw",
        ];
        if !specific.iter().any(|key| args.has(key)) {
            return Ok(None);
        }
        let number = |key| {
            args.get(key)
                .map(|value| {
                    value.parse().map_err(|_| {
                        Stop::error(CMD, format!("--{key} needs a nonnegative integer"))
                    })
                })
                .transpose()
        };
        let mut err = match args.get("stream") {
            None | Some("both") => None,
            Some("stdout") => Some(false),
            Some("stderr") => Some(true),
            Some(_) => return Err(Stop::error(CMD, "--stream takes stdout, stderr or both")),
        };
        if args.has("error") {
            if args.has("stream") && err != Some(true) {
                return Err(Stop::error(CMD, "--error conflicts with --stream"));
            }
            err = Some(true);
        }
        let node = args
            .get("node")
            .map(crate::glob::nodes)
            .transpose()
            .map_err(|why| Stop::error(CMD, why))?;
        let severity = args
            .get("severity")
            .map(|name| {
                level(name.as_bytes()).ok_or_else(|| {
                    Stop::error(CMD, format!("--severity takes {}", LEVELS.join(", ")))
                })
            })
            .transpose()?;
        let grep = args
            .get("grep")
            .map(|pattern| {
                if pattern.len() > 4096 {
                    return Err(Stop::error(CMD, "--grep pattern exceeds 4096 bytes"));
                }
                RegexBuilder::new(pattern)
                    .size_limit(1 << 20)
                    .build()
                    .map_err(|e| {
                        Stop::error(CMD, format!("invalid --grep regular expression: {e}"))
                    })
            })
            .transpose()?;
        Ok(Some(Self {
            rank: number("rank")?,
            step: number("step")?,
            node,
            err,
            severity,
            grep,
            raw: args.has("raw"),
            follow: args.has("follow"),
        }))
    }

    fn accepts(&self, entry: Entry, node: &str) -> bool {
        self.rank.is_none_or(|r| r == entry.rank)
            && self.err.is_none_or(|err| err == entry.err)
            && self.severity.is_none_or(|level| level == entry.severity)
            && self
                .node
                .as_deref()
                .is_none_or(|names| crate::glob::any(names, node))
    }

    fn print(
        &self,
        step: u32,
        node: &str,
        entry: Entry,
        line: &[u8],
        out: &mut impl Write,
    ) -> io::Result<()> {
        if let Some(regex) = &self.grep {
            let text = line.strip_suffix(b"\n").unwrap_or(line);
            let text = text.strip_suffix(b"\r").unwrap_or(text);
            if !regex.is_match(&String::from_utf8_lossy(text)) {
                return Ok(());
            }
        }
        if !self.raw {
            let stream = if entry.err { "stderr" } else { "stdout" };
            let severity = LEVELS[usize::from(entry.severity)];
            write!(
                out,
                "[step={step} rank={} node={} {stream} {severity}] ",
                entry.rank,
                text::safe(node)
            )?;
        }
        out.write_all(line)?;
        if !self.raw && !line.ends_with(b"\n") {
            out.write_all(b"\n")?;
        }
        Ok(())
    }

    pub(crate) fn show(
        &self,
        ctl: Controller,
        home: &Target,
        job: &Job,
        cluster: &str,
    ) -> io::Result<()> {
        let base = state_home()?;
        let id = job.id;
        let mut run = job.start.map(|started| Identity {
            cluster: cluster.to_owned(),
            run: job.run(),
            started,
        });
        let mut over = job.end.is_some();
        let (tx, changes) = mpsc::channel();
        if self.follow && !over {
            let home = home.clone();
            let cluster = cluster.to_owned();
            std::thread::Builder::new().spawn(move || {
                let found = |info: &purr_core::msg::RunInfo| {
                    let identity = Identity {
                        cluster: info.cluster.clone(),
                        run: info.run,
                        started: info.started,
                    };
                    // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort channel send; receiver may have exited early
                    let _ = tx.send(Update::Started(identity));
                };
                // A short job can finish between the first query and the watch.
                let ended = |_: purr_core::ids::JobId, job: Option<&Job>| {
                    if let Some(job) = job
                        && let Some(started) = job.start
                    {
                        let identity = Identity {
                            cluster: cluster.clone(),
                            run: job.run(),
                            started,
                        };
                        // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort channel send; receiver may have exited early
                        let _ = tx.send(Update::Started(identity));
                    }
                };
                let done = follow::with_starts(ctl, &|| home.try_connect(), [id], ended, found);
                // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort channel send; receiver may have exited early
                let _ = tx.send(Update::Done(
                    done.map_err(|e| io::Error::other(e.to_string())),
                ));
            })?;
        }
        let mut seen = Scan::default();
        let mut stdout = io::stdout().lock();
        // The controller may hear of the last task before the client has flushed its output.
        let mut grace = 10;
        loop {
            let strict = over && (!self.follow || grace == 0);
            if let Some(run) = &run {
                seen.read(&base, run, self, strict, &mut stdout)?;
                stdout.flush()?;
            }
            let complete = !seen.steps.is_empty() && seen.steps.values().all(|s| s.sealed);
            if complete && (self.step.is_some() || over) {
                return Ok(());
            }
            if !self.follow || strict || over && run.is_none() {
                return if seen.steps.is_empty() {
                    Err(invalid(MISSING))
                } else {
                    Ok(())
                };
            }
            if over {
                grace -= 1;
                std::thread::sleep(PAUSE);
                continue;
            }
            match changes.recv_timeout(PAUSE) {
                Ok(Update::Done(done)) => {
                    done?;
                    over = true;
                }
                Ok(Update::Started(identity)) => {
                    if run.as_ref().is_some_and(|current| current != &identity) {
                        seen = Scan::default();
                    }
                    run = Some(identity);
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(invalid("the job watcher stopped"));
                }
            }
        }
    }
}

enum Update {
    Started(Identity),
    Done(io::Result<()>),
}

#[derive(Default)]
pub(super) struct Scan {
    steps: BTreeMap<u32, Cursor>,
}

impl Scan {
    pub(super) fn read(
        &mut self,
        base: &Path,
        run: &Identity,
        select: &Selection,
        strict: bool,
        out: &mut impl Write,
    ) -> io::Result<()> {
        let dir = match run.directory(base, false) {
            Ok(path) => path,
            Err(e) if e.kind() == ErrorKind::NotFound && self.steps.is_empty() => return Ok(()),
            Err(e) => return Err(e),
        };
        for entry in fs::read_dir(&dir)? {
            let name = entry?.file_name();
            let Some(number) = name.to_str().and_then(|n| n.strip_suffix(".idx")) else {
                continue;
            };
            let step = number
                .parse::<u32>()
                .map_err(|_| invalid("invalid step log name"))?;
            if number != step.to_string() {
                return Err(invalid("invalid step log name"));
            }
            if select.step.is_none_or(|s| s == step) {
                self.steps.entry(step).or_default();
            }
        }
        for (&step, cursor) in &mut self.steps {
            if cursor.sealed {
                continue;
            }
            let result = cursor.read(&dir, run, step, select, out);
            match result {
                Err(e) if !strict && e.kind() == ErrorKind::UnexpectedEof => {}
                Err(e) => return Err(e),
                Ok(()) if strict && !cursor.sealed => {
                    return Err(invalid("the indexed step log is incomplete"));
                }
                Ok(()) => {}
            }
        }
        Ok(())
    }
}

/// Keep offsets, not a pair of open descriptors for every step in a long batch run.
#[derive(Default)]
struct Cursor {
    index: u64,
    data: u64,
    sealed: bool,
}

impl Cursor {
    fn read(
        &mut self,
        dir: &Path,
        job: &Identity,
        step: u32,
        select: &Selection,
        out: &mut impl Write,
    ) -> io::Result<()> {
        let mut index = BufReader::new(open(dir, step, "idx", false)?);
        let header = Header::read(&mut index, job, step)?;
        if self.index == 0 {
            self.index = index.stream_position()?;
        } else {
            index.seek(SeekFrom::Start(self.index))?;
        }
        let data = open(dir, step, "data", false)?;
        let end = index.get_ref().metadata()?.len();
        let size = data.metadata()?.len();
        let mut data = BufReader::new(data);
        let mut position = 0;
        if self.index > end || self.data > size {
            return Err(invalid("step log was shortened"));
        }
        let mut row = [0; WIDTH];
        let mut bytes = Vec::new();
        while self.index < end {
            index.read_exact(&mut row)?;
            let entry = Entry::decode(&row, self.data)?;
            let next = self
                .data
                .checked_add(u64::from(entry.len))
                .filter(|n| *n <= size)
                .ok_or_else(|| invalid("step log payload was truncated"))?;
            if entry.len == 0 {
                if self.index + WIDTH as u64 != end || size != self.data {
                    return Err(invalid("invalid end of step log"));
                }
                self.sealed = true;
                return Ok(());
            }
            let node = header
                .nodes
                .get(entry.node as usize)
                .ok_or_else(|| invalid("invalid node in step log"))?;
            if select.accepts(entry, node) {
                bytes.resize(entry.len as usize, 0);
                if position != entry.offset {
                    data.seek(SeekFrom::Start(entry.offset))?;
                }
                data.read_exact(&mut bytes)?;
                position = next;
                if crc32c::crc32c(&bytes) != entry.crc {
                    return Err(invalid("corrupt step log payload"));
                }
                select.print(step, node, entry, &bytes, out)?;
            }
            self.index += WIDTH as u64;
            self.data = next;
        }
        Ok(())
    }
}
