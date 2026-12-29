//! Scopes: named groups of jobs with common limits and a common end, for programs that submit
//! many jobs. See `docs/design/agent-mode.md`.
//!
//! A scope belongs to a user and has a path, such as `session/agent/tool`. What is said about a
//! scope holds for everything below it.

// GUARDRAIL-ALLOW(DESIGN-PARSE-DONT-VALIDATE): owner=API-DESIGN reason=distinct path-segment, prefix-match, and map-cleanup checks operate on unrelated inputs
use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::ids::{BlobId, JobId};
use crate::job::{Exit, Job, JobState};
use crate::time::{Span, Time};

mod race;

pub use race::Race;

/// How deep scopes can be nested.
pub const DEEPEST: usize = 8;

/// The longest name of a scope within the one around it.
const LONGEST: usize = 64;

/// What jobs take: GPU time and CPU time.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cost {
    /// Time of one whole GPU. A share counts as that part of it.
    pub gpu: Span,
    /// Time of one hardware thread.
    pub cpu: Span,
}

impl Cost {
    /// Both together.
    #[must_use]
    pub fn plus(self, other: Self) -> Self {
        Self {
            gpu: self.gpu + other.gpu,
            cpu: self.cpu + other.cpu,
        }
    }
}

/// The limits of a scope. What is absent is not limited.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Limits {
    /// GPU time for all jobs together.
    pub gpu: Option<Span>,
    /// CPU time for all jobs together.
    pub cpu: Option<Span>,
    /// Jobs that are not over.
    pub jobs: Option<u32>,
    /// Submissions within a minute.
    pub rate: Option<u32>,
    /// Failures of the same kind in a row, after which nothing starts any more.
    pub failures: Option<u32>,
    /// How long nobody may be there before the scope ends.
    pub lease: Option<Span>,
    /// Which successful jobs of the scope itself can win a race.
    #[serde(deserialize_with = "crate::format::race")]
    pub race: Race,
    /// The only partitions that jobs can use. Empty for all.
    pub partitions: Vec<String>,
}

/// Why a scope is over.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum End {
    /// This user ended it.
    Stopped(u32),
    /// Nobody was there for longer than its lease.
    LeaseExpired,
    /// This job was the first to meet the scope's rule.
    Won(JobId),
    /// It had no lease and nothing happened in it for long.
    Unused,
}

/// A failure, as far as it matters whether the next one is of the same kind.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Failure {
    /// The job.
    pub job: JobId,
    /// What it ran: its script, and a hash of its arguments, which can be long.
    script: Option<BlobId>,
    arguments: u64,
    /// How it ended.
    pub state: JobState,
    /// Its exit status.
    pub exit: Exit,
}

impl Failure {
    pub(crate) fn counts(state: JobState) -> bool {
        matches!(
            state,
            JobState::Failed | JobState::Timeout | JobState::OutOfMemory
        )
    }

    /// The failure of a job that is over, if it is one of its own making.
    fn of(job: &Job) -> Option<Self> {
        Self::counts(job.state).then(|| Self {
            job: job.id,
            script: job.spec.script,
            arguments: hash(&job.spec.argv),
            state: job.state,
            exit: job.exit,
        })
    }

    fn is_like(&self, other: &Self) -> bool {
        (self.script, self.arguments, self.state, self.exit)
            == (other.script, other.arguments, other.state, other.exit)
    }
}

/// FNV-1a over the arguments, each with its end. It is recorded, so it must not change.
fn hash(argv: &[String]) -> u64 {
    let bytes = argv.iter().flat_map(|a| a.bytes().chain([0]));
    bytes.fold(0xcbf2_9ce4_8422_2325, |hash: u64, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
    })
}

/// What a submitter observed before electing to join a particular race.
/// Admission compares the owner, exact path, opening and immutable rule.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Join {
    /// The explicitly selected scope, after applying any enclosing scope.
    pub path: String,
    /// Opening of that scope as observed by its owner.
    pub opened: Time,
    /// Exact requested winning rule.
    pub rule: Race,
}

/// A scope.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Scope {
    /// When it was opened.
    pub opened: Time,
    /// Its limits.
    pub limits: Limits,
    /// Why it is over, and since when. A scope is also over if one around it is.
    pub ended: Option<(End, Time)>,
    /// What its jobs took that are over.
    pub spent: Cost,
    /// Jobs that succeeded, and all others that are over.
    pub succeeded: u32,
    /// See `succeeded`.
    pub failed: u32,
    /// Failures of the same kind in a row up to now, and the last of them.
    pub in_a_row: u32,
    /// See `in_a_row`.
    pub last_failure: Option<Failure>,
    /// So many jobs failed alike that nothing starts until somebody resumes it, whatever
    /// becomes of those that still run.
    pub stopped: bool,
}

impl Scope {
    /// Takes note of a job that is over.
    fn note(&mut self, job: &Job) {
        if job.state == JobState::Completed {
            self.succeeded += 1;
            (self.in_a_row, self.last_failure) = (0, None);
            return;
        }
        self.failed += 1;
        // Being cancelled, or losing a node, says nothing about what it ran.
        if let Some(failure) = Failure::of(job) {
            let again = self
                .last_failure
                .as_ref()
                .is_some_and(|f| f.is_like(&failure));
            self.in_a_row = if again { self.in_a_row + 1 } else { 1 };
            self.last_failure = Some(failure);
            self.stopped |= self
                .limits
                .failures
                .is_some_and(|most| self.in_a_row >= most);
        }
    }
}

/// A scope as it is shown.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScopeView {
    /// Whose it is.
    pub uid: u32,
    /// Its path.
    pub path: String,
    /// What is recorded.
    pub scope: Scope,
    /// What its jobs that are not over yet may take at most.
    pub promised: Cost,
    /// Jobs that wait.
    pub pending: u32,
    /// Jobs that hold resources.
    pub running: u32,
    /// Somebody is there.
    pub attended: bool,
    /// When it ends if nobody comes back.
    pub expires: Option<Time>,
}

/// A path and the paths of all scopes around it, from the inside out.
pub fn outwards(path: &str) -> impl Iterator<Item = &str> {
    std::iter::successors(Some(path), |p| p.rsplit_once('/').map(|(outer, _)| outer))
}

/// True if `inner` is `outer` or below it.
#[must_use]
pub fn is_within(inner: &str, outer: &str) -> bool {
    let rest = inner.strip_prefix(outer);
    rest.is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

/// Checks the form of a path.
///
/// # Errors
/// Says what is wrong with it.
// GUARDRAIL-ALLOW(DESIGN-STRINGLY-ERR): owner=API-DESIGN reason=preserves cross-crate Result<_, String> contract
pub fn check(path: &str) -> Result<(), String> {
    let fine = |c: char| c.is_ascii_alphanumeric() || "._-".contains(c);
    let mut depth = 0;
    for name in path.split('/') {
        depth += 1;
        if name.is_empty() || name.len() > LONGEST || !name.chars().all(fine) {
            return Err(format!(
                "\"{}\" is no name for a scope: up to {LONGEST} letters, digits, '.', '_' and '-'",
                name.escape_debug()
            ));
        }
    }
    if depth > DEEPEST {
        return Err(format!("scopes can be nested {DEEPEST} deep"));
    }
    Ok(())
}

/// All scopes, by user and path.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Scopes(BTreeMap<u32, BTreeMap<String, Scope>>);

impl Scopes {
    /// A scope.
    #[must_use]
    pub fn get(&self, uid: u32, path: &str) -> Option<&Scope> {
        self.0.get(&uid)?.get(path)
    }

    pub(crate) fn get_mut(&mut self, uid: u32, path: &str) -> Option<&mut Scope> {
        self.0.get_mut(&uid)?.get_mut(path)
    }

    pub(crate) fn insert(&mut self, uid: u32, path: &str, scope: Scope) {
        self.0
            .entry(uid)
            .or_default()
            .insert(path.to_owned(), scope);
    }

    pub(crate) fn remove(&mut self, uid: u32, path: &str) -> bool {
        let Some(theirs) = self.0.get_mut(&uid) else {
            return false;
        };
        let known = theirs.remove(path).is_some();
        if theirs.is_empty() {
            self.0.remove(&uid);
        }
        known
    }

    /// Every scope with its user and path.
    pub fn iter(&self) -> impl Iterator<Item = (u32, &str, &Scope)> {
        let all = self.0.iter();
        all.flat_map(|(uid, theirs)| {
            theirs
                .iter()
                .map(|(path, scope)| (*uid, path.as_str(), scope))
        })
    }

    /// How many scopes a user has.
    #[must_use]
    pub fn count(&self, uid: u32) -> usize {
        self.0.get(&uid).map_or(0, BTreeMap::len)
    }

    /// The scope that is over, this one or one around it, why, and since when.
    #[must_use]
    pub fn ended<'a>(&self, uid: u32, path: &'a str) -> Option<(&'a str, End, Time)> {
        let mut over = outwards(path).filter_map(|p| {
            let (why, at) = self.get(uid, p)?.ended?;
            Some((p, why, at))
        });
        over.next()
    }

    /// The scope around a path, or itself, in which too many jobs have failed alike.
    #[must_use]
    pub fn stopped<'a>(&self, uid: u32, path: &'a str) -> Option<(&'a str, &Scope)> {
        let mut around = outwards(path).filter_map(|p| Some((p, self.get(uid, p)?)));
        around.find(|(_, scope)| scope.stopped)
    }

    /// Takes note of a job that is over, in its scope and all around it.
    pub(crate) fn note(&mut self, job: &Job) {
        for path in job.spec.scope.iter().flat_map(|p| outwards(p)) {
            if let Some(scope) = self.get_mut(job.spec.cred.uid, path) {
                scope.note(job);
            }
        }
    }

    /// Takes back what was noted of a job whose cancellation is undone. A cancelled job says
    /// nothing about what it ran, so only the count of those that failed changes.
    pub(crate) fn unnote(&mut self, job: &Job) {
        for path in job.spec.scope.iter().flat_map(|p| outwards(p)) {
            if let Some(scope) = self.get_mut(job.spec.cred.uid, path) {
                scope.failed = scope.failed.saturating_sub(1);
            }
        }
    }

    pub(crate) fn spend(&mut self, uid: u32, path: &str, cost: Cost) {
        for path in outwards(path) {
            if let Some(scope) = self.get_mut(uid, path) {
                scope.spent = scope.spent.plus(cost);
            }
        }
    }
}
