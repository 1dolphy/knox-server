//! `KNOX_FERRIC_AUTH_FILTER=1`: the zombie-ownership filter.
//!
//! Every tick `NetworkZombiePacker.updateAuth()` asks `NetworkZombieManager.updateAuth(zombie)`
//! about every zombie in the cell. For a zombie whose owner did not change in the last two
//! seconds, that walks every connection and every player slot in it. At 64 players the loop costs
//! about 1.8 ms a tick, and it grows as zombies times players. `java/knox/ferric/AuthRedirect.java`
//! explains the redirects that let the stock decision walk only a zombie's candidate connections
//! (`auth.rs` computes them). The stock code still makes every choice.
//!
//! * Hook on `NetworkZombiePacker.updateAuth()V`: `AuthRedirect.snapshot` copies every zombie's
//!   and every connected player's position (one call). `auth::build` finds each zombie's
//!   candidates. Two `SetIntArrayRegion` calls and `AuthRedirect.arm` hand them over. Then the
//!   stock loop runs, and `AuthRedirect.disarm` ends the tick and returns the counters.
//! * Probe mode: until one tick shows every redirect in place (the redirected `size`, `get` and
//!   `isReanimatedPlayer` reached on the armed list), nothing is filtered.
//! * Anything unexpected (a Java exception in our calls, another thread, a nested call) leaves
//!   that tick on the stock path and is counted.
//!
//! `KNOX_FERRIC_AUTH_VERIFY=1` checks the claim on the running server (`AuthRedirect.check`).
//! `KNOX_FERRIC_AUTH_SHRINK` (tiles, default 0) shrinks every box for the negative control.
//! The boxes otherwise get a 1-tile margin, so they can only add candidates.

use core::ffi::c_void;
use std::cell::Cell;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

use crate::auth::{self, Candidates, Scratch};
use crate::jni::{Env, JObject, JValue, MethodId};
use crate::{API, API_OK, CallInfo, HOOK_PANICKED, RawCall, RawValue, ferric_log, proceed};

pub static ON: AtomicBool = AtomicBool::new(false);
pub static VERIFY: AtomicBool = AtomicBool::new(false);
static SHRINK_BITS: AtomicU32 = AtomicU32::new(0);
/// Every redirect was seen in place; filtering is live.
pub static PROVEN: AtomicBool = AtomicBool::new(false);

// Per-tick sums, drained by `on_postupdate`.
pub static CALLS: AtomicU64 = AtomicU64::new(0);
pub static ZOMBIES: AtomicU64 = AtomicU64::new(0);
pub static FILTERED: AtomicU64 = AtomicU64::new(0);
/// Candidate connections handed over, summed over the zombies.
pub static CAND: AtomicU64 = AtomicU64::new(0);
/// Zombies times connections: what the stock loop would walk for the same zombies.
pub static STOCK_CONNS: AtomicU64 = AtomicU64::new(0);
pub static HOOK_NS: AtomicU64 = AtomicU64::new(0);
// Run totals.
pub static PASSED: AtomicU64 = AtomicU64::new(0);
pub static RESYNCED: AtomicU64 = AtomicU64::new(0);
pub static PROBE_TICKS: AtomicU64 = AtomicU64::new(0);
pub static SWITCH_TICKS: AtomicU64 = AtomicU64::new(0);
pub static FALLBACKS: AtomicU64 = AtomicU64::new(0);
pub static OTHER_THREAD: AtomicU64 = AtomicU64::new(0);
pub static NESTED: AtomicU64 = AtomicU64::new(0);
pub static THROWN: AtomicU64 = AtomicU64::new(0);
pub static VERIFY_CHECKED: AtomicU64 = AtomicU64::new(0);
pub static VERIFY_MISSED: AtomicU64 = AtomicU64::new(0);
/// Verify mode: players of kept connections the stock test accepted (a control means something
/// only when there are some).
pub static VERIFY_KEPT: AtomicU64 = AtomicU64::new(0);
pub static VERIFY_BAD_ORDER: AtomicU64 = AtomicU64::new(0);
pub static INIT_FAILED_AT: Mutex<&'static str> = Mutex::new("");

/// `AuthRedirect.OUT_LEN`.
const OUT_LEN: usize = 10;
/// Tiles added to every box (before any shrink): `f32` slack, never a narrower set.
const MARGIN: f32 = 1.0;
/// No server has this many zombies or players; larger counts are treated as a fault.
const MAX_COUNT: i32 = 1 << 26;

pub fn configure(on: bool, verify: bool, shrink: f32) {
    ON.store(on, Ordering::Relaxed);
    VERIFY.store(on && verify, Ordering::Relaxed);
    SHRINK_BITS.store(shrink.to_bits(), Ordering::Relaxed);
}

pub fn shrink() -> f32 {
    f32::from_bits(SHRINK_BITS.load(Ordering::Relaxed))
}

/// A Java `int[]` or `float[]` (global reference) that grows to powers of two.
struct Arr {
    obj: JObject,
    cap: usize,
    float: bool,
}

impl Arr {
    /// # Safety
    /// `env` is the calling thread's, no exception pending.
    unsafe fn new(env: Env, cap: usize, float: bool) -> Option<Arr> {
        let mut a = Arr { obj: core::ptr::null_mut(), cap: 0, float };
        unsafe { a.ensure(env, cap) }.ok()?;
        Some(a)
    }

    /// At least `len` elements (contents not kept).
    ///
    /// # Safety
    /// `env` is the calling thread's, no exception pending.
    unsafe fn ensure(&mut self, env: Env, len: usize) -> Result<(), ()> {
        if len <= self.cap && !self.obj.is_null() {
            return Ok(());
        }
        if len > MAX_COUNT as usize * 2 {
            return Err(());
        }
        let cap = len.next_power_of_two().max(64);
        unsafe {
            let local = if self.float { env.new_float_array(cap as i32) } else { env.new_int_array(cap as i32) };
            if local.is_null() || env.take_exception() {
                return Err(());
            }
            let global = env.new_global_ref(local);
            env.delete_local_ref(local);
            if global.is_null() || env.take_exception() {
                return Err(());
            }
            if !self.obj.is_null() {
                env.delete_global_ref(self.obj);
            }
            self.obj = global;
            self.cap = cap;
        }
        Ok(())
    }
}

struct State {
    env: Env,
    class: JObject,
    m_snapshot: MethodId,
    m_arm: MethodId,
    m_disarm: MethodId,
    zxy: Arr,
    pxy: Arr,
    pinfo: Arr,
    need: Arr,
    start: Arr,
    cand: Arr,
    out: Arr,
    zbuf: Vec<f32>,
    pbuf: Vec<f32>,
    ibuf: Vec<i32>,
    scratch: Scratch,
    cands: Candidates,
}

// SAFETY: global references and JNI IDs only; `env` is used only after checking it is the
// calling thread's.
unsafe impl Send for State {}

static STATE: Mutex<Option<State>> = Mutex::new(None);

thread_local! {
    static DEPTH: Cell<u32> = const { Cell::new(0) };
}

fn init_failed(step: &'static str) -> Option<State> {
    *INIT_FAILED_AT.lock().unwrap_or_else(|e| e.into_inner()) = step;
    None
}

/// # Safety
/// `env` must be the calling thread's `JNIEnv`, with no exception pending.
unsafe fn new_state(env: Env) -> Option<State> {
    unsafe {
        let class = env.load_class(c"knox.ferric.AuthRedirect");
        if class.is_null() {
            return init_failed("load knox.ferric.AuthRedirect");
        }
        let m_snapshot = env.get_static_method_id(class, c"snapshot", c"([F[F[I[I)I");
        let m_arm = env.get_static_method_id(class, c"arm", c"([I[IZZ)V");
        let m_disarm = env.get_static_method_id(class, c"disarm", c"([I)V");
        if env.take_exception() || m_snapshot.is_null() || m_arm.is_null() || m_disarm.is_null() {
            env.delete_global_ref(class);
            return init_failed("resolve AuthRedirect's methods");
        }
        let arrs = (
            Arr::new(env, 2048, true),
            Arr::new(env, 256, true),
            Arr::new(env, 256, false),
            Arr::new(env, 4, false),
            Arr::new(env, 1024, false),
            Arr::new(env, 4096, false),
            Arr::new(env, OUT_LEN, false),
        );
        let (Some(zxy), Some(pxy), Some(pinfo), Some(need), Some(start), Some(cand), Some(out)) = arrs else {
            return init_failed("allocate the hand-over arrays");
        };
        Some(State {
            env,
            class,
            m_snapshot,
            m_arm,
            m_disarm,
            zxy,
            pxy,
            pinfo,
            need,
            start,
            cand,
            out,
            zbuf: Vec::new(),
            pbuf: Vec::new(),
            ibuf: Vec::new(),
            scratch: Scratch::default(),
            cands: Candidates::default(),
        })
    }
}

/// Snapshot, candidates, arm. `Ok(true)`: armed; `Ok(false)`: the stock path this tick on
/// purpose (`SwitchZombiesOwnershipEachUpdate` is on).
///
/// # Safety
/// `st.env` is the calling thread's, no exception pending.
unsafe fn prepare(st: &mut State, probe: bool) -> Result<bool, ()> {
    let env = st.env;
    unsafe {
        let mut need = [0i32; 4];
        let mut rc = -2;
        for _ in 0..2 {
            rc = env.call_static_int(
                st.class,
                st.m_snapshot,
                &[JValue { l: st.zxy.obj }, JValue { l: st.pxy.obj }, JValue { l: st.pinfo.obj }, JValue { l: st.need.obj }],
            );
            if env.take_exception() {
                return Err(());
            }
            if rc == -1 {
                return Ok(false);
            }
            env.get_int_array_region(st.need.obj, 0, &mut need);
            if env.take_exception() || need.iter().any(|&v| !(0..=MAX_COUNT).contains(&v)) {
                return Err(());
            }
            if rc != -2 {
                break;
            }
            st.zxy.ensure(env, 2 * need[0] as usize)?;
            st.pxy.ensure(env, 2 * need[1] as usize)?;
            st.pinfo.ensure(env, 2 * need[1] as usize)?;
        }
        if rc != 0 {
            return Err(());
        }
        let (nz, np, m) = (need[0] as usize, need[1] as usize, need[2] as usize);
        if 2 * nz > st.zxy.cap || 2 * np > st.pxy.cap || 2 * np > st.pinfo.cap {
            return Err(());
        }
        st.zbuf.resize(2 * nz, 0.0);
        st.pbuf.resize(2 * np, 0.0);
        st.ibuf.resize(2 * np, 0);
        env.get_float_array_region(st.zxy.obj, 0, &mut st.zbuf);
        env.get_float_array_region(st.pxy.obj, 0, &mut st.pbuf);
        env.get_int_array_region(st.pinfo.obj, 0, &mut st.ibuf);
        if env.take_exception() {
            return Err(());
        }
        auth::build(&st.zbuf, &st.pbuf, &st.ibuf, m, MARGIN - shrink(), &mut st.scratch, &mut st.cands);
        st.start.ensure(env, st.cands.start.len())?;
        st.cand.ensure(env, st.cands.cand.len().max(1))?;
        env.set_int_array_region(st.start.obj, 0, &st.cands.start);
        env.set_int_array_region(st.cand.obj, 0, &st.cands.cand);
        if env.take_exception() {
            return Err(());
        }
        env.call_static_void(
            st.class,
            st.m_arm,
            &[
                JValue { l: st.start.obj },
                JValue { l: st.cand.obj },
                JValue { z: probe as u8 },
                JValue { z: VERIFY.load(Ordering::Relaxed) as u8 },
            ],
        );
        if env.take_exception() {
            return Err(());
        }
        ZOMBIES.fetch_add(nz as u64, Ordering::Relaxed);
        CAND.fetch_add(st.cands.cand.len() as u64, Ordering::Relaxed);
        STOCK_CONNS.fetch_add((nz * m) as u64, Ordering::Relaxed);
        Ok(true)
    }
}

/// `AuthRedirect.disarm`, with any exception the stock call left set aside and re-raised.
/// Returns the counters, or `None` if our own call failed.
///
/// # Safety
/// `st.env` is the calling thread's.
unsafe fn disarm(st: &mut State) -> Option<[i32; OUT_LEN]> {
    let env = st.env;
    unsafe {
        let thrown = env.exception_occurred();
        if !thrown.is_null() {
            env.exception_clear();
        }
        env.call_static_void(st.class, st.m_disarm, &[JValue { l: st.out.obj }]);
        let mut out = [0i32; OUT_LEN];
        let ok = !env.take_exception() && {
            env.get_int_array_region(st.out.obj, 0, &mut out);
            !env.take_exception()
        };
        if !thrown.is_null() {
            env.throw(thrown);
            env.delete_local_ref(thrown);
            THROWN.fetch_add(1, Ordering::Relaxed);
        }
        ok.then_some(out)
    }
}

/// `NetworkZombiePacker.updateAuth()V`.
pub unsafe extern "C" fn on_update_auth(_user: *mut c_void, call: *mut RawCall, ret: *mut RawValue) -> i32 {
    catch_unwind(AssertUnwindSafe(|| {
        let Some(api) = (unsafe { API.load(Ordering::Acquire).as_ref() }) else {
            return HOOK_PANICKED;
        };
        if !ON.load(Ordering::Relaxed) {
            return proceed(api, call, ret);
        }
        let mut info = CallInfo::empty();
        if unsafe { (api.call_info)(call, &mut info) } != API_OK {
            FALLBACKS.fetch_add(1, Ordering::Relaxed);
            return proceed(api, call, ret);
        }
        let Some(env) = Env::from_raw(info.env) else {
            FALLBACKS.fetch_add(1, Ordering::Relaxed);
            return proceed(api, call, ret);
        };
        if DEPTH.get() != 0 {
            NESTED.fetch_add(1, Ordering::Relaxed);
            return proceed(api, call, ret);
        }
        let Ok(mut guard) = STATE.try_lock() else {
            OTHER_THREAD.fetch_add(1, Ordering::Relaxed);
            return proceed(api, call, ret);
        };
        let t0 = std::time::Instant::now();
        CALLS.fetch_add(1, Ordering::Relaxed);
        if guard.is_none() {
            match unsafe { new_state(env) } {
                Some(st) => *guard = Some(st),
                None => {
                    ON.store(false, Ordering::Relaxed);
                    let at = *INIT_FAILED_AT.lock().unwrap_or_else(|e| e.into_inner());
                    ferric_log(&format!("knox-ferric: ownership filter off: could not {at}"));
                    return proceed(api, call, ret);
                }
            }
        }
        let Some(st) = guard.as_mut() else {
            return proceed(api, call, ret);
        };
        if st.env != env {
            OTHER_THREAD.fetch_add(1, Ordering::Relaxed);
            return proceed(api, call, ret);
        }
        let probe = !PROVEN.load(Ordering::Relaxed);
        let armed = match unsafe { prepare(st, probe) } {
            Ok(armed) => {
                if !armed {
                    SWITCH_TICKS.fetch_add(1, Ordering::Relaxed);
                }
                armed
            }
            Err(()) => {
                FALLBACKS.fetch_add(1, Ordering::Relaxed);
                // Whatever got as far as arming is undone before the stock loop runs.
                unsafe { disarm(st) };
                false
            }
        };
        let mut hook_ns = t0.elapsed().as_nanos() as u64;

        DEPTH.set(1);
        let code = proceed(api, call, ret);
        DEPTH.set(0);

        if armed {
            let t1 = std::time::Instant::now();
            match unsafe { disarm(st) } {
                Some(o) => {
                    let g = |i: usize| o[i].max(0) as u64;
                    FILTERED.fetch_add(if probe { 0 } else { g(0) }, Ordering::Relaxed);
                    PASSED.fetch_add(g(1), Ordering::Relaxed);
                    RESYNCED.fetch_add(g(2), Ordering::Relaxed);
                    VERIFY_CHECKED.fetch_add(g(6), Ordering::Relaxed);
                    VERIFY_MISSED.fetch_add(g(7), Ordering::Relaxed);
                    VERIFY_KEPT.fetch_add(g(8), Ordering::Relaxed);
                    VERIFY_BAD_ORDER.fetch_add(g(9), Ordering::Relaxed);
                    if probe {
                        PROBE_TICKS.fetch_add(1, Ordering::Relaxed);
                        if o[3] > 0 && o[4] > 0 && o[5] > 0 {
                            PROVEN.store(true, Ordering::Relaxed);
                            ferric_log(&format!(
                                "knox-ferric: ownership filter live after {} probe ticks (size {} get {} isReanimatedPlayer {} calls seen)",
                                PROBE_TICKS.load(Ordering::Relaxed),
                                o[3],
                                o[4],
                                o[5]
                            ));
                        }
                    }
                }
                None => {
                    FALLBACKS.fetch_add(1, Ordering::Relaxed);
                }
            }
            hook_ns += t1.elapsed().as_nanos() as u64;
        }
        HOOK_NS.fetch_add(hook_ns, Ordering::Relaxed);
        code
    }))
    .unwrap_or_else(|_| {
        DEPTH.set(0);
        HOOK_PANICKED
    })
}
