//! The server tick rate (wall 5, `KNOX_FERRIC_TICK_HZ`), in `java/knox/ferric/TickGate.java`.
//!
//! The 42.22.2 dedicated server ticks when `limit.Check()` passes, `limit` being
//! `new UpdateLimit(100L)` in `GameServer.main`: 10 Hz from that long literal. ferric can rewrite
//! int literals only, and `setLockFPS(10)` (hooked first, in part 4) only seeds the loop's FPS
//! estimate: the 20 Hz runs with that hook alone kept a 100 ms period. So the four
//! `UpdateLimit.Check()` calls in `GameServer.main` are redirected to `TickGate.check`, which
//! gives the stock tick limiter the asked period with its own `setUpdatePeriod`. The one
//! per-tick rule that does not follow the measured period, the server's
//! `AdjustForFramerate(n) = n / 3`, is scaled by `hz / 10` in `TickGate.adjust`.
//!
//! One more per-tick rule is an int literal: `IsoPhysicsObject.update` uses 10 for the server's
//! rate (`INT_SITES`), patched to the asked rate.
//!
//! `KNOX_FERRIC_TICK_GATE=1` installs the same redirects at 10 Hz (period and chances unchanged),
//! so a 10 Hz control run carries the same instrumentation: the world clock in game milliseconds
//! per real second over the measured ticks (`TickGate.mark` at the first, `stats` at the end).

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::Instant;

use crate::jni::{Env, JObject, JValue, MethodId};

/// Redirects installed (a rate other than 10 Hz, or `KNOX_FERRIC_TICK_GATE=1`).
pub static GATE: AtomicBool = AtomicBool::new(false);
static HZ: AtomicU32 = AtomicU32::new(10);
static ARMED: AtomicBool = AtomicBool::new(false);
static MARKED: AtomicBool = AtomicBool::new(false);
static MARK_AT: Mutex<Option<Instant>> = Mutex::new(None);
pub static INIT_FAILED_AT: Mutex<&'static str> = Mutex::new("");
/// `TickGate.OUT_LEN`.
pub const OUT_LEN: usize = 7;
static STATS: Mutex<Option<([i32; OUT_LEN], f64)>> = Mutex::new(None);

pub const TARGET: &str = "knox/ferric/TickGate";

/// (method, call, target (name, descriptor), call sites in 42.22.2 by `javap -c`).
pub type Site = ((&'static str, &'static str, &'static str), (&'static str, &'static str, &'static str), (&'static str, &'static str), u32);

pub const SITES: [Site; 2] = [
    (
        ("zombie/network/GameServer", "main", "([Ljava/lang/String;)V"),
        ("zombie/core/utils/UpdateLimit", "Check", "()Z"),
        ("check", "(Lzombie/core/utils/UpdateLimit;)Z"),
        4,
    ),
    (
        ("zombie/core/random/Rand", "AdjustForFramerate", "(I)I"),
        ("zombie/core/random/RandStandard", "AdjustForFramerate", "(I)I"),
        ("adjust", "(Lzombie/core/random/RandStandard;I)I"),
        1,
    ),
];

/// Int literals that hold the server's 10 Hz (42.22.2, `javap -c`): (class, method, descriptor,
/// stock value, sites). `IsoPhysicsObject.update` (thrown and flying objects) steps by
/// `30 / fps` with `fps = GameServer.server ? 10 : getLockFPS()`; the 10 becomes the asked rate.
pub const INT_SITES: [(&str, &str, &str, i32, u32); 1] = [("zombie/iso/IsoPhysicsObject", "update", "()V", 10, 1)];

pub fn configure(hz: u32, force: bool) {
    HZ.store(hz, Ordering::Relaxed);
    GATE.store(hz != 10 || force, Ordering::Relaxed);
}

pub fn hz() -> u32 {
    HZ.load(Ordering::Relaxed)
}

fn init_failed(step: &'static str) {
    *INIT_FAILED_AT.lock().unwrap_or_else(|e| e.into_inner()) = step;
}

/// # Safety
/// `env` must be the calling thread's `JNIEnv`, with no exception pending.
unsafe fn method(env: Env, name: &core::ffi::CStr, sig: &core::ffi::CStr) -> Option<(JObject, MethodId)> {
    unsafe {
        let class = env.load_class(c"knox.ferric.TickGate");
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

/// # Safety
/// `env` must be the calling thread's `JNIEnv`, with no exception pending.
unsafe fn call_once(env: Env, flag: &AtomicBool, name: &core::ffi::CStr, sig: &core::ffi::CStr, args: &[JValue], what: &'static str) {
    if !GATE.load(Ordering::Relaxed) || flag.swap(true, Ordering::Relaxed) {
        return;
    }
    unsafe {
        let Some((class, m)) = method(env, name, sig) else {
            init_failed(what);
            return;
        };
        env.call_static_void(class, m, args);
        if env.take_exception() {
            init_failed(what);
        }
        env.delete_global_ref(class);
    }
}

/// Arms `TickGate` with the asked rate (first call only). Called from the `setLockFPS` hook,
/// which `GameServer.main` reaches before its loop's first `Check`.
///
/// # Safety
/// `env` must be the calling thread's `JNIEnv`, with no exception pending.
pub unsafe fn arm_once(env: Env) {
    unsafe { call_once(env, &ARMED, c"arm", c"(I)V", &[JValue { i: hz() as i32 }], "TickGate.arm") };
}

pub fn needs_mark() -> bool {
    GATE.load(Ordering::Relaxed) && !MARKED.load(Ordering::Relaxed)
}

/// Notes the world clock at the first measured tick.
///
/// # Safety
/// `env` must be the calling thread's `JNIEnv`, with no exception pending.
pub unsafe fn mark_once(env: Env) {
    if !needs_mark() {
        return;
    }
    *MARK_AT.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
    unsafe { call_once(env, &MARKED, c"mark", c"()V", &[], "TickGate.mark") };
}

/// Reads `TickGate`'s counters and the game time since the mark.
///
/// # Safety
/// `env` must be the calling thread's `JNIEnv`, with no exception pending.
pub unsafe fn read_stats(env: Env) {
    if !GATE.load(Ordering::Relaxed) {
        return;
    }
    let real_ms = MARK_AT.lock().unwrap_or_else(|e| e.into_inner()).map_or(-1.0, |t| t.elapsed().as_secs_f64() * 1000.0);
    unsafe {
        let Some((class, stats)) = method(env, c"stats", c"([I)V") else {
            init_failed("resolve TickGate.stats");
            return;
        };
        let arr = env.new_int_array(OUT_LEN as i32);
        if !arr.is_null() && !env.take_exception() {
            env.call_static_void(class, stats, &[JValue { l: arr }]);
            if !env.take_exception() {
                let mut out = [0i32; OUT_LEN];
                env.get_int_array_region(arr, 0, &mut out);
                if !env.take_exception() {
                    *STATS.lock().unwrap_or_else(|e| e.into_inner()) = Some((out, real_ms));
                }
            }
            env.delete_local_ref(arr);
        }
        env.take_exception();
        env.delete_global_ref(class);
    }
}

/// Game milliseconds per real second, or None when either clock is missing.
pub fn clock_rate(game_ms: i32, real_ms: f64) -> Option<f64> {
    (game_ms >= 0 && real_ms > 0.0).then_some(game_ms as f64 / real_ms * 1000.0)
}

pub fn report() -> String {
    let mut s = format!("tick_gate_enabled={}\ntick_gate_hz={}\n", GATE.load(Ordering::Relaxed) as u8, hz());
    if let Some((v, real_ms)) = *STATS.lock().unwrap_or_else(|e| e.into_inner()) {
        let names = ["tick_checks", "other_checks", "period_sets", "adjust_calls", "adjust_scaled", "period_ms", "game_ms"];
        for (name, x) in names.iter().zip(v) {
            s += &format!("tick_gate_{name}={x}\n");
        }
        s += &format!("tick_gate_real_ms={real_ms:.0}\n");
        if let Some(r) = clock_rate(v[6], real_ms) {
            s += &format!("tick_gate_game_ms_per_real_s={r:.1}\n");
        }
    }
    let failed = *INIT_FAILED_AT.lock().unwrap_or_else(|e| e.into_inner());
    if !failed.is_empty() {
        s += &format!("tick_gate_init_failed_at={}\n", failed.replace(' ', "_"));
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entity_hook::redirect_descriptor_fits;

    #[test]
    fn redirects_take_the_receiver_first_and_match_the_java_side() {
        let java = include_str!("../java/knox/ferric/TickGate.java");
        for (_, call, to, expect) in &SITES {
            assert!(redirect_descriptor_fits(call.0, call.2, to.1), "{} -> {}", call.1, to.0);
            assert!(*expect >= 1);
        }
        assert!(java.contains("public static boolean check(UpdateLimit u)"));
        assert!(java.contains("public static int adjust(RandStandard r, int n)"));
        assert!(java.contains(&format!("OUT_LEN = {OUT_LEN};")));
        assert!(java.contains("STOCK_TICK_MS = 100L;"));
    }

    #[test]
    fn gate_and_clock() {
        configure(10, false);
        assert!(!GATE.load(Ordering::Relaxed));
        configure(10, true);
        assert!(GATE.load(Ordering::Relaxed));
        configure(20, false);
        assert!(GATE.load(Ordering::Relaxed) && hz() == 20);
        configure(10, false);
        // 30 game minutes per real minute, i.e. 30 000 game ms per real second.
        assert_eq!(clock_rate(1_800_000, 60_000.0), Some(30_000.0));
        assert_eq!(clock_rate(-1, 60_000.0), None);
        assert_eq!(clock_rate(5, 0.0), None);
    }
}
