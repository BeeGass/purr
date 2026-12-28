//! Zero-allocation hot-path guard (`TrackingAlloc`), release link-time panic-freedom check
//! (`NoPanicLinkGuard`), and cgroup quota checks for `purr-sys`.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicUsize, Ordering};

use purr_sys::signal;

struct TrackingAlloc;

thread_local! {
    static DENY_DEPTH: Cell<u32> = const { Cell::new(0) };
    static PERMIT_DEPTH: Cell<u32> = const { Cell::new(0) };
}

static VIOLATIONS: AtomicUsize = AtomicUsize::new(0);

// SAFETY: Delegates directly to `std::alloc::System` while updating thread-local counters.
unsafe impl GlobalAlloc for TrackingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        DENY_DEPTH.with(|d| {
            PERMIT_DEPTH.with(|p| {
                if d.get() > 0 && p.get() == 0 {
                    VIOLATIONS.fetch_add(1, Ordering::Relaxed);
                }
            });
        });
        // SAFETY: Forwards exact layout precondition to `System.alloc`.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: Forwards matching `(ptr, layout)` allocation to `System.dealloc`.
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static GLOBAL_ALLOC: TrackingAlloc = TrackingAlloc;

fn assert_no_alloc<R>(f: impl FnOnce() -> R) -> Result<R, usize> {
    let before = VIOLATIONS.load(Ordering::Relaxed);
    DENY_DEPTH.with(|d| d.set(d.get() + 1));
    let out = f();
    DENY_DEPTH.with(|d| d.set(d.get() - 1));
    let delta = VIOLATIONS.load(Ordering::Relaxed) - before;
    if delta == 0 { Ok(out) } else { Err(delta) }
}

fn permit_alloc<R>(f: impl FnOnce() -> R) -> R {
    PERMIT_DEPTH.with(|p| p.set(p.get() + 1));
    let out = f();
    PERMIT_DEPTH.with(|p| p.set(p.get() - 1));
    out
}

struct NoPanicLinkGuard {
    armed: bool,
}

impl NoPanicLinkGuard {
    #[cfg(not(debug_assertions))]
    const fn armed() -> Self {
        Self { armed: true }
    }

    #[cfg(debug_assertions)]
    const fn armed() -> Self {
        Self { armed: false }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

#[cfg(not(debug_assertions))]
impl Drop for NoPanicLinkGuard {
    fn drop(&mut self) {
        if self.armed {
            unsafe extern "C" {
                fn __purr_link_error_panic_path_survived_optimization() -> !;
            }
            // SAFETY: Unreachable whenever LLVM proves every panic path inside the guarded
            // call is dead; otherwise linking fails hard before execution.
            unsafe { __purr_link_error_panic_path_survived_optimization() }
        }
    }
}

#[inline(never)]
fn signal_take_and_roundtrip_no_panic(sig: i32) -> (u64, Option<i32>) {
    let mut guard = NoPanicLinkGuard::armed();
    let arrived = signal::take();
    let roundtrip = signal::from_linux(signal::to_linux(sig));
    guard.disarm();
    (arrived, roundtrip)
}

#[test]
fn tracking_alloc_catches_heap_allocations_and_signal_hot_path_is_zero_alloc() {
    // Negative control: prove `assert_no_alloc` actually traps allocations.
    let trapped = assert_no_alloc(|| {
        let v = Vec::<u8>::with_capacity(32);
        std::hint::black_box(v.capacity())
    });
    assert!(
        trapped.is_err(),
        "TrackingAlloc must detect heap allocation"
    );

    // Permit control: explicitly permitted allocations pass.
    let allowed = assert_no_alloc(|| {
        permit_alloc(|| {
            let v = Vec::<u8>::with_capacity(32);
            std::hint::black_box(v.capacity())
        })
    });
    assert!(allowed.is_ok());

    // Real hot-path check: signal drain and number translation allocate zero bytes.
    let checked = assert_no_alloc(|| signal_take_and_roundtrip_no_panic(libc::SIGTERM));
    let (_arrived, roundtrip) = checked.expect("signal hot path must not allocate");
    assert_eq!(roundtrip, Some(libc::SIGTERM));
}

#[test]
fn cgroup_parallelism_quota_is_nonzero_and_bounded() {
    let quota = std::thread::available_parallelism().map_or(1, NonZeroUsize::get);
    assert!(quota >= 1);
    assert!(quota <= 1024);
}
