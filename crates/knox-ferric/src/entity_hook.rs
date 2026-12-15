//! The entity index (wall 6, `KNOX_FERRIC_ENTITY_INDEX=1`): constant-time entity removal for the
//! ECS engine, in `java/knox/ferric/EntityIndex.java`.
//!
//! Stock 42.22.2 removes an entity from `EngineEntityManager.entities` and from each
//! `EntityBucket.entities` holding it with `Array.removeValue(entity, true)`: a linear identity
//! scan over every entity in the loaded world. A chunk unload removes thousands at once, and in
//! the 64-player JFR run those scans were 19 to 47% of the samples in each of the three slowest
//! ticks. Four redirects (below) send the only writers of those two arrays to `EntityIndex`, which
//! keeps every entity's position in an identity map and calls the same `removeIndex`: the arrays
//! stay the stock arrays, element for element (`java/check/EntityIndexCheck.java`).
//!
//! This one lives in Java, not Rust: the work is a map update per add and remove, a few tens of
//! nanoseconds, and a JNI round trip for each would cost more than the map.
//!
//! Rust's part: register the redirects, arm the index on the first `ServerMap.preupdate` (the
//! main thread, which is then the only one served from the index), and read its counters when
//! the results are written. `EntityIndex` itself stays on the stock path until each of the four
//! sites has been seen once, so a redirect that did not apply leaves the game stock.
//! `KNOX_FERRIC_ENTITY_VERIFY=1` checks every indexed position against the stock scan;
//! `KNOX_FERRIC_ENTITY_CONTROL=1` is the negative control (positions go stale; the checks must
//! catch them). `KNOX_FERRIC_ENTITY_TIMED=1` times every removal on the main thread and closes
//! each tick's total from `ServerMap.preupdate` (`tick`). Without `KNOX_FERRIC_ENTITY_INDEX=1`
//! the redirects are still installed but every call is the stock scan: the off side of a pair,
//! with the same instrumentation. The time inside the removal path is what the index changes, and
//! it does not depend on how many zombies a run happens to have.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use crate::jni::{Env, JObject, JValue};

pub const ON: u32 = 1;
pub const VERIFY: u32 = 2;
pub const CONTROL: u32 = 4;
pub const TIMED: u32 = 8;

/// `EntityIndex` mode bits; 0 when off.
pub static MODE: AtomicU32 = AtomicU32::new(0);
static ARMED: AtomicBool = AtomicBool::new(false);
pub static INIT_FAILED_AT: Mutex<&'static str> = Mutex::new("");
/// `EntityIndex.OUT_LEN`.
pub const OUT_LEN: usize = 22;
static STATS: Mutex<Option<[i32; OUT_LEN]>> = Mutex::new(None);

/// `EntityIndex.stats` order, as results keys (`entity_index_<name>`).
pub const NAMES: [&str; OUT_LEN] = [
    "calls_engine_add",
    "calls_engine_remove",
    "calls_bucket_add",
    "calls_bucket_remove",
    "live",
    "indexed",
    "stock_path",
    "missing",
    "stale",
    "duplicates",
    "rebuilds",
    "rebuilt_elements",
    "other_thread",
    "verify_checked",
    "verify_differed",
    "max_array",
    "dropped",
    "timed_ticks",
    "timed_removals",
    "timed_total_us",
    "timed_max_tick_us",
    "timed_max_call_us",
];

/// Verify and control need the index on; timing works with it on or off.
pub fn mode_from(on: bool, verify: bool, control: bool, timed: bool) -> u32 {
    let t = if timed { TIMED } else { 0 };
    if !on {
        return t;
    }
    ON | if verify { VERIFY } else { 0 } | if control { CONTROL } else { 0 } | t
}

pub fn timed() -> bool {
    MODE.load(Ordering::Relaxed) & TIMED != 0
}

pub fn configure(mode: u32) {
    MODE.store(mode, Ordering::Relaxed);
}

/// A redirect: in `method` (owner, name, descriptor), every call of `call` goes to `EntityIndex`'s
/// static `to` (name, descriptor); `expect` call sites (42.22.2, `javap -c`).
pub struct Site {
    pub method: (&'static str, &'static str, &'static str),
    pub call: (&'static str, &'static str, &'static str),
    pub to: (&'static str, &'static str),
    pub expect: u32,
}

pub const TARGET: &str = "knox/ferric/EntityIndex";
const ARRAY: &str = "zombie/entity/util/Array";
const ADD: (&str, &str, &str) = (ARRAY, "add", "(Ljava/lang/Object;)V");
const REMOVE: (&str, &str, &str) = (ARRAY, "removeValue", "(Ljava/lang/Object;Z)Z");
const MEMBERSHIP: (&str, &str, &str) = ("zombie/entity/EntityBucket", "updateMembership", "(Lzombie/entity/GameEntity;)V");

pub const SITES: [Site; 4] = [
    Site {
        method: ("zombie/entity/EngineEntityManager", "addEntityInternal", "(Lzombie/entity/GameEntity;)V"),
        call: ADD,
        to: ("addEngine", "(Lzombie/entity/util/Array;Ljava/lang/Object;)V"),
        expect: 1,
    },
    Site {
        method: ("zombie/entity/EngineEntityManager", "removeEntityInternal", "(Lzombie/entity/GameEntity;)V"),
        call: REMOVE,
        to: ("removeEngine", "(Lzombie/entity/util/Array;Ljava/lang/Object;Z)Z"),
        expect: 1,
    },
    Site { method: MEMBERSHIP, call: ADD, to: ("addBucket", "(Lzombie/entity/util/Array;Ljava/lang/Object;)V"), expect: 1 },
    Site {
        method: MEMBERSHIP,
        call: REMOVE,
        to: ("removeBucket", "(Lzombie/entity/util/Array;Ljava/lang/Object;Z)Z"),
        expect: 1,
    },
];

/// A static replacement of an instance call takes the receiver first, then the call's arguments,
/// and returns the same type (ferric `redirect_call`).
pub fn redirect_descriptor_fits(receiver: &str, call_descriptor: &str, to_descriptor: &str) -> bool {
    let Some(args) = call_descriptor.strip_prefix('(') else {
        return false;
    };
    to_descriptor == format!("(L{receiver};{args}")
}

fn init_failed(step: &'static str) {
    *INIT_FAILED_AT.lock().unwrap_or_else(|e| e.into_inner()) = step;
}

/// Loads `EntityIndex` (a global reference) and resolves one static method.
///
/// # Safety
/// `env` must be the calling thread's `JNIEnv`, with no exception pending.
unsafe fn method(env: Env, name: &core::ffi::CStr, sig: &core::ffi::CStr) -> Option<(JObject, crate::jni::MethodId)> {
    unsafe {
        let class = env.load_class(c"knox.ferric.EntityIndex");
        if class.is_null() {
            return None;
        }
        let m = env.get_static_method_id(class, name, sig);
        if env.take_exception() || m.is_null() {
            env.delete_global_ref(class);
            return None;
        }
        Some((class, m))
    }
}

/// The index is asked for and not armed yet.
pub fn needs_arm() -> bool {
    MODE.load(Ordering::Relaxed) != 0 && !ARMED.load(Ordering::Relaxed)
}

/// The first call arms the index with the configured mode on this thread; later calls do nothing.
///
/// # Safety
/// `env` must be the calling thread's `JNIEnv`, with no exception pending.
pub unsafe fn arm_once(env: Env) {
    let mode = MODE.load(Ordering::Relaxed);
    if mode == 0 || ARMED.swap(true, Ordering::Relaxed) {
        return;
    }
    unsafe {
        let Some((class, arm)) = method(env, c"arm", c"(I)V") else {
            init_failed("load knox.ferric.EntityIndex or resolve arm");
            return;
        };
        env.call_static_void(class, arm, &[JValue { i: mode as i32 }]);
        if env.take_exception() {
            init_failed("EntityIndex.arm threw");
        }
        env.delete_global_ref(class);
    }
}

struct Ticker {
    class: JObject,
    m: crate::jni::MethodId,
}
// SAFETY: a JNI global reference and a method ID are valid on any thread; only the main loop's
// thread calls `tick`.
unsafe impl Send for Ticker {}
static TICKER: Mutex<Option<Ticker>> = Mutex::new(None);
static TICKER_FAILED: AtomicBool = AtomicBool::new(false);

/// Closes the tick that just ended (`measured`: it is one of the measured ticks). Once a tick,
/// from `ServerMap.preupdate`, after `arm_once`; the class and method are resolved once.
///
/// # Safety
/// `env` must be the calling thread's `JNIEnv`, with no exception pending.
pub unsafe fn tick(env: Env, measured: bool) {
    if !timed() || !ARMED.load(Ordering::Relaxed) || TICKER_FAILED.load(Ordering::Relaxed) {
        return;
    }
    let mut t = TICKER.lock().unwrap_or_else(|e| e.into_inner());
    if t.is_none() {
        match unsafe { method(env, c"tick", c"(Z)V") } {
            Some((class, m)) => *t = Some(Ticker { class, m }),
            None => {
                TICKER_FAILED.store(true, Ordering::Relaxed);
                init_failed("resolve EntityIndex.tick");
                return;
            }
        }
    }
    if let Some(tk) = t.as_ref() {
        unsafe {
            env.call_static_void(tk.class, tk.m, &[JValue { z: measured as u8 }]);
            if env.take_exception() {
                TICKER_FAILED.store(true, Ordering::Relaxed);
                init_failed("EntityIndex.tick threw");
            }
        }
    }
}

/// Reads `EntityIndex`'s counters for the results.
///
/// # Safety
/// `env` must be the calling thread's `JNIEnv`, with no exception pending.
pub unsafe fn read_stats(env: Env) {
    if MODE.load(Ordering::Relaxed) == 0 {
        return;
    }
    unsafe {
        let Some((class, stats)) = method(env, c"stats", c"([I)V") else {
            init_failed("resolve EntityIndex.stats");
            return;
        };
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

/// Results lines: the switches, then every counter if they were read.
pub fn snapshot() -> Option<[i32; OUT_LEN]> {
    *STATS.lock().unwrap_or_else(|e| e.into_inner())
}

pub fn report() -> String {
    let mode = MODE.load(Ordering::Relaxed);
    let mut s = format!(
        "entity_index_enabled={}\nentity_index_verify={}\nentity_index_control={}\nentity_index_timed={}\n",
        (mode & ON != 0) as u8,
        (mode & VERIFY != 0) as u8,
        (mode & CONTROL != 0) as u8,
        (mode & TIMED != 0) as u8
    );
    if let Some(v) = *STATS.lock().unwrap_or_else(|e| e.into_inner()) {
        for (name, x) in NAMES.iter().zip(v) {
            s += &format!("entity_index_{name}={x}\n");
        }
    }
    let failed = *INIT_FAILED_AT.lock().unwrap_or_else(|e| e.into_inner());
    if !failed.is_empty() {
        s += &format!("entity_index_init_failed_at={}\n", failed.replace(' ', "_"));
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_redirect_takes_the_array_first_and_returns_the_calls_type() {
        for s in &SITES {
            assert!(redirect_descriptor_fits(s.call.0, s.call.2, s.to.1), "{} -> {}", s.call.1, s.to.0);
            assert!(s.expect == 1);
        }
        // Control: the check rejects a target without the receiver, with the wrong return type,
        // or with another receiver.
        assert!(!redirect_descriptor_fits(ARRAY, "(Ljava/lang/Object;)V", "(Ljava/lang/Object;)V"));
        assert!(!redirect_descriptor_fits(ARRAY, "(Ljava/lang/Object;Z)Z", "(Lzombie/entity/util/Array;Ljava/lang/Object;Z)V"));
        assert!(!redirect_descriptor_fits(ARRAY, "(Ljava/lang/Object;)V", "(Ljava/util/List;Ljava/lang/Object;)V"));
        // Four distinct targets, so EntityIndex can tell the sites apart.
        let mut names: Vec<_> = SITES.iter().map(|s| s.to.0).collect();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), 4);
    }

    /// The Java side's counter count and order are the ones read here.
    #[test]
    fn java_counters_match() {
        let java = include_str!("../java/knox/ferric/EntityIndex.java");
        assert!(java.contains(&format!("OUT_LEN = {OUT_LEN};")), "EntityIndex.OUT_LEN is not {OUT_LEN}");
        let order = "addE, removeE, addB, removeB, live() ? 1 : 0, indexed, stockPath, missing, stale,\n                duplicates, rebuilds, rebuiltElements, otherThread, verifyChecked, verifyDiffered, maxSize, dropped,\n                winTicks, winCalls, winNanos / 1000, winMaxTick / 1000, winMaxCall / 1000";
        assert!(java.contains(order), "EntityIndex.stats changed order");
        for s in &SITES {
            assert!(java.contains(&format!("public static {} {}(Array<Object> a, Object e", if s.to.1.ends_with('V') { "void" } else { "boolean" }, s.to.0)));
        }
    }

    #[test]
    fn modes_and_report() {
        assert_eq!(mode_from(false, true, true, false), 0);
        assert_eq!(mode_from(true, false, false, false), ON);
        assert_eq!(mode_from(true, true, true, false), ON | VERIFY | CONTROL);
        // Timing alone: the redirects with the stock path (the off side of a timed pair).
        assert_eq!(mode_from(false, true, true, true), TIMED);
        assert_eq!(mode_from(true, false, false, true), ON | TIMED);
        let java = include_str!("../java/knox/ferric/EntityIndex.java");
        assert!(java.contains("public static final int TIMED = 8;") && java.contains("public static void tick(boolean measured)"));
        assert!(java.contains("return (mode & ON) != 0 && addE > 0"), "live() must need ON, or TIMED alone would index");
        assert_eq!(NAMES.len(), OUT_LEN);
        let mut seen = NAMES.to_vec();
        seen.sort_unstable();
        seen.dedup();
        assert_eq!(seen.len(), OUT_LEN, "repeated counter name");
    }
}
