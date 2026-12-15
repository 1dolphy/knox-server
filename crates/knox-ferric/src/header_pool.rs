//! Per-thread bit-header pools (wall 0h, `KNOX_FERRIC_HEADER_POOL=1`), in
//! `java/knox/ferric/HeaderPool.java`.
//!
//! 42.22.2 serialises every chunk, square and object with `zombie.util.io.BitHeader` headers,
//! taken from and given back to four `ConcurrentLinkedDeque`s shared by the main, `LoadChunk`
//! and `SaveChunk` threads. With 300 players `PlayerDownloadServer.update` (the chunk downloads,
//! on the main thread) was 10.2% of the main thread's samples, and `ConcurrentLinkedDeque.poll`
//! under `BitHeader.allocWrite` about 4.4% of all of them (JFR, part 4 series 8).
//!
//! Five redirects: the four `poll` calls in `BitHeader.getHeader` and the `offer` call in each
//! header class's `release()` go to `HeaderPool`, which keeps a small stack per thread and per
//! deque and falls back to the stock deque when its stack is empty or full. The bytes written do
//! not change: stock `release()` resets the header before giving it back, and `getHeader` sets
//! its buffer and write flag on whatever it gets, so a reused header is the same as a new one
//! (`java/check/HeaderPoolCheck.java` writes one workload both ways with the game's own classes).
//!
//! `KNOX_FERRIC_HEADER_POOL_REDIRECT=1` without `KNOX_FERRIC_HEADER_POOL=1` installs the redirects
//! with every call passed to the stock deque: the counting without the pool. `HeaderPool` reads
//! `KNOX_FERRIC_HEADER_POOL` itself, with the same rule as here (exactly "1").

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::entity_hook::Site;
use crate::jni::{Env, JValue};

/// Redirects asked for (the pool, or its stock-path control).
pub static INSTALLED: AtomicBool = AtomicBool::new(false);
/// The pool itself asked for (`KNOX_FERRIC_HEADER_POOL=1`).
pub static POOL: AtomicBool = AtomicBool::new(false);
pub static INIT_FAILED_AT: Mutex<&'static str> = Mutex::new("");
/// `HeaderPool.OUT_LEN`.
pub const OUT_LEN: usize = 9;
static STATS: Mutex<Option<[i32; OUT_LEN]>> = Mutex::new(None);

/// `HeaderPool.stats` order, as results keys (`header_pool_<name>`).
pub const NAMES: [&str; OUT_LEN] = [
    "java_on",
    "threads",
    "threads_without_stacks",
    "polls_own_stack",
    "polls_stock_deque",
    "polls_empty",
    "offers_kept",
    "offers_to_stock_deque",
    "calls_while_off",
];

pub const TARGET: &str = "knox/ferric/HeaderPool";
const DEQUE: &str = "java/util/concurrent/ConcurrentLinkedDeque";
const POLL: (&str, &str, &str) = (DEQUE, "poll", "()Ljava/lang/Object;");
const OFFER: (&str, &str, &str) = (DEQUE, "offer", "(Ljava/lang/Object;)Z");
const TO_POLL: (&str, &str) = ("poll", "(Ljava/util/concurrent/ConcurrentLinkedDeque;)Ljava/lang/Object;");
const TO_OFFER: (&str, &str) = ("offer", "(Ljava/util/concurrent/ConcurrentLinkedDeque;Ljava/lang/Object;)Z");

const fn release(class: &'static str) -> Site {
    Site { method: (class, "release", "()V"), call: OFFER, to: TO_OFFER, expect: 1 }
}

/// 42.22.2 (`javap -c`): `getHeader` polls once per size; each `release()` offers once.
/// `BitHeader.debug_print` reads the deques' sizes and is left alone.
pub const SITES: [Site; 5] = [
    Site {
        method: (
            "zombie/util/io/BitHeader",
            "getHeader",
            "(Lzombie/util/io/BitHeader$HeaderSize;Ljava/nio/ByteBuffer;Z)Lzombie/util/io/BitHeader$BitHeaderBase;",
        ),
        call: POLL,
        to: TO_POLL,
        expect: 4,
    },
    release("zombie/util/io/BitHeader$BitHeaderByte"),
    release("zombie/util/io/BitHeader$BitHeaderShort"),
    release("zombie/util/io/BitHeader$BitHeaderInt"),
    release("zombie/util/io/BitHeader$BitHeaderLong"),
];

/// `pool`: the value of `KNOX_FERRIC_HEADER_POOL` is exactly "1" (`HeaderPool`'s own rule).
/// `redirect`: `KNOX_FERRIC_HEADER_POOL_REDIRECT=1`, the redirects without the pool.
pub fn configure(pool: bool, redirect: bool) {
    POOL.store(pool, Ordering::Relaxed);
    INSTALLED.store(pool || redirect, Ordering::Relaxed);
}

/// `HeaderPool`'s rule for `KNOX_FERRIC_HEADER_POOL`.
pub fn pool_asked(value: Option<&str>) -> bool {
    value == Some("1")
}

fn init_failed(step: &'static str) {
    *INIT_FAILED_AT.lock().unwrap_or_else(|e| e.into_inner()) = step;
}

/// Reads `HeaderPool`'s counters for the results.
///
/// # Safety
/// `env` must be the calling thread's `JNIEnv`, with no exception pending.
pub unsafe fn read_stats(env: Env) {
    if !INSTALLED.load(Ordering::Relaxed) {
        return;
    }
    unsafe {
        let class = env.load_class(c"knox.ferric.HeaderPool");
        if class.is_null() {
            init_failed("load knox.ferric.HeaderPool");
            return;
        }
        let stats = env.get_static_method_id(class, c"stats", c"([I)V");
        if env.take_exception() || stats.is_null() {
            env.delete_global_ref(class);
            init_failed("resolve HeaderPool.stats");
            return;
        }
        let arr = env.new_int_array(OUT_LEN as i32);
        if !arr.is_null() && !env.take_exception() {
            env.call_static_void(class, stats, &[JValue { l: arr }]);
            if !env.take_exception() {
                let mut out = [0i32; OUT_LEN];
                env.get_int_array_region(arr, 0, &mut out);
                if !env.take_exception() {
                    *STATS.lock().unwrap_or_else(|e| e.into_inner()) = Some(out);
                }
            }
            env.delete_local_ref(arr);
        }
        env.take_exception();
        env.delete_global_ref(class);
    }
}

/// Polls served without the stock deque, as a share of all polls, when the counters were read.
pub fn own_stack_share(v: &[i32; OUT_LEN]) -> Option<f64> {
    let polls = v[3] as f64 + v[4] as f64 + v[5] as f64;
    (polls > 0.0).then(|| v[3] as f64 / polls)
}

pub fn snapshot() -> Option<[i32; OUT_LEN]> {
    *STATS.lock().unwrap_or_else(|e| e.into_inner())
}

pub fn report() -> String {
    let mut s = format!(
        "header_pool_installed={}\nheader_pool_asked={}\n",
        INSTALLED.load(Ordering::Relaxed) as u8,
        POOL.load(Ordering::Relaxed) as u8
    );
    if let Some(v) = *STATS.lock().unwrap_or_else(|e| e.into_inner()) {
        for (name, x) in NAMES.iter().zip(v) {
            s += &format!("header_pool_{name}={x}\n");
        }
        if let Some(r) = own_stack_share(&v) {
            s += &format!("header_pool_own_stack_share={r:.4}\n");
        }
    }
    let failed = *INIT_FAILED_AT.lock().unwrap_or_else(|e| e.into_inner());
    if !failed.is_empty() {
        s += &format!("header_pool_init_failed_at={}\n", failed.replace(' ', "_"));
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entity_hook::redirect_descriptor_fits;

    #[test]
    fn redirects_take_the_deque_first_and_match_the_java_side() {
        let java = include_str!("../java/knox/ferric/HeaderPool.java");
        for s in &SITES {
            assert!(redirect_descriptor_fits(s.call.0, s.call.2, s.to.1), "{} -> {}", s.call.1, s.to.0);
        }
        // Control: the check rejects a poll target without the deque, and an offer target
        // returning void.
        assert!(!redirect_descriptor_fits(DEQUE, POLL.2, "()Ljava/lang/Object;"));
        assert!(!redirect_descriptor_fits(DEQUE, OFFER.2, "(Ljava/util/concurrent/ConcurrentLinkedDeque;Ljava/lang/Object;)V"));
        assert!(java.contains("public static Object poll(ConcurrentLinkedDeque<?> d)"));
        assert!(java.contains("public static boolean offer(ConcurrentLinkedDeque<?> d, Object o)"));
        assert!(java.contains(&format!("OUT_LEN = {OUT_LEN};")));
        assert!(java.contains("long[] v = {on ? 1 : 0, threads, unpooled, lp, sp, ep, lo, so, off};"), "HeaderPool.stats changed order");
        assert!(java.contains("\"1\".equals(System.getenv(\"KNOX_FERRIC_HEADER_POOL\"))"), "HeaderPool's switch rule changed");
    }

    /// Four polls in `getHeader` (one per size) and one offer in each of the four header classes.
    #[test]
    fn sites_cover_every_size_once() {
        assert_eq!(SITES[0].expect, 4);
        let mut classes: Vec<_> = SITES[1..].iter().map(|s| s.method.0).collect();
        classes.sort_unstable();
        classes.dedup();
        assert_eq!(classes.len(), 4);
        for s in &SITES[1..] {
            assert_eq!((s.method.1, s.method.2, s.call, s.expect), ("release", "()V", OFFER, 1));
        }
        assert_eq!(SITES.iter().map(|s| s.expect).sum::<u32>(), 8);
    }

    #[test]
    fn switches_and_share() {
        assert!(pool_asked(Some("1")));
        // Control: anything else is off on both sides.
        for v in [None, Some("0"), Some("true"), Some("2"), Some(" 1"), Some("")] {
            assert!(!pool_asked(v), "{v:?}");
        }
        configure(false, false);
        assert!(!INSTALLED.load(Ordering::Relaxed));
        configure(false, true);
        assert!(INSTALLED.load(Ordering::Relaxed) && !POOL.load(Ordering::Relaxed));
        configure(true, false);
        assert!(INSTALLED.load(Ordering::Relaxed) && POOL.load(Ordering::Relaxed));
        configure(false, false);
        let mut v = [0; OUT_LEN];
        assert_eq!(own_stack_share(&v), None);
        v[3] = 90;
        v[4] = 6;
        v[5] = 4;
        assert_eq!(own_stack_share(&v), Some(0.9));
        assert_eq!(NAMES.len(), OUT_LEN);
        let mut seen = NAMES.to_vec();
        seen.sort_unstable();
        seen.dedup();
        assert_eq!(seen.len(), OUT_LEN, "repeated counter name");
    }
}
