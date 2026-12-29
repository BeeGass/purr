//! A bounded attempt recorder. Read clocks only while enabled. Never
//! retain arguments, hook output, credentials, or collective payloads.

use std::collections::BTreeMap;
use std::io::Read;
use std::path::Path;
use std::time::Instant;

use purr_core::job::StepId;
use purr_core::time::Time;
use purr_core::trace::{Interval, Kind, PER_NODE, Toolkits, Trace, Version};
use sha2::{Digest, Sha256};

use super::now;

#[derive(Clone, Copy)]
pub(super) struct Mark(Time, Instant);

impl Mark {
    pub(super) fn elapsed_ms(self) -> u64 {
        self.1.elapsed().as_millis().min(u128::from(u64::MAX)) as u64
    }
}

struct Fence {
    serial: u32,
    group: Vec<u32>,
    id: StepId,
    since: Mark,
    watch: Instant,
    warned: bool,
}

#[derive(Default)]
struct Active {
    trace: Trace,
    prolog: Option<Mark>,
    running: BTreeMap<u32, (StepId, Mark)>,
    fences: Vec<Fence>,
}

#[derive(Default)]
pub(super) struct Phases(Option<Box<Active>>, Option<Box<Trace>>);

impl Phases {
    pub(super) fn new(enabled: bool, script: Option<&[u8]>) -> Self {
        Self(
            enabled.then(|| {
                Box::new(Active {
                    trace: Self::inventory(script),
                    ..Active::default()
                })
            }),
            None,
        )
    }

    fn inventory(script: Option<&[u8]>) -> Trace {
        let mut trace = Trace {
            script_sha256: script.map(|s| Sha256::digest(s).into()),
            ..Trace::default()
        };
        let tools = toolkits(Path::new("/"));
        if tools != Toolkits::default() {
            trace.tools.insert(0, tools);
        }
        trace
    }

    pub(super) fn for_job(enabled: bool, audit: bool, script: Option<&[u8]>) -> Self {
        if audit && !enabled {
            Self(None, Some(Box::new(Self::inventory(script))))
        } else {
            Self::new(enabled, script)
        }
    }

    pub(super) fn mark(&self) -> Option<Mark> {
        self.0.as_ref().map(|_| Mark(now(), Instant::now()))
    }

    pub(super) fn complete(
        &mut self,
        mark: Option<Mark>,
        kind: Kind,
        step: Option<StepId>,
        ok: bool,
    ) {
        if let (Some(r), Some(Mark(at, start))) = (&mut self.0, mark) {
            let us = start.elapsed().as_micros() as u64;
            r.trace.record(
                Interval {
                    kind,
                    rank: None,
                    step,
                    at,
                    us,
                    ok,
                },
                PER_NODE,
            );
        }
    }

    pub(super) fn start_prolog(&mut self) {
        let mark = self.mark();
        if let Some(r) = &mut self.0 {
            r.prolog = mark;
        }
    }

    pub(super) fn end_prolog(&mut self, ok: bool) {
        let mark = self.0.as_mut().and_then(|r| r.prolog.take());
        self.complete(mark, Kind::Prolog, None, ok);
    }

    pub(super) fn launched(&mut self, serial: u32, id: StepId, mark: Option<Mark>, ok: bool) {
        self.complete(mark, Kind::Launch, Some(id), ok);
        if let Some(r) = &mut self.0
            && ok
        {
            if r.running.len() < PER_NODE {
                r.running.insert(serial, (id, Mark(now(), Instant::now())));
            } else {
                r.trace.omitted = r.trace.omitted.saturating_add(1);
            }
        }
    }

    pub(super) fn finished(&mut self, serial: u32, ok: bool) {
        if let Some(r) = &mut self.0 {
            let before = r.fences.len();
            r.fences.retain(|f| f.serial != serial);
            r.trace.omitted = r
                .trace
                .omitted
                .saturating_add((before - r.fences.len()) as u32);
            if let Some((id, mark)) = r.running.remove(&serial) {
                self.complete(Some(mark), Kind::Step, Some(id), ok);
            }
        }
    }

    /// Fence groups are matched FIFO within a step. Large rank lists and
    /// unfinished fences count as omissions, never as completed collectives.
    pub(super) fn fence(&mut self, serial: u32, group: &[u32]) {
        let Some(r) = &mut self.0 else { return };
        let Some(&(id, _)) = r.running.get(&serial) else {
            return;
        };
        if r.fences.len() >= PER_NODE || group.len() > 1024 {
            r.trace.omitted = r.trace.omitted.saturating_add(1);
            return;
        }
        r.fences.push(Fence {
            serial,
            id,
            group: group.to_vec(),
            since: Mark(now(), Instant::now()),
            watch: Instant::now(),
            warned: false,
        });
    }

    pub(super) fn fence_deadline(&self, ms: u32) -> Option<Instant> {
        if ms == 0 {
            return None;
        }
        self.0
            .as_ref()?
            .fences
            .iter()
            .filter(|f| !f.warned)
            .filter_map(|f| {
                f.watch
                    .checked_add(std::time::Duration::from_millis(u64::from(ms)))
            })
            .min()
    }

    pub(super) fn resume(&mut self, pause: std::time::Duration) {
        if let Some(active) = &mut self.0 {
            for fence in &mut active.fences {
                fence.watch = fence.watch.checked_add(pause).unwrap_or_else(Instant::now);
            }
        }
    }

    pub(super) fn slow_fences(&mut self, at: Instant, ms: u32) -> Vec<purr_core::work::Symptom> {
        let mut late = Vec::new();
        if let Some(active) = &mut self.0
            && ms > 0
        {
            for fence in active.fences.iter_mut().filter(|f| !f.warned) {
                let elapsed = at.saturating_duration_since(fence.watch).as_millis();
                if elapsed >= u128::from(ms) {
                    fence.warned = true;
                    late.push(purr_core::work::Symptom::Fence(
                        fence.id,
                        elapsed.min(u128::from(u64::MAX)) as u64,
                    ));
                }
            }
        }
        late
    }

    pub(super) fn released(&mut self, serial: u32, group: &[u32]) {
        let Some(r) = &mut self.0 else { return };
        let Some(i) = r
            .fences
            .iter()
            .position(|f| f.serial == serial && f.group == group)
        else {
            return;
        };
        let fence = r.fences.remove(i);
        self.complete(Some(fence.since), Kind::Fence, Some(fence.id), true);
    }

    pub(super) fn take(&mut self) -> Option<Box<Trace>> {
        if self.1.is_some() {
            return self.1.take();
        }
        let active = self.0.take()?;
        let mut trace = active.trace;
        trace.omitted = trace
            .omitted
            .saturating_add((active.fences.len() + active.running.len()) as u32);
        Some(Box::new(trace))
    }
}

/// Only the standard version files are inspected. Never execute a tool or
/// search the user's PATH. Ignore anything without a simple numeric release.
fn toolkits(root: &Path) -> Toolkits {
    fn read(path: &Path) -> Option<String> {
        use std::os::unix::fs::OpenOptionsExt;
        let f = std::fs::File::options()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(path)
            .ok()?;
        if !f.metadata().ok()?.is_file() {
            return None;
        }
        let mut text = String::new();
        f.take(16_385).read_to_string(&mut text).ok()?;
        (text.len() <= 16_384).then_some(text)
    }
    fn version(s: &str) -> Option<Version> {
        let mut numbers = s
            .trim()
            .split_once('-')
            .map_or(s.trim(), |(base, _)| base)
            .split('.');
        let release = [
            numbers.next()?.parse().ok()?,
            numbers.next()?.parse().ok()?,
            numbers.next().unwrap_or("0").parse().ok()?,
        ];
        numbers.next().is_none().then_some(release)
    }
    let cuda = read(&root.join("usr/local/cuda/version.json"))
        .and_then(|s| {
            let obj = purr_plugin::Value::parse(&s).ok()?;
            version(obj.get("cuda")?.get("version")?.as_str()?)
        })
        .or_else(|| {
            read(&root.join("usr/local/cuda/version.txt"))
                .and_then(|s| version(s.strip_prefix("CUDA Version ")?))
        });
    let rocm = read(&root.join("opt/rocm/.info/version")).and_then(|s| version(&s));
    Toolkits { cuda, rocm }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn toolkit_versions_are_numeric_optional_and_bounded() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path();
        assert_eq!(toolkits(root), Toolkits::default());
        let cuda = root.join("usr/local/cuda");
        let rocm = root.join("opt/rocm/.info");
        for dir in [&cuda, &rocm] {
            std::fs::create_dir_all(dir).unwrap();
        }
        std::fs::write(
            cuda.join("version.json"),
            r#"{"cuda":{"version":"12.8.1"},"secret":"not captured"}"#,
        )
        .unwrap();
        std::fs::write(rocm.join("version"), "6.3.0-23\n").unwrap();
        assert_eq!(
            toolkits(root),
            Toolkits {
                cuda: Some([12, 8, 1]),
                rocm: Some([6, 3, 0])
            }
        );
        std::fs::write(cuda.join("version.json"), "x".repeat(16385)).unwrap();
        std::fs::write(rocm.join("version"), "secret").unwrap();
        assert_eq!(toolkits(root), Toolkits::default());
    }

    #[test]
    fn a_fence_warns_once_after_unpaused_time_only() {
        use std::time::Duration;
        let mut phases = Phases::new(true, None);
        let id = StepId::Num(2);
        phases.launched(1, id, phases.mark(), true);
        phases.fence(1, &[0, 1]);
        let due = phases.fence_deadline(300).unwrap();
        phases.resume(Duration::from_secs(1));
        assert_eq!(phases.slow_fences(due, 300), []);
        let resume = due + Duration::from_secs(1);
        assert_eq!(
            phases.slow_fences(resume, 300),
            [purr_core::work::Symptom::Fence(id, 300)]
        );
        assert_eq!(phases.fence_deadline(300), None);
        assert_eq!(phases.slow_fences(resume, 300), []);
        phases.released(1, &[0, 1]);
        assert_eq!(phases.fence_deadline(1), None);
    }

    #[test]
    fn matching_fences_are_scoped_to_the_step_and_truncated_safely() {
        let mut phases = Phases::new(true, None);
        let id = StepId::Num(3);
        phases.launched(4, id, phases.mark(), true);
        phases.fence(4, &[1, 2]);
        phases.released(3, &[1, 2]);
        phases.released(4, &[]);
        phases.released(4, &[1, 2]);
        phases.fence(4, &[1]);
        phases.finished(4, true);
        let captured = phases.take().unwrap();
        assert_eq!(captured.omitted, 1);
        let kinds: Vec<_> = captured.intervals.iter().map(|s| s.kind).collect();
        assert_eq!(kinds, [Kind::Launch, Kind::Fence, Kind::Step]);
        assert!(captured.intervals.iter().all(|s| s.step == Some(id)));
    }
}
