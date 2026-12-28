#![forbid(unsafe_code)]
//! Layout, auto-trait, deterministic property, state-machine, lock-rank, and cancellation
//! invariants for `purr-core`.

use core::future::Future;
use core::mem::size_of;
use core::pin::{Pin, pin};
use core::sync::atomic::{AtomicUsize, Ordering};
use core::task::{Context, Poll, Waker};
use std::collections::{BTreeSet, VecDeque};
use std::sync::{Mutex, MutexGuard};

use purr_core::bundle::{MAX_BYTES, MAX_ENTRIES, fits, may_decode};
use purr_core::hostlist::{compress, expand};
use purr_core::ids::{BlobId, ConnId, GresIdx, JobId, NodeIdx, PartIdx, Run};
use purr_core::job::JobState;
use purr_core::time::{Span, Time};

const fn assert_send_sync_unpin<T: Send + Sync + Unpin>() {}

const _: () = {
    assert_send_sync_unpin::<JobId>();
    assert_send_sync_unpin::<NodeIdx>();
    assert_send_sync_unpin::<PartIdx>();
    assert_send_sync_unpin::<GresIdx>();
    assert_send_sync_unpin::<ConnId>();
    assert_send_sync_unpin::<BlobId>();
    assert_send_sync_unpin::<Run>();
    assert_send_sync_unpin::<Time>();
    assert_send_sync_unpin::<Span>();
    assert_send_sync_unpin::<JobState>();

    assert!(size_of::<JobId>() == 4);
    assert!(size_of::<NodeIdx>() == 4);
    assert!(size_of::<PartIdx>() == 2);
    assert!(size_of::<GresIdx>() == 1);
    assert!(size_of::<ConnId>() == 8);
    assert!(size_of::<BlobId>() == 16);
    assert!(size_of::<Run>() == 8);
    assert!(size_of::<Time>() == 8);
    assert!(size_of::<Span>() == 8);
    assert!(size_of::<JobState>() == 1);
};

struct SplitMix64(u64);

impl SplitMix64 {
    const fn new(seed: u64) -> Self {
        Self(seed)
    }

    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
}

#[test]
fn hostlist_compress_and_expand_roundtrip_under_splitmix64() {
    let mut rng = SplitMix64::new(0x5055_5252_434F_5245);
    for _ in 0..500 {
        let count = (rng.next_u64() % 12) as usize + 1;
        let width = (rng.next_u64() % 3) as usize + 1;
        let mut names = Vec::with_capacity(count);
        for _ in 0..count {
            let num = rng.next_u64() % 40;
            names.push(format!("node{num:0width$}"));
        }
        let expr = compress(&names);
        let expanded = expand(&expr).expect("compressed expression must re-expand");
        let mut expected = names;
        expected.sort();
        expected.dedup();
        let mut actual = expanded;
        actual.sort();
        assert_eq!(actual, expected, "roundtrip mismatch for expr={expr}");
        // Once sorted into canonical order, compress is idempotent and round-trips exactly.
        let canonical = compress(&actual);
        let mut reexpanded = expand(&canonical).expect("canonical expression must re-expand");
        reexpanded.sort();
        assert_eq!(reexpanded, actual);
        assert_eq!(compress(&reexpanded), canonical);
    }
}

#[test]
fn time_permits_undo_enforces_exact_half_open_window_and_rejects_rollback() {
    let mut rng = SplitMix64::new(0x554E_444F_5749_4E44);
    for _ in 0..2_000 {
        let cancelled = i64::try_from(rng.next_u64() % 1_000_000).unwrap_or(0);
        let width = i64::try_from(rng.next_u64() % 10_000).unwrap_or(1);
        let c = Time(cancelled);
        let w = Span(width);
        assert!(!Time(cancelled).permits_undo(None, w));
        assert!(!Time(cancelled - 1).permits_undo(Some(c), w));
        assert_eq!(Time(cancelled).permits_undo(Some(c), w), width > 0);
        assert!(!Time(cancelled + width).permits_undo(Some(c), w));
        if width > 0 {
            assert!(Time(cancelled + width - 1).permits_undo(Some(c), w));
        }
    }
}

#[test]
fn bundle_limits_and_decode_policy_fail_closed() {
    assert!(fits(MAX_ENTRIES, MAX_BYTES, 16));
    assert!(!fits(MAX_ENTRIES + 1, MAX_BYTES, 16));
    assert!(!fits(MAX_ENTRIES, MAX_BYTES + 1, 16));
    assert!(!fits(MAX_ENTRIES, MAX_BYTES, 17));
    assert!(!fits(usize::MAX, 1, 1));
    assert!(!fits(1, usize::MAX, 1));

    // Match the proven Lean 4 `Purr.Provenance.mayDecode` contract:
    // - A failing pin (`Some(false)`) always refuses decoding.
    // - A legacy bundle (`checksummed = false`) with `verify = true` requires `Some(true)`.
    // - A checksummed bundle with no pin (`None`) is accepted; without `verify`, missing checksum passes.
    assert!(may_decode(true, true, Some(true)));
    assert!(!may_decode(true, true, Some(false)));
    assert!(!may_decode(true, false, Some(false)));
    assert!(may_decode(true, true, None));
    assert!(!may_decode(true, false, None));
    assert!(may_decode(true, false, Some(true)));
    assert!(may_decode(false, false, None));
}

#[test]
fn job_state_catalog_has_unique_names_and_sound_terminal_partition() {
    let mut names = BTreeSet::new();
    let mut codes = BTreeSet::new();
    let mut queue = VecDeque::from([JobState::Pending]);
    let mut visited = BTreeSet::from([JobState::Pending]);
    let mut saw_final = false;

    for state in JobState::ALL {
        assert!(
            names.insert(state.name()),
            "duplicate state name {}",
            state.name()
        );
        assert!(
            codes.insert(state.code()),
            "duplicate state code {}",
            state.code()
        );
        if state.is_result() {
            assert!(
                state.is_final(),
                "result state {} must be final",
                state.name()
            );
        }
    }

    // Bounded BFS over legal abstract lifecycle transitions.
    while let Some(cur) = queue.pop_front() {
        let nexts: &[JobState] = match cur {
            JobState::Pending => &[
                JobState::Running,
                JobState::Cancelled,
                JobState::BootFail,
                JobState::Deadline,
            ],
            JobState::Running => &[
                JobState::Suspended,
                JobState::Completed,
                JobState::Cancelled,
                JobState::Failed,
                JobState::Timeout,
                JobState::NodeFail,
                JobState::Preempted,
                JobState::OutOfMemory,
            ],
            JobState::Suspended => &[JobState::Running, JobState::Cancelled, JobState::Timeout],
            JobState::Completed
            | JobState::Cancelled
            | JobState::Failed
            | JobState::Timeout
            | JobState::NodeFail
            | JobState::Preempted
            | JobState::BootFail
            | JobState::Deadline
            | JobState::OutOfMemory => {
                saw_final = true;
                &[]
            }
        };
        for &nxt in nexts {
            assert!(
                !cur.is_final(),
                "final state {} must have no outgoing edges",
                cur.name()
            );
            if visited.insert(nxt) {
                queue.push_back(nxt);
            }
        }
    }

    assert!(saw_final);
    assert_eq!(visited.len(), JobState::ALL.len());
}

struct RankedMutex<T, const LEVEL: u8>(Mutex<T>);

struct HeldLock<'a, T, const LEVEL: u8> {
    guard: MutexGuard<'a, T>,
}

impl<T, const LEVEL: u8> RankedMutex<T, LEVEL> {
    const fn new(val: T) -> Self {
        Self(Mutex::new(val))
    }

    fn lock_root(&self) -> Result<HeldLock<'_, T, LEVEL>, &'static str> {
        self.0
            .lock()
            .map(|guard| HeldLock { guard })
            .map_err(|_| "mutex poisoned")
    }
}

impl<T, const LEVEL: u8> HeldLock<'_, T, LEVEL> {
    fn lock_next<'b, U, const NEXT: u8>(
        &self,
        next: &'b RankedMutex<U, NEXT>,
    ) -> Result<HeldLock<'b, U, NEXT>, &'static str> {
        const {
            assert!(
                LEVEL < NEXT,
                "lock hierarchy requires strictly ascending LEVEL < NEXT"
            );
        }
        let _ = core::hint::black_box(&self.guard);
        next.0
            .lock()
            .map(|guard| HeldLock { guard })
            .map_err(|_| "mutex poisoned")
    }
}

#[test]
fn lock_hierarchy_rank_tokens_preserve_strict_ordering() {
    let cluster_lock = RankedMutex::<JobId, 1>::new(JobId(7));
    let lease_lock = RankedMutex::<NodeIdx, 2>::new(NodeIdx(3));
    let g1 = cluster_lock.lock_root().expect("acquire level 1");
    let g2 = g1.lock_next(&lease_lock).expect("acquire level 2");
    assert_eq!(g1.guard.idx() + g2.guard.idx(), 10);
}

struct PermitGuard<'a>(&'a AtomicUsize);
impl Drop for PermitGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

struct StagedTransition<'a> {
    _permit: PermitGuard<'a>,
    yields_left: usize,
}

impl Future for StagedTransition<'_> {
    type Output = JobState;
    fn poll(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        if this.yields_left > 0 {
            this.yields_left -= 1;
            return Poll::Pending;
        }
        Poll::Ready(JobState::Running)
    }
}

#[test]
fn pending_drop_cancellation_releases_permits_at_every_yield() {
    let active = AtomicUsize::new(0);
    let mut cx = Context::from_waker(Waker::noop());
    for cancel_after in 0..=4 {
        {
            active.fetch_add(1, Ordering::AcqRel);
            let mut fut = pin!(StagedTransition {
                _permit: PermitGuard(&active),
                yields_left: 4,
            });
            for _ in 0..cancel_after {
                assert_eq!(fut.as_mut().poll(&mut cx), Poll::Pending);
            }
        }
        assert_eq!(active.load(Ordering::Acquire), 0);
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    fn proof_bundle_fits_respects_ceilings() {
        let paths: usize = kani::any();
        let bytes: usize = kani::any();
        let depth: usize = kani::any();
        if fits(paths, bytes, depth) {
            assert!(paths <= MAX_ENTRIES);
            assert!(bytes <= MAX_BYTES);
            assert!(depth <= 16);
        }
    }

    #[kani::proof]
    fn proof_undo_window_rejects_none_and_rollback() {
        let now: i64 = kani::any();
        let cancelled: i64 = kani::any();
        let width: i64 = kani::any();
        kani::assume(cancelled > i64::MIN / 4 && cancelled < i64::MAX / 4);
        kani::assume(width >= 0 && width < i64::MAX / 4);
        assert!(!Time(now).permits_undo(None, Span(width)));
        if now < cancelled || now >= cancelled + width {
            assert!(!Time(now).permits_undo(Some(Time(cancelled)), Span(width)));
        }
    }
}
