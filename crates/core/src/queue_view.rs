//! Compact columnar queue projection for low-latency `squeue` listings.
//!
//! Instead of sending full `Arc<Job>` and `Arc<JobSpec>` graphs for every row,
//! [`QueueView`] interns repeated strings into a deduplicated [`StringPool`]
//! referenced by `u32` indices (with [`EMPTY_STR`] as the empty/`None` sentinel)
//! and packs per-job scalar state into flat, `Copy` [`QueueRow`] records encoded
//! with compact bitmasks and varints on the wire.

use std::collections::HashMap;
use std::sync::Arc;

use serde::de::Error as _;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::acct::{Bound, Exceeded, TresClass};
use crate::ids::{JobId, NodeIdx, PartIdx};
use crate::job::{Exit, Hold, JobState, Reason};
use crate::msg::JobSel;
use crate::spec::{JobKind, MemReq};
use crate::time::{Span, Time};
use crate::view::{JobFilter, ME, Names};

/// Sentinel interned-string index representing an absent or empty string.
pub const EMPTY_STR: u32 = u32::MAX;

/// Upper bound on rows preallocated from a single request or wire header.
pub const MAX_PREALLOC_ROWS: usize = 100_000;

/// Upper bound on bytes preallocated for encoded rows before reading payload.
const MAX_PREALLOC_ROW_BYTES: usize = 8 << 20;

const fn str_empty(text: &str) -> bool {
    text.is_empty()
}

/// Flag bit: job is currently completing (`ending.is_some()`).
pub const FLAG_ENDING: u16 = 1 << 0;
/// Flag mask: `Option<Hold>` encoded in bits 1..=2 (`0=None, 1=User, 2=Admin, 3=SpecialExit`).
const FLAG_HOLD_SHIFT: u32 = 1;
const FLAG_HOLD_MASK: u16 = 0b11 << FLAG_HOLD_SHIFT;
/// Flag bit: scheduling priority is fixed by an administrator.
pub const FLAG_PRIORITY_FIXED: u16 = 1 << 3;
/// Flag bit: `--contiguous` was requested.
pub const FLAG_CONTIGUOUS: u16 = 1 << 4;
/// Flag bit: `--exclusive` was requested.
pub const FLAG_EXCLUSIVE: u16 = 1 << 5;
/// Flag mask: `Option<bool>` requeue policy in bits 6..=7 (`0=None, 1=Some(false), 2=Some(true)`).
const FLAG_REQUEUE_SHIFT: u32 = 6;
const FLAG_REQUEUE_MASK: u16 = 0b11 << FLAG_REQUEUE_SHIFT;
/// Flag bit: row belongs to a job array (`array_base` and `array_task` are valid).
pub const FLAG_HAS_ARRAY: u16 = 1 << 8;
/// Flag bit: job currently has or previously held an allocation record (`alloc.is_some()`).
pub const FLAG_HAS_ALLOC: u16 = 1 << 9;
/// Flag mask: [`JobKind`] encoded in bits 10..=11 (`0=Batch, 1=Run, 2=Alloc`).
const FLAG_KIND_SHIFT: u32 = 10;
const FLAG_KIND_MASK: u16 = 0b11 << FLAG_KIND_SHIFT;
/// Mask of all persistent flag bits stored in [`QueueRow::flags`].
const ROW_FLAGS_MASK: u16 = 0x0fff;

/// Wire-only flag bits in the upper nibble of `base_flags`.
const WIRE_ELIGIBLE_DIFF: u16 = 1 << 12;
const WIRE_HAS_START: u16 = 1 << 13;
const WIRE_HAS_END: u16 = 1 << 14;
const WIRE_LIMIT_UNLIMITED: u16 = 1 << 15;

/// Optional-field bits in `opt_mask`.
const OPT_THROTTLE: u32 = 1 << 0;
const OPT_NICE: u32 = 1 << 1;
const OPT_ATTEMPT: u32 = 1 << 2;
const OPT_PLANNED: u32 = 1 << 3;
const OPT_BEGIN: u32 = 1 << 4;
const OPT_DEADLINE: u32 = 1 << 5;
const OPT_SUSPENDED: u32 = 1 << 6;
const OPT_SUSPENDED_FOR: u32 = 1 << 7;
const OPT_TIME_MIN: u32 = 1 << 8;
const OPT_MIN_NODES: u32 = 1 << 9;
const OPT_MAX_NODES: u32 = 1 << 10;
const OPT_MEM_REQ: u32 = 1 << 11;
const OPT_CORE_SPEC: u32 = 1 << 12;
const OPT_EXIT: u32 = 1 << 13;
const OPT_PARTS_NON_SINGLE: u32 = 1 << 14;
const OPT_ALLOC_NON_EMPTY: u32 = 1 << 15;
const OPT_ASKED_NON_UNIT: u32 = 1 << 16;
const OPT_EXTRA_STRINGS: u32 = 1 << 17;
const OPT_ACCOUNT: u32 = 1 << 18;
const OPT_QOS: u32 = 1 << 19;

/// Optional string bits inside `str_mask` when [`OPT_EXTRA_STRINGS`] is set.
const STR_WCKEY: u16 = 1 << 0;
const STR_RESERVATION: u16 = 1 << 1;
const STR_COMMENT: u16 = 1 << 2;
const STR_WORK_DIR: u16 = 1 << 3;
const STR_SUBMIT_HOST: u16 = 1 << 4;
const STR_NOTE: u16 = 1 << 5;
const STR_DEPENDENCY: u16 = 1 << 6;
const STR_LICENSES: u16 = 1 << 7;
const STR_GRES: u16 = 1 << 8;
const STR_REQ_NODELIST: u16 = 1 << 9;
const STR_EXCLUDE: u16 = 1 << 10;
const STR_FEATURES: u16 = 1 << 11;

/// Deduplicated string table indexed by `u32` handles from [`QueueRow`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StringPool {
    /// Unique non-empty strings in insertion order.
    pub strings: Vec<String>,
}

impl StringPool {
    /// Constructs a pool directly from an ordered list of strings.
    #[must_use]
    pub const fn from_strings(strings: Vec<String>) -> Self {
        Self { strings }
    }

    /// Number of unique interned strings in the pool.
    #[must_use]
    pub const fn len(&self) -> usize {
        self.strings.len()
    }

    /// True if the pool holds no strings.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.strings.len() == 0
    }

    /// Underlying slice of interned strings.
    #[must_use]
    pub fn as_slice(&self) -> &[String] {
        &self.strings
    }

    /// Returns the string at `idx`, or `""` for [`EMPTY_STR`] or out-of-bounds indices.
    #[must_use]
    pub fn get(&self, idx: u32) -> &str {
        if idx == EMPTY_STR {
            return "";
        }
        self.strings.get(idx as usize).map_or("", String::as_str)
    }

    /// Returns `Some(&str)` for a valid non-sentinel index, or `None` for [`EMPTY_STR`]
    /// or out-of-bounds indices.
    #[must_use]
    pub fn get_opt(&self, idx: u32) -> Option<&str> {
        if idx == EMPTY_STR {
            return None;
        }
        self.strings.get(idx as usize).map(String::as_str)
    }
}

/// `O(1)` deduplicating builder for [`StringPool`].
#[derive(Debug, Default)]
pub struct StringInterner {
    strings: Vec<String>,
    index: HashMap<String, u32>,
}

impl StringInterner {
    /// Creates an empty interner.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates an interner preallocated for up to `capacity` unique strings.
    #[must_use]
    pub fn with_capacity(capacity: usize) -> Self {
        let cap = capacity.min(MAX_PREALLOC_ROWS);
        Self {
            strings: Vec::with_capacity(cap),
            index: HashMap::with_capacity(cap),
        }
    }

    /// Interns `value` and returns its compact index, or [`EMPTY_STR`] if empty.
    pub fn intern(&mut self, value: &str) -> u32 {
        if str_empty(value) {
            return EMPTY_STR;
        }
        if let Some(&idx) = self.index.get(value) {
            return idx;
        }
        let Ok(idx) = u32::try_from(self.strings.len()) else {
            return EMPTY_STR;
        };
        if idx == EMPTY_STR {
            return EMPTY_STR;
        }
        let owned = value.to_owned();
        self.index.insert(owned.clone(), idx);
        self.strings.push(owned);
        idx
    }

    /// Interns an optional string, returning [`EMPTY_STR`] for `None` or `Some("")`.
    pub fn intern_opt(&mut self, value: Option<&str>) -> u32 {
        value.map_or(EMPTY_STR, |s| self.intern(s))
    }

    /// Consumes the interner and returns its compact [`StringPool`].
    #[must_use]
    pub fn finish(self) -> StringPool {
        StringPool {
            strings: self.strings,
        }
    }
}

/// Filter selecting rows for [`crate::view::Query::Queue`]. Empty lists do not restrict.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueueFilter {
    /// Specific jobs or arrays.
    pub jobs: Vec<JobSel>,
    /// Jobs owned by these users (may contain [`ME`]).
    pub uids: Vec<u32>,
    /// Jobs in these base states.
    pub states: Vec<JobState>,
    /// Jobs in these partitions.
    pub partitions: Vec<String>,
    /// Jobs with these names.
    pub names: Vec<String>,
    /// Jobs in this scope or below it.
    pub scope: Option<String>,
}

impl QueueFilter {
    /// True when no selector, user, state, partition, name, or scope restriction is set.
    #[must_use]
    pub const fn is_unfiltered(&self) -> bool {
        filter_lists_empty(self) && self.scope.is_none()
    }

    /// Converts this filter into the equivalent brief [`JobFilter`].
    #[must_use]
    pub fn to_job_filter(&self) -> JobFilter {
        JobFilter {
            jobs: self.jobs.clone(),
            uids: self.uids.clone(),
            states: self.states.clone(),
            partitions: self.partitions.clone(),
            names: self.names.clone(),
            brief: true,
            scope: self.scope.clone(),
        }
    }
}

/// One node entry of a job's allocation, stored contiguously in [`QueueView::allocs`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueueNodeAlloc {
    /// Position of the node in [`Names::nodes`].
    pub node: NodeIdx,
    /// Hardware threads held on this node.
    pub cpus: u32,
    /// Tasks placed on this node.
    pub tasks: u32,
    /// Memory held on this node in MiB.
    pub mem_mb: u64,
}

/// Compact flat representation of a single job for `squeue` text listings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct QueueRow {
    /// Job id (unique per array task).
    pub id: JobId,
    /// Array base job id when [`Self::has_array`] is true.
    pub array_base: JobId,
    /// Array task index when [`Self::has_array`] is true.
    pub array_task: u32,
    /// Array concurrency throttle (`0` when unlimited or not an array).
    pub array_throttle: u32,
    /// Base job state.
    pub state: JobState,
    /// Wait or termination reason.
    pub reason: Reason,
    /// Owner user id.
    pub uid: u32,
    /// Owner primary group id.
    pub gid: u32,
    /// Raw scheduling priority (`0` is displayed while held).
    pub priority: u32,
    /// Nice value.
    pub nice: i32,
    /// Number of requeue attempts.
    pub attempt: u32,
    /// Submission timestamp.
    pub submit: Time,
    /// Earliest eligible timestamp.
    pub eligible: Time,
    /// Start timestamp of the current or last run.
    pub start: Option<Time>,
    /// End timestamp of the last run.
    pub end: Option<Time>,
    /// Scheduler planned start timestamp for pending jobs.
    pub planned_start: Option<Time>,
    /// Requested `--begin` timestamp.
    pub begin: Option<Time>,
    /// Requested `--deadline` timestamp.
    pub deadline: Option<Time>,
    /// Timestamp when the current suspension began.
    pub suspended: Option<Time>,
    /// Total duration spent suspended prior to the current suspension.
    pub suspended_for: Span,
    /// Time limit (`Span::UNLIMITED` for no limit).
    pub limit: Span,
    /// Requested `--time-min` (`Span(0)` when unset).
    pub time_min: Span,
    /// Requested minimum node count (`0` when unspecified).
    pub min_nodes: u32,
    /// Requested maximum node count.
    pub max_nodes: Option<u32>,
    /// Derived requested task count.
    pub asked_tasks: u32,
    /// Derived requested node count.
    pub asked_nodes: u32,
    /// Derived requested CPU count.
    pub asked_cpus: u32,
    /// Derived requested per-node CPU count.
    pub asked_node_cpus: u32,
    /// Derived requested CPUs per task.
    pub asked_cpus_per_task: u32,
    /// Optional memory request.
    pub mem_req: Option<MemReq>,
    /// Optional core specialization count.
    pub core_spec: Option<u32>,
    /// Exit status of the last run.
    pub exit: Exit,
    /// Inline partition index when `part_len == 1`.
    pub part_inline: PartIdx,
    /// Start offset in [`QueueView::parts`] when `part_len > 1`.
    pub part_start: u32,
    /// Number of partitions (`0`, `1`, or `> 1`).
    pub part_len: u16,
    /// Start offset in [`QueueView::allocs`].
    pub alloc_start: u32,
    /// Number of entries in [`QueueView::allocs`].
    pub alloc_len: u32,
    /// Packed boolean and small-enum flags (use accessor methods on [`QueueRow`]).
    pub flags: u16,
    /// Interned job name (`EMPTY_STR` if empty).
    pub name: u32,
    /// Interned account name (`EMPTY_STR` if absent).
    pub account: u32,
    /// Interned QOS name (`EMPTY_STR` means `"normal"`).
    pub qos: u32,
    /// Interned WCKey (`EMPTY_STR` if absent).
    pub wckey: u32,
    /// Interned reservation name (`EMPTY_STR` if absent).
    pub reservation: u32,
    /// Interned comment (`EMPTY_STR` if absent).
    pub comment: u32,
    /// Interned working directory (`EMPTY_STR` if empty).
    pub work_dir: u32,
    /// Interned submit host (`EMPTY_STR` if empty).
    pub submit_host: u32,
    /// Interned wait/failure note overriding `reason.name()` (`EMPTY_STR` if absent).
    pub note: u32,
    /// Interned dependency summary (`EMPTY_STR` if absent).
    pub dependency: u32,
    /// Interned license request string (`EMPTY_STR` if absent).
    pub licenses: u32,
    /// Interned per-node GRES string (`EMPTY_STR` if absent).
    pub gres: u32,
    /// Interned compressed requested nodelist (`EMPTY_STR` if absent).
    pub req_nodelist: u32,
    /// Interned compressed excluded nodelist (`EMPTY_STR` if absent).
    pub exclude: u32,
    /// Interned constraint/features string (`EMPTY_STR` if absent).
    pub features: u32,
}

impl Default for QueueRow {
    fn default() -> Self {
        Self {
            id: JobId(0),
            array_base: JobId(0),
            array_task: 0,
            array_throttle: 0,
            state: JobState::Pending,
            reason: Reason::None,
            uid: 0,
            gid: 0,
            priority: 0,
            nice: 0,
            attempt: 0,
            submit: Time(0),
            eligible: Time(0),
            start: None,
            end: None,
            planned_start: None,
            begin: None,
            deadline: None,
            suspended: None,
            suspended_for: Span(0),
            limit: Span(0),
            time_min: Span(0),
            min_nodes: 0,
            max_nodes: None,
            asked_tasks: 1,
            asked_nodes: 1,
            asked_cpus: 1,
            asked_node_cpus: 1,
            asked_cpus_per_task: 1,
            mem_req: None,
            core_spec: None,
            exit: Exit::default(),
            part_inline: PartIdx(0),
            part_start: 0,
            part_len: 0,
            alloc_start: 0,
            alloc_len: 0,
            flags: 0,
            name: EMPTY_STR,
            account: EMPTY_STR,
            qos: EMPTY_STR,
            wckey: EMPTY_STR,
            reservation: EMPTY_STR,
            comment: EMPTY_STR,
            work_dir: EMPTY_STR,
            submit_host: EMPTY_STR,
            note: EMPTY_STR,
            dependency: EMPTY_STR,
            licenses: EMPTY_STR,
            gres: EMPTY_STR,
            req_nodelist: EMPTY_STR,
            exclude: EMPTY_STR,
            features: EMPTY_STR,
        }
    }
}

impl QueueRow {
    /// Packs `FLAG_*` boolean bits together with `hold`, `requeue`, and `kind` into a `u16`.
    #[must_use]
    pub const fn pack_flags(
        base_bits: u16,
        hold: Option<Hold>,
        requeue: Option<bool>,
        kind: JobKind,
    ) -> u16 {
        let mut bits = base_bits
            & (FLAG_ENDING
                | FLAG_PRIORITY_FIXED
                | FLAG_CONTIGUOUS
                | FLAG_EXCLUSIVE
                | FLAG_HAS_ARRAY
                | FLAG_HAS_ALLOC);
        let hold_bits = match hold {
            None => 0,
            Some(Hold::User) => 1,
            Some(Hold::Admin) => 2,
            Some(Hold::SpecialExit) => 3,
        };
        bits |= hold_bits << FLAG_HOLD_SHIFT;
        let requeue_bits = match requeue {
            None => 0,
            Some(false) => 1,
            Some(true) => 2,
        };
        bits |= requeue_bits << FLAG_REQUEUE_SHIFT;
        let kind_bits = match kind {
            JobKind::Batch => 0,
            JobKind::Run => 1,
            JobKind::Alloc => 2,
        };
        bits |= kind_bits << FLAG_KIND_SHIFT;
        bits
    }

    /// Computes packed [`QueueRow::flags`] directly from a [`crate::job::Job`].
    #[must_use]
    pub fn flags_for_job(job: &crate::job::Job) -> u16 {
        let spec = &job.spec;
        let mut base = 0_u16;
        if job.ending.is_some() {
            base |= FLAG_ENDING;
        }
        if job.priority_fixed {
            base |= FLAG_PRIORITY_FIXED;
        }
        if spec.res.contiguous() {
            base |= FLAG_CONTIGUOUS;
        }
        if spec.res.exclusive {
            base |= FLAG_EXCLUSIVE;
        }
        if job.array.is_some() {
            base |= FLAG_HAS_ARRAY;
        }
        if job.alloc.is_some() {
            base |= FLAG_HAS_ALLOC;
        }
        Self::pack_flags(base, job.hold, spec.requeue, spec.kind)
    }

    /// True while nodes are cleaning up after the job (`COMPLETING`).
    #[must_use]
    pub const fn is_completing(&self) -> bool {
        self.flags & FLAG_ENDING != 0
    }

    /// Hold state of the job, if any.
    #[must_use]
    pub const fn hold(&self) -> Option<Hold> {
        match (self.flags & FLAG_HOLD_MASK) >> FLAG_HOLD_SHIFT {
            1 => Some(Hold::User),
            2 => Some(Hold::Admin),
            3 => Some(Hold::SpecialExit),
            _ => None, // exhaustive-ok: 2-bit packed hold field (0 = None, 1..=3 = Hold)
        }
    }

    /// True when an administrator fixed the job's priority.
    #[must_use]
    pub const fn is_priority_fixed(&self) -> bool {
        self.flags & FLAG_PRIORITY_FIXED != 0
    }

    /// True when `--contiguous` was requested.
    #[must_use]
    pub const fn is_contiguous(&self) -> bool {
        self.flags & FLAG_CONTIGUOUS != 0
    }

    /// True when `--exclusive` was requested.
    #[must_use]
    pub const fn is_exclusive(&self) -> bool {
        self.flags & FLAG_EXCLUSIVE != 0
    }

    /// Explicit `--requeue` or `--no-requeue` preference, if set.
    #[must_use]
    pub const fn requeue(&self) -> Option<bool> {
        match (self.flags & FLAG_REQUEUE_MASK) >> FLAG_REQUEUE_SHIFT {
            1 => Some(false),
            2 => Some(true),
            _ => None, // exhaustive-ok: 2-bit packed Option<bool> (0 = None, 1 = false, 2 = true)
        }
    }

    /// True when this row represents an array task.
    #[must_use]
    pub const fn has_array(&self) -> bool {
        self.flags & FLAG_HAS_ARRAY != 0
    }

    /// True when the job carries an allocation record.
    #[must_use]
    pub const fn has_alloc(&self) -> bool {
        self.flags & FLAG_HAS_ALLOC != 0
    }

    /// Submission kind (`Batch`, `Run`, or `Alloc`).
    #[must_use]
    pub const fn kind(&self) -> JobKind {
        match (self.flags & FLAG_KIND_MASK) >> FLAG_KIND_SHIFT {
            1 => JobKind::Run,
            2 => JobKind::Alloc,
            _ => JobKind::Batch, // exhaustive-ok: 2-bit packed JobKind (0 = Batch, 1 = Run, 2 = Alloc)
        }
    }

    /// True when waiting for owner release after a configured special exit.
    #[must_use]
    pub fn special_exit(&self) -> bool {
        self.state == JobState::Pending && self.hold() == Some(Hold::SpecialExit)
    }

    /// True when waiting after `requeuehold` or exhausting automatic retries.
    #[must_use]
    pub fn requeue_held(&self) -> bool {
        self.state == JobState::Pending
            && self.attempt > 0
            && self.hold().is_some()
            && !self.special_exit()
    }

    /// Priority as reported by Slurm (`0` while held).
    #[must_use]
    pub const fn shown_priority(&self) -> u32 {
        if self.hold().is_some() {
            0
        } else {
            self.priority
        }
    }

    /// Elapsed runtime excluding suspended intervals, matching `Job::elapsed`.
    #[must_use]
    pub fn elapsed(&self, now: Time) -> Span {
        let Some(start) = self.start else {
            return Span(0);
        };
        let until = self.end.or(self.suspended).unwrap_or(now);
        Span(((until - start).0 - self.suspended_for.0).max(0))
    }

    /// Display state name and compact code, matching `facts::state`.
    #[must_use]
    pub fn state_pair(&self) -> (&'static str, &'static str) {
        if self.is_completing() {
            ("COMPLETING", "CG")
        } else if self.special_exit() {
            ("SPECIAL_EXIT", "SE")
        } else if self.requeue_held() {
            ("REQUEUE_HOLD", "RH")
        } else {
            (self.state.name(), self.state.code())
        }
    }

    /// Reason text overriding `reason.name()` when a non-empty note is present.
    #[must_use]
    pub fn reason_text<'a>(&self, pool: &'a StringPool) -> &'a str {
        pool.get_opt(self.note)
            .filter(|n| !str_empty(n))
            .unwrap_or_else(|| self.reason.name())
    }

    /// Effective start time for pending/running/finished jobs, matching `Facts::start`.
    #[must_use]
    pub fn effective_start(&self, now: Time) -> Option<Time> {
        if self.start.is_some() || self.state != JobState::Pending {
            return self.start;
        }
        self.planned_start.max(self.begin.filter(|t| *t > now))
    }

    /// Effective end time, matching `Facts::end`.
    #[must_use]
    pub fn effective_end(&self, now: Time) -> Option<Time> {
        if self.end.is_some() || self.limit.is_unlimited() {
            return self.end;
        }
        self.effective_start(now)
            .map(|s| s + self.limit + self.suspended_for)
    }

    /// Effective eligible time, matching `Facts::eligible`.
    #[must_use]
    pub fn effective_eligible(&self) -> Option<Time> {
        match self.reason {
            Reason::BeginTime if self.state == JobState::Pending => self.begin,
            Reason::JobHeldUser | Reason::JobHeldAdmin | Reason::Dependency
                if self.state == JobState::Pending =>
            {
                None
            }
            Reason::DependencyNeverSatisfied => None,
            _ => Some(self.eligible), // exhaustive-ok: other pending/terminal reasons expose eligible
        }
    }

    /// Array throttle when present and positive.
    #[must_use]
    pub const fn throttle(&self) -> Option<u32> {
        if self.has_array() && self.array_throttle > 0 {
            Some(self.array_throttle)
        } else {
            None
        }
    }
}

/// Columnar queue response for [`crate::view::Query::Queue`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct QueueView {
    /// Controller clock captured when building this view.
    pub now: Time,
    /// Cluster, node, partition, and generic resource name tables.
    pub names: Names,
    /// Hardware threads per core indexed by node.
    pub threads: Arc<Vec<u16>>,
    /// Deduplicated string pool referenced by [`QueueRow`] indices.
    pub pool: StringPool,
    /// Overflow partition indices for jobs requesting more than one partition.
    pub parts: Vec<PartIdx>,
    /// Contiguous allocation node entries referenced by [`QueueRow::alloc_start`]/`alloc_len`.
    pub allocs: Vec<QueueNodeAlloc>,
    /// Flat queue rows ordered by increasing job id.
    pub rows: Vec<QueueRow>,
    /// Selectors asked for that matched no visible job.
    pub missing: Vec<JobSel>,
    /// Caller uid in this cluster's id space.
    pub me: u32,
    /// Login names resolved for guest callers from another cluster.
    pub users: Vec<(u32, String)>,
    /// True if any returned row has a scheduler planned start time (matches `!JobsView::planned.is_empty()`).
    pub has_planned: bool,
}

impl QueueView {
    /// True if `uid` is among `uids` (which may contain [`ME`]).
    #[must_use]
    pub fn asked_for(&self, uids: &[u32], uid: u32) -> bool {
        uids.contains(&uid) || (uid == self.me && uids.contains(&ME))
    }

    /// Partition indices belonging to `row`.
    #[must_use]
    pub fn row_parts<'a>(&'a self, row: &'a QueueRow) -> &'a [PartIdx] {
        match row.part_len {
            0 => &[],
            1 => std::slice::from_ref(&row.part_inline),
            len => {
                let start = row.part_start as usize;
                let end = start.saturating_add(usize::from(len));
                self.parts.get(start..end).unwrap_or(&[])
            }
        }
    }

    /// Allocated node entries belonging to `row`, in task order.
    #[must_use]
    pub fn row_allocs(&self, row: &QueueRow) -> &[QueueNodeAlloc] {
        if row.alloc_len == 0 {
            return &[];
        }
        let start = row.alloc_start as usize;
        let end = start.saturating_add(row.alloc_len as usize);
        self.allocs.get(start..end).unwrap_or(&[])
    }

    /// Hardware threads held or requested by `row`.
    #[must_use]
    pub fn row_cpus(&self, row: &QueueRow) -> u32 {
        if row.has_alloc() {
            self.row_allocs(row).iter().map(|n| n.cpus).sum()
        } else {
            row.asked_cpus
        }
    }

    /// Node count held or requested by `row`.
    #[must_use]
    pub const fn row_nodes(&self, row: &QueueRow) -> u32 {
        if row.has_alloc() {
            row.alloc_len
        } else {
            row.asked_nodes
        }
    }

    /// Task count held or requested by `row`.
    #[must_use]
    pub fn row_tasks(&self, row: &QueueRow) -> u32 {
        if row.has_alloc() {
            self.row_allocs(row).iter().map(|n| n.tasks).sum()
        } else {
            row.asked_tasks
        }
    }
}

// --- compact wire encoding --------------------------------------------------------------

fn push_uvarint(out: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        out.push(((v as u8) & 0x7f) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

fn push_ivarint(out: &mut Vec<u8>, v: i64) {
    let bits = v as u64;
    let zigzag = (bits << 1) ^ ((v >> 63) as u64);
    push_uvarint(out, zigzag);
}

fn push_opt_str(out: &mut Vec<u8>, idx: u32) {
    let biased = if idx == EMPTY_STR { 0 } else { idx + 1 };
    push_uvarint(out, u64::from(biased));
}

#[derive(Clone, Copy, Debug)]
struct WireErr(&'static str);

struct Reader<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    const fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, pos: 0 }
    }

    fn take_u8(&mut self) -> Result<u8, WireErr> {
        let byte = *self.bytes.get(self.pos).ok_or(WireErr("truncated row"))?;
        self.pos += 1;
        Ok(byte)
    }

    fn take_uvarint(&mut self) -> Result<u64, WireErr> {
        let mut out = 0_u64;
        let mut shift = 0_u32;
        loop {
            let byte = self.take_u8()?;
            if shift == 63 && byte > 1 {
                return Err(WireErr("varint overflow"));
            }
            out |= u64::from(byte & 0x7f) << shift;
            if byte & 0x80 == 0 {
                return Ok(out);
            }
            shift += 7;
        }
    }

    fn take_u32(&mut self) -> Result<u32, WireErr> {
        u32::try_from(self.take_uvarint()?).map_err(|_| WireErr("u32 overflow"))
    }

    fn take_u16(&mut self) -> Result<u16, WireErr> {
        u16::try_from(self.take_uvarint()?).map_err(|_| WireErr("u16 overflow"))
    }

    fn take_ivarint(&mut self) -> Result<i64, WireErr> {
        let zz = self.take_uvarint()?;
        let sign = -((zz & 1) as i64);
        Ok(((zz >> 1) as i64) ^ sign)
    }

    fn take_i32(&mut self) -> Result<i32, WireErr> {
        i32::try_from(self.take_ivarint()?).map_err(|_| WireErr("i32 overflow"))
    }

    fn take_opt_str(&mut self) -> Result<u32, WireErr> {
        let biased = self.take_u32()?;
        Ok(if biased == 0 { EMPTY_STR } else { biased - 1 })
    }
}

const fn encode_state(state: JobState) -> u8 {
    match state {
        JobState::Pending => 0,
        JobState::Running => 1,
        JobState::Suspended => 2,
        JobState::Completed => 3,
        JobState::Cancelled => 4,
        JobState::Failed => 5,
        JobState::Timeout => 6,
        JobState::NodeFail => 7,
        JobState::Preempted => 8,
        JobState::BootFail => 9,
        JobState::Deadline => 10,
        JobState::OutOfMemory => 11,
    }
}

const fn decode_state(code: u8) -> Result<JobState, WireErr> {
    Ok(match code {
        0 => JobState::Pending,
        1 => JobState::Running,
        2 => JobState::Suspended,
        3 => JobState::Completed,
        4 => JobState::Cancelled,
        5 => JobState::Failed,
        6 => JobState::Timeout,
        7 => JobState::NodeFail,
        8 => JobState::Preempted,
        9 => JobState::BootFail,
        10 => JobState::Deadline,
        11 => JobState::OutOfMemory,
        12..=u8::MAX => return Err(WireErr("invalid job state")),
    })
}

const fn encode_bound(bound: Bound) -> u8 {
    match bound {
        Bound::GrpJobs => 0,
        Bound::GrpSubmit => 1,
        Bound::GrpWall => 2,
        Bound::GrpTres => 3,
        Bound::GrpTresMins => 4,
        Bound::GrpTresRunMins => 5,
        Bound::MaxJobs => 6,
        Bound::MaxSubmit => 7,
        Bound::MaxWall => 8,
        Bound::MaxTresPj => 9,
        Bound::MaxTresPn => 10,
        Bound::MaxTresMinsPj => 11,
        Bound::MaxJobsPu => 12,
        Bound::MaxJobsPa => 13,
        Bound::MaxSubmitPu => 14,
        Bound::MaxSubmitPa => 15,
        Bound::MaxTresPu => 16,
        Bound::MaxTresPa => 17,
        Bound::MaxTresRunMinsPu => 18,
        Bound::MaxTresRunMinsPa => 19,
        Bound::MinTresPj => 20,
    }
}

const fn decode_bound(code: u8) -> Result<Bound, WireErr> {
    Ok(match code {
        0 => Bound::GrpJobs,
        1 => Bound::GrpSubmit,
        2 => Bound::GrpWall,
        3 => Bound::GrpTres,
        4 => Bound::GrpTresMins,
        5 => Bound::GrpTresRunMins,
        6 => Bound::MaxJobs,
        7 => Bound::MaxSubmit,
        8 => Bound::MaxWall,
        9 => Bound::MaxTresPj,
        10 => Bound::MaxTresPn,
        11 => Bound::MaxTresMinsPj,
        12 => Bound::MaxJobsPu,
        13 => Bound::MaxJobsPa,
        14 => Bound::MaxSubmitPu,
        15 => Bound::MaxSubmitPa,
        16 => Bound::MaxTresPu,
        17 => Bound::MaxTresPa,
        18 => Bound::MaxTresRunMinsPu,
        19 => Bound::MaxTresRunMinsPa,
        20 => Bound::MinTresPj,
        21..=u8::MAX => return Err(WireErr("invalid limit bound")),
    })
}

const fn encode_tres_class(tres: TresClass) -> u8 {
    match tres {
        TresClass::Cpu => 0,
        TresClass::Mem => 1,
        TresClass::Node => 2,
        TresClass::Billing => 3,
        TresClass::Gres => 4,
        TresClass::License => 5,
        TresClass::Other => 6,
    }
}

const fn decode_tres_class(code: u8) -> Result<TresClass, WireErr> {
    Ok(match code {
        0 => TresClass::Cpu,
        1 => TresClass::Mem,
        2 => TresClass::Node,
        3 => TresClass::Billing,
        4 => TresClass::Gres,
        5 => TresClass::License,
        6 => TresClass::Other,
        7..=u8::MAX => return Err(WireErr("invalid tres class")),
    })
}

fn push_reason(out: &mut Vec<u8>, reason: Reason) {
    let code = match reason {
        Reason::None => 0,
        Reason::Priority => 1,
        Reason::Resources => 2,
        Reason::Dependency => 3,
        Reason::DependencyNeverSatisfied => 4,
        Reason::BeginTime => 5,
        Reason::JobHeldUser => 6,
        Reason::JobHeldAdmin => 7,
        Reason::PartitionDown => 8,
        Reason::PartitionInactive => 9,
        Reason::PartitionTimeLimit => 10,
        Reason::PartitionNodeLimit => 11,
        Reason::ReqNodeNotAvail => 12,
        Reason::JobArrayTaskLimit => 13,
        Reason::JobLaunchFailure => 14,
        Reason::JobRequeuedHeld => 15,
        Reason::NonZeroExitCode => 16,
        Reason::RaisedSignal => 17,
        Reason::TimeLimit => 18,
        Reason::OutOfMemory => 19,
        Reason::NodeDown => 20,
        Reason::ClientGone => 21,
        Reason::MaxMemPerLimit => 22,
        Reason::InactiveLimit => 23,
        Reason::ScopeStopped => 24,
        Reason::ScopeEnded => 25,
        Reason::Reservation => 26,
        Reason::ReservationDeleted => 27,
        Reason::NodesReserved => 28,
        Reason::Limit(exceeded) => {
            out.push(29);
            out.push(encode_bound(exceeded.bound));
            let qos_bit = if exceeded.qos { 0x80 } else { 0 };
            out.push(encode_tres_class(exceeded.tres) | qos_bit);
            return;
        }
        Reason::AccountNotAllowed => 30,
        Reason::QosNotAllowed => 31,
        Reason::QosUsageThreshold => 32,
        Reason::InvalidAccount => 33,
        Reason::InvalidQos => 34,
        Reason::Licenses => 35,
        Reason::Deadline => 36,
    };
    out.push(code);
}

fn take_reason(reader: &mut Reader<'_>) -> Result<Reason, WireErr> {
    Ok(match reader.take_u8()? {
        0 => Reason::None,
        1 => Reason::Priority,
        2 => Reason::Resources,
        3 => Reason::Dependency,
        4 => Reason::DependencyNeverSatisfied,
        5 => Reason::BeginTime,
        6 => Reason::JobHeldUser,
        7 => Reason::JobHeldAdmin,
        8 => Reason::PartitionDown,
        9 => Reason::PartitionInactive,
        10 => Reason::PartitionTimeLimit,
        11 => Reason::PartitionNodeLimit,
        12 => Reason::ReqNodeNotAvail,
        13 => Reason::JobArrayTaskLimit,
        14 => Reason::JobLaunchFailure,
        15 => Reason::JobRequeuedHeld,
        16 => Reason::NonZeroExitCode,
        17 => Reason::RaisedSignal,
        18 => Reason::TimeLimit,
        19 => Reason::OutOfMemory,
        20 => Reason::NodeDown,
        21 => Reason::ClientGone,
        22 => Reason::MaxMemPerLimit,
        23 => Reason::InactiveLimit,
        24 => Reason::ScopeStopped,
        25 => Reason::ScopeEnded,
        26 => Reason::Reservation,
        27 => Reason::ReservationDeleted,
        28 => Reason::NodesReserved,
        29 => {
            let bound = decode_bound(reader.take_u8()?)?;
            let packed = reader.take_u8()?;
            let tres = decode_tres_class(packed & 0x7f)?;
            let qos = packed & 0x80 != 0;
            Reason::Limit(Exceeded { bound, tres, qos })
        }
        30 => Reason::AccountNotAllowed,
        31 => Reason::QosNotAllowed,
        32 => Reason::QosUsageThreshold,
        33 => Reason::InvalidAccount,
        34 => Reason::InvalidQos,
        35 => Reason::Licenses,
        36 => Reason::Deadline,
        37..=u8::MAX => return Err(WireErr("invalid reason code")),
    })
}

fn push_mem_req(out: &mut Vec<u8>, mem: MemReq) {
    match mem {
        MemReq::PerNode(mb) => {
            out.push(0);
            push_uvarint(out, mb);
        }
        MemReq::PerCpu(mb) => {
            out.push(1);
            push_uvarint(out, mb);
        }
        MemReq::PerGpu(mb) => {
            out.push(2);
            push_uvarint(out, mb);
        }
        MemReq::WholeNode => out.push(3),
    }
}

fn take_mem_req(reader: &mut Reader<'_>) -> Result<MemReq, WireErr> {
    Ok(match reader.take_u8()? {
        0 => MemReq::PerNode(reader.take_uvarint()?),
        1 => MemReq::PerCpu(reader.take_uvarint()?),
        2 => MemReq::PerGpu(reader.take_uvarint()?),
        3 => MemReq::WholeNode,
        4..=u8::MAX => return Err(WireErr("invalid memory request")),
    })
}

const fn filter_lists_empty(f: &QueueFilter) -> bool {
    f.jobs.is_empty()
        && f.uids.is_empty()
        && f.states.is_empty()
        && f.partitions.is_empty()
        && f.names.is_empty()
}

fn extra_str_mask(row: &QueueRow) -> u16 {
    let mut mask = 0_u16;
    for (bit, idx) in [
        (STR_WCKEY, row.wckey),
        (STR_RESERVATION, row.reservation),
        (STR_COMMENT, row.comment),
        (STR_WORK_DIR, row.work_dir),
        (STR_SUBMIT_HOST, row.submit_host),
        (STR_NOTE, row.note),
        (STR_DEPENDENCY, row.dependency),
        (STR_LICENSES, row.licenses),
        (STR_GRES, row.gres),
        (STR_REQ_NODELIST, row.req_nodelist),
        (STR_EXCLUDE, row.exclude),
        (STR_FEATURES, row.features),
    ] {
        if idx != EMPTY_STR {
            mask |= bit;
        }
    }
    mask
}

fn encode_row(row: &QueueRow, base_ms: i64, out: &mut Vec<u8>) {
    let mut base_flags = row.flags & ROW_FLAGS_MASK;
    if row.eligible != row.submit {
        base_flags |= WIRE_ELIGIBLE_DIFF;
    }
    if row.start.is_some() {
        base_flags |= WIRE_HAS_START;
    }
    if row.end.is_some() {
        base_flags |= WIRE_HAS_END;
    }
    if row.limit.is_unlimited() {
        base_flags |= WIRE_LIMIT_UNLIMITED;
    }
    let str_mask = extra_str_mask(row);
    let mut opt = 0_u32;
    if row.array_throttle != 0 {
        opt |= OPT_THROTTLE;
    }
    if row.nice != 0 {
        opt |= OPT_NICE;
    }
    if row.attempt != 0 {
        opt |= OPT_ATTEMPT;
    }
    if row.planned_start.is_some() {
        opt |= OPT_PLANNED;
    }
    if row.begin.is_some() {
        opt |= OPT_BEGIN;
    }
    if row.deadline.is_some() {
        opt |= OPT_DEADLINE;
    }
    if row.suspended.is_some() {
        opt |= OPT_SUSPENDED;
    }
    if row.suspended_for.0 != 0 {
        opt |= OPT_SUSPENDED_FOR;
    }
    if row.time_min.0 != 0 {
        opt |= OPT_TIME_MIN;
    }
    if row.min_nodes != 0 {
        opt |= OPT_MIN_NODES;
    }
    if row.max_nodes.is_some() {
        opt |= OPT_MAX_NODES;
    }
    if row.mem_req.is_some() {
        opt |= OPT_MEM_REQ;
    }
    if row.core_spec.is_some() {
        opt |= OPT_CORE_SPEC;
    }
    if row.exit != Exit::default() {
        opt |= OPT_EXIT;
    }
    if row.part_len != 1 {
        opt |= OPT_PARTS_NON_SINGLE;
    }
    if row.alloc_len > 0 {
        opt |= OPT_ALLOC_NON_EMPTY;
    }
    if row.asked_nodes != 1
        || row.asked_tasks != 1
        || row.asked_cpus != 1
        || row.asked_node_cpus != 1
        || row.asked_cpus_per_task != 1
    {
        opt |= OPT_ASKED_NON_UNIT;
    }
    if str_mask != 0 {
        opt |= OPT_EXTRA_STRINGS;
    }
    if row.account != EMPTY_STR {
        opt |= OPT_ACCOUNT;
    }
    if row.qos != EMPTY_STR {
        opt |= OPT_QOS;
    }

    push_uvarint(out, u64::from(base_flags));
    push_uvarint(out, u64::from(opt));
    push_uvarint(out, u64::from(row.id.0));
    out.push(encode_state(row.state));
    push_reason(out, row.reason);
    push_uvarint(out, u64::from(row.uid));
    push_uvarint(out, u64::from(row.gid));
    push_uvarint(out, u64::from(row.priority));
    push_ivarint(out, row.submit.0.wrapping_sub(base_ms));
    if base_flags & WIRE_ELIGIBLE_DIFF != 0 {
        push_ivarint(out, row.eligible.0.wrapping_sub(row.submit.0));
    }
    if let Some(start) = row.start {
        push_ivarint(out, start.0.wrapping_sub(base_ms));
    }
    if let Some(end) = row.end {
        push_ivarint(out, end.0.wrapping_sub(base_ms));
    }
    if base_flags & WIRE_LIMIT_UNLIMITED == 0 {
        push_ivarint(out, row.limit.0);
    }
    if row.has_array() {
        push_ivarint(out, i64::from(row.id.0) - i64::from(row.array_base.0));
        push_uvarint(out, u64::from(row.array_task));
    }
    push_opt_str(out, row.name);
    if opt & OPT_ACCOUNT != 0 {
        push_opt_str(out, row.account);
    }
    if opt & OPT_QOS != 0 {
        push_opt_str(out, row.qos);
    }
    if opt & OPT_PARTS_NON_SINGLE == 0 {
        push_uvarint(out, u64::from(row.part_inline.0));
    } else {
        push_uvarint(out, u64::from(row.part_len));
        if row.part_len > 1 {
            push_uvarint(out, u64::from(row.part_start));
        }
    }
    if opt & OPT_THROTTLE != 0 {
        push_uvarint(out, u64::from(row.array_throttle));
    }
    if opt & OPT_NICE != 0 {
        push_ivarint(out, i64::from(row.nice));
    }
    if opt & OPT_ATTEMPT != 0 {
        push_uvarint(out, u64::from(row.attempt));
    }
    if let Some(planned) = row.planned_start {
        push_ivarint(out, planned.0.wrapping_sub(base_ms));
    }
    if let Some(begin) = row.begin {
        push_ivarint(out, begin.0.wrapping_sub(base_ms));
    }
    if let Some(deadline) = row.deadline {
        push_ivarint(out, deadline.0.wrapping_sub(base_ms));
    }
    if let Some(suspended) = row.suspended {
        push_ivarint(out, suspended.0.wrapping_sub(base_ms));
    }
    if opt & OPT_SUSPENDED_FOR != 0 {
        push_ivarint(out, row.suspended_for.0);
    }
    if opt & OPT_TIME_MIN != 0 {
        push_ivarint(out, row.time_min.0);
    }
    if opt & OPT_MIN_NODES != 0 {
        push_uvarint(out, u64::from(row.min_nodes));
    }
    if let Some(max_nodes) = row.max_nodes {
        push_uvarint(out, u64::from(max_nodes));
    }
    if opt & OPT_MEM_REQ != 0
        && let Some(mem) = row.mem_req
    {
        push_mem_req(out, mem);
    }
    if let Some(core_spec) = row.core_spec {
        push_uvarint(out, u64::from(core_spec));
    }
    if opt & OPT_EXIT != 0 {
        out.push(row.exit.code);
        out.push(row.exit.signal);
    }
    if opt & OPT_ALLOC_NON_EMPTY != 0 {
        push_uvarint(out, u64::from(row.alloc_start));
        push_uvarint(out, u64::from(row.alloc_len));
    }
    if opt & OPT_ASKED_NON_UNIT != 0 {
        push_uvarint(out, u64::from(row.asked_nodes));
        push_uvarint(out, u64::from(row.asked_tasks));
        push_uvarint(out, u64::from(row.asked_cpus));
        push_uvarint(out, u64::from(row.asked_node_cpus));
        push_uvarint(out, u64::from(row.asked_cpus_per_task));
    }
    if opt & OPT_EXTRA_STRINGS != 0 {
        push_uvarint(out, u64::from(str_mask));
        for (bit, idx) in [
            (STR_WCKEY, row.wckey),
            (STR_RESERVATION, row.reservation),
            (STR_COMMENT, row.comment),
            (STR_WORK_DIR, row.work_dir),
            (STR_SUBMIT_HOST, row.submit_host),
            (STR_NOTE, row.note),
            (STR_DEPENDENCY, row.dependency),
            (STR_LICENSES, row.licenses),
            (STR_GRES, row.gres),
            (STR_REQ_NODELIST, row.req_nodelist),
            (STR_EXCLUDE, row.exclude),
            (STR_FEATURES, row.features),
        ] {
            if str_mask & bit != 0 {
                push_opt_str(out, idx);
            }
        }
    }
}

fn decode_row(reader: &mut Reader<'_>, base_ms: i64) -> Result<QueueRow, WireErr> {
    let base_flags = reader.take_u16()?;
    let opt = reader.take_u32()?;
    let id = JobId(reader.take_u32()?);
    let state = decode_state(reader.take_u8()?)?;
    let reason = take_reason(reader)?;
    let uid = reader.take_u32()?;
    let gid = reader.take_u32()?;
    let priority = reader.take_u32()?;
    let submit = Time(base_ms.wrapping_add(reader.take_ivarint()?));
    let eligible = if base_flags & WIRE_ELIGIBLE_DIFF != 0 {
        Time(submit.0.wrapping_add(reader.take_ivarint()?))
    } else {
        submit
    };
    let start = if base_flags & WIRE_HAS_START != 0 {
        Some(Time(base_ms.wrapping_add(reader.take_ivarint()?)))
    } else {
        None
    };
    let end = if base_flags & WIRE_HAS_END != 0 {
        Some(Time(base_ms.wrapping_add(reader.take_ivarint()?)))
    } else {
        None
    };
    let limit = if base_flags & WIRE_LIMIT_UNLIMITED != 0 {
        Span::UNLIMITED
    } else {
        Span(reader.take_ivarint()?)
    };
    let flags = base_flags & ROW_FLAGS_MASK;
    let (array_base, array_task) = if flags & FLAG_HAS_ARRAY != 0 {
        let delta = reader.take_ivarint()?;
        let base = u32::try_from(i64::from(id.0) - delta).map_err(|_| WireErr("bad array base"))?;
        (JobId(base), reader.take_u32()?)
    } else {
        (JobId(0), 0)
    };
    let name = reader.take_opt_str()?;
    let account = if opt & OPT_ACCOUNT != 0 {
        reader.take_opt_str()?
    } else {
        EMPTY_STR
    };
    let qos = if opt & OPT_QOS != 0 {
        reader.take_opt_str()?
    } else {
        EMPTY_STR
    };
    let (part_inline, part_start, part_len) = if opt & OPT_PARTS_NON_SINGLE == 0 {
        (PartIdx(reader.take_u16()?), 0, 1)
    } else {
        let len = reader.take_u16()?;
        let start = if len > 1 { reader.take_u32()? } else { 0 };
        (PartIdx(0), start, len)
    };
    let array_throttle = if opt & OPT_THROTTLE != 0 {
        reader.take_u32()?
    } else {
        0
    };
    let nice = if opt & OPT_NICE != 0 {
        reader.take_i32()?
    } else {
        0
    };
    let attempt = if opt & OPT_ATTEMPT != 0 {
        reader.take_u32()?
    } else {
        0
    };
    let planned_start = if opt & OPT_PLANNED != 0 {
        Some(Time(base_ms.wrapping_add(reader.take_ivarint()?)))
    } else {
        None
    };
    let begin = if opt & OPT_BEGIN != 0 {
        Some(Time(base_ms.wrapping_add(reader.take_ivarint()?)))
    } else {
        None
    };
    let deadline = if opt & OPT_DEADLINE != 0 {
        Some(Time(base_ms.wrapping_add(reader.take_ivarint()?)))
    } else {
        None
    };
    let suspended = if opt & OPT_SUSPENDED != 0 {
        Some(Time(base_ms.wrapping_add(reader.take_ivarint()?)))
    } else {
        None
    };
    let suspended_for = if opt & OPT_SUSPENDED_FOR != 0 {
        Span(reader.take_ivarint()?)
    } else {
        Span(0)
    };
    let time_min = if opt & OPT_TIME_MIN != 0 {
        Span(reader.take_ivarint()?)
    } else {
        Span(0)
    };
    let min_nodes = if opt & OPT_MIN_NODES != 0 {
        reader.take_u32()?
    } else {
        0
    };
    let max_nodes = if opt & OPT_MAX_NODES != 0 {
        Some(reader.take_u32()?)
    } else {
        None
    };
    let mem_req = if opt & OPT_MEM_REQ != 0 {
        Some(take_mem_req(reader)?)
    } else {
        None
    };
    let core_spec = if opt & OPT_CORE_SPEC != 0 {
        Some(reader.take_u32()?)
    } else {
        None
    };
    let exit = if opt & OPT_EXIT != 0 {
        Exit {
            code: reader.take_u8()?,
            signal: reader.take_u8()?,
        }
    } else {
        Exit::default()
    };
    let (alloc_start, alloc_len) = if opt & OPT_ALLOC_NON_EMPTY != 0 {
        (reader.take_u32()?, reader.take_u32()?)
    } else {
        (0, 0)
    };
    let (asked_nodes, asked_tasks, asked_cpus, asked_node_cpus, asked_cpus_per_task) =
        if opt & OPT_ASKED_NON_UNIT != 0 {
            (
                reader.take_u32()?,
                reader.take_u32()?,
                reader.take_u32()?,
                reader.take_u32()?,
                reader.take_u32()?,
            )
        } else {
            (1, 1, 1, 1, 1)
        };
    let mut row = QueueRow {
        id,
        array_base,
        array_task,
        array_throttle,
        state,
        reason,
        uid,
        gid,
        priority,
        nice,
        attempt,
        submit,
        eligible,
        start,
        end,
        planned_start,
        begin,
        deadline,
        suspended,
        suspended_for,
        limit,
        time_min,
        min_nodes,
        max_nodes,
        asked_tasks,
        asked_nodes,
        asked_cpus,
        asked_node_cpus,
        asked_cpus_per_task,
        mem_req,
        core_spec,
        exit,
        part_inline,
        part_start,
        part_len,
        alloc_start,
        alloc_len,
        flags,
        name,
        account,
        qos,
        ..QueueRow::default()
    };
    if opt & OPT_EXTRA_STRINGS != 0 {
        let str_mask = reader.take_u16()?;
        let take_if = |reader: &mut Reader<'_>, bit: u16| -> Result<u32, WireErr> {
            if str_mask & bit != 0 {
                reader.take_opt_str()
            } else {
                Ok(EMPTY_STR)
            }
        };
        row.wckey = take_if(reader, STR_WCKEY)?;
        row.reservation = take_if(reader, STR_RESERVATION)?;
        row.comment = take_if(reader, STR_COMMENT)?;
        row.work_dir = take_if(reader, STR_WORK_DIR)?;
        row.submit_host = take_if(reader, STR_SUBMIT_HOST)?;
        row.note = take_if(reader, STR_NOTE)?;
        row.dependency = take_if(reader, STR_DEPENDENCY)?;
        row.licenses = take_if(reader, STR_LICENSES)?;
        row.gres = take_if(reader, STR_GRES)?;
        row.req_nodelist = take_if(reader, STR_REQ_NODELIST)?;
        row.exclude = take_if(reader, STR_EXCLUDE)?;
        row.features = take_if(reader, STR_FEATURES)?;
    }
    Ok(row)
}

impl Serialize for QueueRow {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let mut buf = Vec::with_capacity(64);
        encode_row(self, 0, &mut buf);
        s.serialize_bytes(&buf)
    }
}

impl<'de> Deserialize<'de> for QueueRow {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let bytes = Vec::<u8>::deserialize(d)?;
        let mut reader = Reader::new(&bytes);
        let row = decode_row(&mut reader, 0).map_err(|e| D::Error::custom(e.0))?;
        if reader.pos != bytes.len() {
            return Err(D::Error::custom("trailing bytes in QueueRow"));
        }
        Ok(row)
    }
}

#[derive(Serialize)]
struct WireQueueViewRef<'a> {
    now: Time,
    names: &'a Names,
    threads: &'a Arc<Vec<u16>>,
    pool: &'a StringPool,
    parts: &'a [PartIdx],
    allocs: &'a [QueueNodeAlloc],
    row_count: u32,
    row_bytes: &'a [u8],
    missing: &'a [JobSel],
    me: u32,
    users: &'a [(u32, String)],
    has_planned: bool,
}

#[derive(Deserialize)]
struct WireQueueViewOwned {
    now: Time,
    names: Names,
    threads: Arc<Vec<u16>>,
    pool: StringPool,
    parts: Vec<PartIdx>,
    allocs: Vec<QueueNodeAlloc>,
    row_count: u32,
    row_bytes: Vec<u8>,
    missing: Vec<JobSel>,
    me: u32,
    users: Vec<(u32, String)>,
    has_planned: bool,
}

impl Serialize for QueueView {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let est = self
            .rows
            .len()
            .min(MAX_PREALLOC_ROWS)
            .saturating_mul(32)
            .min(MAX_PREALLOC_ROW_BYTES);
        let mut row_bytes = Vec::with_capacity(est);
        for row in &self.rows {
            encode_row(row, self.now.0, &mut row_bytes);
        }
        let row_count = u32::try_from(self.rows.len())
            .map_err(|_| serde::ser::Error::custom("too many queue rows"))?;
        WireQueueViewRef {
            now: self.now,
            names: &self.names,
            threads: &self.threads,
            pool: &self.pool,
            parts: &self.parts,
            allocs: &self.allocs,
            row_count,
            row_bytes: &row_bytes,
            missing: &self.missing,
            me: self.me,
            users: &self.users,
            has_planned: self.has_planned,
        }
        .serialize(s)
    }
}

impl<'de> Deserialize<'de> for QueueView {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let raw = WireQueueViewOwned::deserialize(d)?;
        let count = raw.row_count as usize;
        let mut rows = Vec::with_capacity(count.min(MAX_PREALLOC_ROWS));
        let mut reader = Reader::new(&raw.row_bytes);
        for _ in 0..count {
            rows.push(decode_row(&mut reader, raw.now.0).map_err(|e| D::Error::custom(e.0))?);
        }
        if reader.pos != raw.row_bytes.len() {
            return Err(D::Error::custom("trailing bytes in QueueView rows"));
        }
        Ok(Self {
            now: raw.now,
            names: raw.names,
            threads: raw.threads,
            pool: raw.pool,
            parts: raw.parts,
            allocs: raw.allocs,
            rows,
            missing: raw.missing,
            me: raw.me,
            users: raw.users,
            has_planned: raw.has_planned,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn string_pool_deduplicates_interns_and_guards_bounds() {
        let mut interner = StringInterner::with_capacity(8);
        assert_eq!(interner.intern(""), EMPTY_STR);
        assert_eq!(interner.intern_opt(None), EMPTY_STR);
        assert_eq!(interner.intern_opt(Some("")), EMPTY_STR);
        let a = interner.intern("train");
        let b = interner.intern("eval");
        let a_again = interner.intern("train");
        assert_eq!(a, a_again);
        assert_ne!(a, b);
        let pool = interner.finish();
        assert_eq!(pool.len(), 2);
        assert_eq!(pool.get(a), "train");
        assert_eq!(pool.get(b), "eval");
        assert_eq!(pool.get_opt(EMPTY_STR), None);
        assert_eq!(pool.get(EMPTY_STR), "");
        assert_eq!(pool.get_opt(999), None);
        assert_eq!(pool.get(999), "");
    }

    #[test]
    fn queue_view_round_trips_and_stays_under_sixty_bytes_per_row() -> Result<(), String> {
        let now = Time::from_secs(1_800_000_000);
        let mut interner = StringInterner::new();
        let name_a = interner.intern("train-llm");
        let name_b = interner.intern("eval-suite");
        let acct = interner.intern("research");
        let qos = interner.intern("high");
        let work_dir = interner.intern("/scratch/alice/run");
        let host = interner.intern("login01");
        let mut allocs = Vec::new();
        let mut rows = Vec::with_capacity(1_000);
        for i in 0..1_000_u32 {
            let running = i % 2 == 0;
            let (alloc_start, alloc_len, has_alloc, state, reason, start) = if running {
                let st = u32::try_from(allocs.len()).map_err(|e| e.to_string())?;
                allocs.push(QueueNodeAlloc {
                    node: NodeIdx(i % 16),
                    cpus: 4,
                    tasks: 1,
                    mem_mb: 8192,
                });
                (
                    st,
                    1,
                    true,
                    JobState::Running,
                    Reason::None,
                    Some(Time(now.0 - 60_000)),
                )
            } else {
                (0, 0, false, JobState::Pending, Reason::Resources, None)
            };
            rows.push(QueueRow {
                id: JobId(10_000 + i),
                state,
                reason,
                uid: 1000 + (i % 5),
                gid: 1000,
                priority: 1_000_000 + (i % 100),
                submit: Time(now.0 - 120_000 - i64::from(i) * 100),
                eligible: Time(now.0 - 120_000 - i64::from(i) * 100),
                start,
                limit: Span::from_mins(60),
                asked_tasks: 1,
                asked_nodes: 1,
                asked_cpus: 4,
                asked_node_cpus: 4,
                asked_cpus_per_task: 4,
                part_inline: PartIdx((i % 2) as u16),
                part_len: 1,
                alloc_start,
                alloc_len,
                flags: QueueRow::pack_flags(
                    if has_alloc { FLAG_HAS_ALLOC } else { 0 },
                    None,
                    None,
                    JobKind::Batch,
                ),
                name: if running { name_a } else { name_b },
                account: acct,
                qos,
                work_dir,
                submit_host: host,
                ..QueueRow::default()
            });
        }
        let view = QueueView {
            now,
            names: Names {
                cluster: "prod".into(),
                nodes: Arc::new((0..16).map(|n| format!("n{n}")).collect()),
                partitions: Arc::new(vec!["main".into(), "gpu".into()]),
                gres: Arc::new(vec!["gpu".into()]),
            },
            threads: Arc::new(vec![2; 16]),
            pool: interner.finish(),
            parts: Vec::new(),
            allocs,
            rows,
            missing: Vec::new(),
            me: 1000,
            users: Vec::new(),
            has_planned: false,
        };
        let bytes = postcard::to_stdvec(&view).map_err(|e| e.to_string())?;
        let decoded: QueueView = postcard::from_bytes(&bytes).map_err(|e| e.to_string())?;
        assert_eq!(decoded, view);
        let bytes_per_row = bytes.len() / 1_000;
        assert!(
            bytes.len() < 60_000,
            "expected < 60 bytes/row for 1,000 rows, got {} bytes total ({bytes_per_row} B/row)",
            bytes.len()
        );
        Ok(())
    }

    #[test]
    fn queue_row_round_trips_all_rare_fields_and_limit_reason() -> Result<(), String> {
        let row = QueueRow {
            id: JobId(42),
            array_base: JobId(40),
            array_task: 2,
            array_throttle: 3,
            state: JobState::Pending,
            reason: Reason::Limit(Exceeded {
                bound: Bound::MaxTresPu,
                tres: TresClass::Gres,
                qos: true,
            }),
            uid: 1001,
            gid: 2002,
            priority: 555_555,
            nice: -10,
            attempt: 2,
            submit: Time::from_secs(1_700_000_000),
            eligible: Time::from_secs(1_700_000_050),
            start: Some(Time::from_secs(1_700_000_100)),
            end: Some(Time::from_secs(1_700_000_200)),
            planned_start: Some(Time::from_secs(1_700_000_300)),
            begin: Some(Time::from_secs(1_700_000_040)),
            deadline: Some(Time::from_secs(1_700_009_000)),
            suspended: Some(Time::from_secs(1_700_000_150)),
            suspended_for: Span::from_secs(12),
            limit: Span::UNLIMITED,
            time_min: Span::from_mins(5),
            min_nodes: 2,
            max_nodes: Some(4),
            asked_tasks: 8,
            asked_nodes: 2,
            asked_cpus: 16,
            asked_node_cpus: 8,
            asked_cpus_per_task: 2,
            mem_req: Some(MemReq::PerGpu(4096)),
            core_spec: Some(1),
            exit: Exit { code: 7, signal: 9 },
            part_inline: PartIdx(0),
            part_start: 5,
            part_len: 2,
            alloc_start: 3,
            alloc_len: 2,
            flags: QueueRow::pack_flags(
                FLAG_ENDING
                    | FLAG_PRIORITY_FIXED
                    | FLAG_CONTIGUOUS
                    | FLAG_EXCLUSIVE
                    | FLAG_HAS_ARRAY
                    | FLAG_HAS_ALLOC,
                Some(Hold::SpecialExit),
                Some(false),
                JobKind::Alloc,
            ),
            name: 0,
            account: 1,
            qos: 2,
            wckey: 3,
            reservation: 4,
            comment: 5,
            work_dir: 6,
            submit_host: 7,
            note: 8,
            dependency: 9,
            licenses: 10,
            gres: 11,
            req_nodelist: 12,
            exclude: 13,
            features: 14,
        };
        let bytes = postcard::to_stdvec(&row).map_err(|e| e.to_string())?;
        let decoded: QueueRow = postcard::from_bytes(&bytes).map_err(|e| e.to_string())?;
        assert_eq!(decoded, row);
        assert!(decoded.is_completing());
        assert_eq!(decoded.hold(), Some(Hold::SpecialExit));
        assert!(decoded.is_priority_fixed());
        assert!(decoded.is_contiguous());
        assert!(decoded.is_exclusive());
        assert_eq!(decoded.requeue(), Some(false));
        assert!(decoded.has_array());
        assert!(decoded.has_alloc());
        assert_eq!(decoded.kind(), JobKind::Alloc);
        Ok(())
    }

    #[test]
    fn queue_view_rejects_trailing_bytes_and_truncated_payload() {
        #[derive(Serialize)]
        struct TruncatedView {
            now: Time,
            names: Names,
            threads: Arc<Vec<u16>>,
            pool: StringPool,
            parts: Vec<PartIdx>,
            allocs: Vec<QueueNodeAlloc>,
            row_count: u32,
            row_bytes: Vec<u8>,
            missing: Vec<JobSel>,
            me: u32,
            users: Vec<(u32, String)>,
            has_planned: bool,
        }
        let truncated = TruncatedView {
            now: Time(0),
            names: Names::default(),
            threads: Arc::new(Vec::new()),
            pool: StringPool::default(),
            parts: Vec::new(),
            allocs: Vec::new(),
            row_count: 1,
            row_bytes: Vec::new(),
            missing: Vec::new(),
            me: 0,
            users: Vec::new(),
            has_planned: false,
        };
        let encoded_truncated = postcard::to_stdvec(&truncated);
        assert!(encoded_truncated.is_ok_and(|b| postcard::from_bytes::<QueueView>(&b).is_err()));
        let trailing = TruncatedView {
            now: Time(0),
            names: Names::default(),
            threads: Arc::new(Vec::new()),
            pool: StringPool::default(),
            parts: Vec::new(),
            allocs: Vec::new(),
            row_count: 0,
            row_bytes: vec![0],
            missing: Vec::new(),
            me: 0,
            users: Vec::new(),
            has_planned: false,
        };
        let encoded_trailing = postcard::to_stdvec(&trailing);
        assert!(encoded_trailing.is_ok_and(|b| postcard::from_bytes::<QueueView>(&b).is_err()));
        // Valid header claiming 1 row with 0 encoded bytes fails cleanly without panicking.
        let mut raw_reader = Reader::new(&[]);
        assert!(decode_row(&mut raw_reader, 0).is_err());
    }
}
