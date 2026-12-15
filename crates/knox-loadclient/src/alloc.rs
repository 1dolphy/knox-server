//! A counting global allocator with a hard heap limit.
//!
//! Counts live heap bytes and allocations for the memory report and the leak check (live
//! bytes must return to the baseline once every client is dropped), and refuses any
//! allocation that would take live bytes past the limit: the process then aborts with
//! "knox alloc: heap limit reached" instead of eating the machine's memory. Two kernel
//! panics on 2026-11-28 came from a test binary that grew without bound (see
//! notes/INCIDENT-2026-11-28-oom.md); this limit is the guard against any repeat.
//!
//! Installed in every binary and test binary of this crate:
//! `#[global_allocator] static A: Counting = Counting;`. The limit defaults to 1 GiB;
//! `set_limit_bytes` changes it (the CLI's `--max-heap-mb`).

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering::Relaxed};

pub struct Counting;

pub const DEFAULT_LIMIT_BYTES: i64 = 1 << 30;

static LIVE: AtomicI64 = AtomicI64::new(0);
static PEAK: AtomicI64 = AtomicI64::new(0);
static ALLOCS: AtomicU64 = AtomicU64::new(0);
static LIMIT: AtomicI64 = AtomicI64::new(DEFAULT_LIMIT_BYTES);

unsafe extern "C" {
    fn write(fd: i32, buf: *const std::ffi::c_void, n: usize) -> isize;
}

/// Writes the reason to stderr without allocating. The caller then returns null, and the
/// standard library's allocation-error handler aborts the process.
fn refuse() {
    const MSG: &[u8] = b"knox alloc: heap limit reached (see --max-heap-mb); refusing allocation, aborting\n";
    unsafe {
        write(2, MSG.as_ptr().cast(), MSG.len());
    }
}

fn over_limit(extra: usize) -> bool {
    LIVE.load(Relaxed).saturating_add(extra as i64) > LIMIT.load(Relaxed)
}

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        if over_limit(l.size()) {
            refuse();
            return std::ptr::null_mut();
        }
        let p = unsafe { System.alloc(l) };
        if !p.is_null() {
            let now = LIVE.fetch_add(l.size() as i64, Relaxed) + l.size() as i64;
            PEAK.fetch_max(now, Relaxed);
            ALLOCS.fetch_add(1, Relaxed);
        }
        p
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        unsafe { System.dealloc(p, l) };
        LIVE.fetch_sub(l.size() as i64, Relaxed);
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, new: usize) -> *mut u8 {
        if new > l.size() && over_limit(new - l.size()) {
            refuse();
            return std::ptr::null_mut();
        }
        let q = unsafe { System.realloc(p, l, new) };
        if !q.is_null() {
            let now = LIVE.fetch_add(new as i64 - l.size() as i64, Relaxed) + new as i64 - l.size() as i64;
            PEAK.fetch_max(now, Relaxed);
            ALLOCS.fetch_add(1, Relaxed);
        }
        q
    }
}

/// Live heap bytes (requested sizes; the allocator's own overhead is not included).
pub fn live_bytes() -> i64 {
    LIVE.load(Relaxed)
}
pub fn peak_bytes() -> i64 {
    PEAK.load(Relaxed)
}
/// Allocations (and reallocations) since start.
pub fn allocations() -> u64 {
    ALLOCS.load(Relaxed)
}
pub fn limit_bytes() -> i64 {
    LIMIT.load(Relaxed)
}
pub fn set_limit_bytes(n: i64) {
    LIMIT.store(n.max(16 << 20), Relaxed);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The limit is enforced: an allocation past it fails (here through `try_reserve`, which
    /// reports the failure instead of aborting, so the test can observe it).
    #[test]
    fn allocation_past_the_limit_is_refused() {
        assert_eq!(limit_bytes(), DEFAULT_LIMIT_BYTES, "test builds keep the 1 GiB default");
        let mut v: Vec<u8> = Vec::new();
        assert!(v.try_reserve_exact(2 << 30).is_err(), "2 GiB must be refused under a 1 GiB limit");
        assert!(v.try_reserve_exact(1 << 20).is_ok(), "1 MiB is fine");
    }
}
