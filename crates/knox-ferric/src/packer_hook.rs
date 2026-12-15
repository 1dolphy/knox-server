//! `KNOX_FERRIC_PACKER_FILTER=1`: `NetworkZombiePacker.getZombieData` walks only the zombie
//! updates inside the connection's `RelevantTo` boxes instead of every zombie update received
//! this tick (`relevance.rs` explains why that makes the same choices).
//!
//! * Hook on `getZombieData(UdpConnection, ZombieSynchronizationPacket)I`: takes (or reuses: the
//!   same list object, unchanged `modCount`, same tick) a snapshot of `this.zombiesProcessing`
//!   with each zombie's `getX()` / `getY()`, reads the connection's four `connectArea` and four
//!   `releventPos` slots and `relevantRange`, queries a grid with the boxes, and fills one reused
//!   `ArrayList` with the zombies inside, in the stock list's order. That list is swapped into
//!   `this.zombiesProcessing` for the stock call and the original is put back afterwards, so the
//!   stock loop does all the choosing and queueing itself.
//!
//! Anything unexpected (a null slot array, a Java exception in our calls, another thread) makes
//! that call run on the stock list and is counted.
//!
//! `KNOX_FERRIC_PACKER_VERIFY=1` checks the claim on the running server: for every zombie a call
//! leaves out it asks the stock `RelevantTo` and counts a violation if it is true.
//! `KNOX_FERRIC_PACKER_SHRINK` (tiles, default 0) shrinks every box for the negative control.

use core::ffi::c_void;
use std::cell::Cell;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

use crate::handoff;
use crate::jni::{Env, FieldId, JObject, JValue, MethodId};
use crate::los::{Bounds, DEFAULT_CELL, LosGrid};
use crate::relevance::{Relevance, SLOTS, relevance_bounds, zombie_range};
use crate::{API, API_OK, CallInfo, HOOK_PANICKED, PRE_TICKS, RawCall, RawValue, TAG_OBJECT, ferric_log, proceed};

pub static ON: AtomicBool = AtomicBool::new(false);
pub static VERIFY: AtomicBool = AtomicBool::new(false);
static SHRINK_BITS: AtomicU32 = AtomicU32::new(0);

// Per-tick sums, drained by `on_postupdate`.
pub static CALLS: AtomicU64 = AtomicU64::new(0);
pub static KEPT: AtomicU64 = AtomicU64::new(0);
pub static TOTAL: AtomicU64 = AtomicU64::new(0);
pub static REBUILDS: AtomicU64 = AtomicU64::new(0);
pub static HOOK_NS: AtomicU64 = AtomicU64::new(0);
// Run totals.
pub static FALLBACKS: AtomicU64 = AtomicU64::new(0);
pub static OTHER_THREAD: AtomicU64 = AtomicU64::new(0);
pub static NESTED: AtomicU64 = AtomicU64::new(0);
/// Stock calls that threw while the filtered list was swapped in (the field was restored and the
/// exception re-raised).
pub static THROWN: AtomicU64 = AtomicU64::new(0);
pub static VERIFY_CHECKED: AtomicU64 = AtomicU64::new(0);
pub static VERIFY_VIOLATIONS: AtomicU64 = AtomicU64::new(0);
/// Verify mode: kept zombies the stock `RelevantTo` accepted (a control is meaningful only when
/// there are some).
pub static VERIFY_KEPT_RELEVANT: AtomicU64 = AtomicU64::new(0);
pub static INIT_FAILED_AT: Mutex<&'static str> = Mutex::new("");

const CAPACITY: usize = 32 * 1024;

pub fn configure(on: bool, verify: bool, shrink: f32) {
    ON.store(on, Ordering::Relaxed);
    VERIFY.store(on && verify, Ordering::Relaxed);
    SHRINK_BITS.store(shrink.to_bits(), Ordering::Relaxed);
}

pub fn shrink() -> f32 {
    f32::from_bits(SHRINK_BITS.load(Ordering::Relaxed))
}

struct Ids {
    c_array_list: JObject,
    fid_processing: FieldId,
    fid_mod_count: FieldId,
    m_to_array: MethodId,
    m_clear: MethodId,
    m_add: MethodId,
    m_get_x: MethodId,
    m_get_y: MethodId,
    fid_connect_area: FieldId,
    fid_relevent_pos: FieldId,
    fid_relevant_range: FieldId,
    m_relevant_to: MethodId,
    fid_vx: FieldId,
    fid_vy: FieldId,
    fid_vz: FieldId,
}

struct State {
    env: Env,
    ids: Ids,
    grid: LosGrid,
    /// The list handed to the stock loop (global reference, lives for the process).
    out: JObject,
    /// `KNOX_FERRIC_HANDOFF=1` and the jar's classes found: one-call snapshot reads and one-call
    /// list fills (`handoff.rs`).
    handoff: Option<handoff::Out>,
    arr: JObject,
    arr_list: JObject,
    arr_mod: i32,
    arr_tick: u64,
}

// SAFETY: as for `los_hook::State`: global references and JNI IDs only; `env` is used only after
// checking it is the calling thread's.
unsafe impl Send for State {}

static STATE: Mutex<Option<State>> = Mutex::new(None);

thread_local! {
    static DEPTH: Cell<u32> = const { Cell::new(0) };
}

fn init_failed(step: &'static str) -> Option<Ids> {
    *INIT_FAILED_AT.lock().unwrap_or_else(|e| e.into_inner()) = step;
    None
}

/// # Safety
/// `env` must be the calling thread's `JNIEnv`, with no exception pending.
unsafe fn resolve(env: Env) -> Option<Ids> {
    unsafe {
        let c_packer = env.load_class(c"zombie.popman.NetworkZombiePacker");
        let c_moving = env.load_class(c"zombie.iso.IsoMovingObject");
        let c_conn = env.load_class(c"zombie.core.raknet.UdpConnection");
        let c_vec3 = env.load_class(c"zombie.iso.Vector3");
        if [c_packer, c_moving, c_conn, c_vec3].iter().any(|c| c.is_null()) {
            return init_failed("load game classes");
        }
        let local_al = env.find_class(c"java/util/ArrayList");
        let local_abs = env.find_class(c"java/util/AbstractList");
        if env.take_exception() || local_al.is_null() || local_abs.is_null() {
            return init_failed("find java.util classes");
        }
        let ids = Ids {
            c_array_list: env.new_global_ref(local_al),
            fid_processing: env.get_field_id(c_packer, c"zombiesProcessing", c"Ljava/util/ArrayList;"),
            fid_mod_count: env.get_field_id(local_abs, c"modCount", c"I"),
            m_to_array: env.get_method_id(local_al, c"toArray", c"()[Ljava/lang/Object;"),
            m_clear: env.get_method_id(local_al, c"clear", c"()V"),
            m_add: env.get_method_id(local_al, c"add", c"(Ljava/lang/Object;)Z"),
            m_get_x: env.get_method_id(c_moving, c"getX", c"()F"),
            m_get_y: env.get_method_id(c_moving, c"getY", c"()F"),
            fid_connect_area: env.get_field_id(c_conn, c"connectArea", c"[Lzombie/iso/Vector3;"),
            fid_relevent_pos: env.get_field_id(c_conn, c"releventPos", c"[Lzombie/iso/Vector3;"),
            fid_relevant_range: env.get_field_id(c_conn, c"relevantRange", c"B"),
            m_relevant_to: env.get_method_id(c_conn, c"RelevantTo", c"(FFF)Z"),
            fid_vx: env.get_field_id(c_vec3, c"x", c"F"),
            fid_vy: env.get_field_id(c_vec3, c"y", c"F"),
            fid_vz: env.get_field_id(c_vec3, c"z", c"F"),
        };
        let pending = env.take_exception();
        env.delete_local_ref(local_al);
        env.delete_local_ref(local_abs);
        for c in [c_packer, c_moving, c_conn, c_vec3] {
            env.delete_global_ref(c);
        }
        let ptrs = [
            ids.c_array_list,
            ids.fid_processing,
            ids.fid_mod_count,
            ids.m_to_array,
            ids.m_clear,
            ids.m_add,
            ids.m_get_x,
            ids.m_get_y,
            ids.fid_connect_area,
            ids.fid_relevent_pos,
            ids.fid_relevant_range,
            ids.m_relevant_to,
            ids.fid_vx,
            ids.fid_vy,
            ids.fid_vz,
        ];
        if pending || ptrs.iter().any(|p| p.is_null()) {
            return init_failed("resolve fields and methods");
        }
        Some(ids)
    }
}

/// # Safety
/// `env` must be the calling thread's `JNIEnv`, with no exception pending.
unsafe fn new_state(env: Env) -> Option<State> {
    unsafe {
        let ids = resolve(env)?;
        let ctor = env.get_method_id(ids.c_array_list, c"<init>", c"(I)V");
        let local = if ctor.is_null() || env.take_exception() {
            core::ptr::null_mut()
        } else {
            env.new_object(ids.c_array_list, ctor, &[JValue { i: 4096 }])
        };
        let out = if local.is_null() || env.take_exception() { core::ptr::null_mut() } else { env.new_global_ref(local) };
        env.delete_local_ref(local);
        if out.is_null() {
            init_failed("create the filtered list");
            return None;
        }
        Some(State {
            env,
            ids,
            grid: LosGrid::with_capacity(CAPACITY, DEFAULT_CELL),
            out,
            handoff: if crate::HANDOFF.load(Ordering::Relaxed) {
                let h = handoff::Out::new(env);
                handoff::PACKER_ACTIVE.store(h.is_some(), Ordering::Relaxed);
                h
            } else {
                None
            },
            arr: core::ptr::null_mut(),
            arr_list: core::ptr::null_mut(),
            arr_mod: 0,
            arr_tick: u64::MAX,
        })
    }
}

/// Reads one `Vector3[4]` slot array. `Err` for a null array or a Java exception.
///
/// # Safety
/// As for `fill`.
unsafe fn read_slots(env: Env, ids: &Ids, conn: JObject, fid: FieldId, mut put: impl FnMut(usize, f32, f32, f32)) -> Result<(), ()> {
    unsafe {
        let a = env.get_object_field(conn, fid);
        if a.is_null() {
            return Err(());
        }
        let n = env.array_length(a).min(SLOTS as i32);
        if env.array_length(a) < SLOTS as i32 {
            // Stock indexes slots 0..4 and would throw; leave that to the stock call.
            env.delete_local_ref(a);
            return Err(());
        }
        for i in 0..n {
            let v = env.array_element(a, i);
            if !v.is_null() {
                put(
                    i as usize,
                    env.get_float_field(v, ids.fid_vx),
                    env.get_float_field(v, ids.fid_vy),
                    env.get_float_field(v, ids.fid_vz),
                );
            }
            env.delete_local_ref(v);
        }
        env.delete_local_ref(a);
        if env.take_exception() { Err(()) } else { Ok(()) }
    }
}

/// Fills `st.out` for `conn` from `list` (the packer's `zombiesProcessing`).
///
/// # Safety
/// `st.env` is the calling thread's `JNIEnv`, no exception pending, `list` and `conn` live.
unsafe fn fill(st: &mut State, list: JObject, conn: JObject) -> Result<(), ()> {
    let env = st.env;
    unsafe {
        let tick = PRE_TICKS.load(Ordering::Relaxed);
        let mod_count = env.get_int_field(list, st.ids.fid_mod_count);
        let fresh = mod_count == st.arr_mod && st.arr_tick == tick && !st.arr.is_null() && env.is_same_object(list, st.arr_list);
        if !fresh {
            env.delete_global_ref(st.arr);
            env.delete_global_ref(st.arr_list);
            st.arr = core::ptr::null_mut();
            st.arr_list = core::ptr::null_mut();
            let local = env.call_object(list, st.ids.m_to_array, &[]);
            if local.is_null() || env.take_exception() {
                return Err(());
            }
            st.arr = env.new_global_ref(local);
            env.delete_local_ref(local);
            st.arr_list = env.new_global_ref(list);
            st.arr_mod = mod_count;
            st.arr_tick = tick;
            st.grid.clear();
            let n = env.array_length(st.arr);
            let mut read = false;
            if let Some(h) = st.handoff.as_mut()
                && h.read(env, st.arr, n.max(0) as usize).is_ok()
            {
                read = true;
                let (kind, xy) = (h.kind(), h.xy());
                for i in 0..kind.len() {
                    if kind[i] == handoff::OTHER {
                        // Null (or not a moving object): kept, as below.
                        st.grid.push(f32::NAN, f32::NAN);
                    } else {
                        st.grid.push(xy[2 * i], xy[2 * i + 1]);
                    }
                }
            } else if st.handoff.is_some() {
                st.handoff = None;
                handoff::PACKER_ACTIVE.store(false, Ordering::Relaxed);
                handoff::FALLBACKS.fetch_add(1, Ordering::Relaxed);
            }
            for i in (if read { n } else { 0 })..n {
                let o = env.array_element(st.arr, i);
                if o.is_null() {
                    // The stock loop would throw on it; keep it so that it still does.
                    st.grid.push(f32::NAN, f32::NAN);
                } else {
                    st.grid.push(env.call_float(o, st.ids.m_get_x, &[]), env.call_float(o, st.ids.m_get_y, &[]));
                }
                env.delete_local_ref(o);
            }
            st.grid.finish();
            if env.take_exception() {
                st.arr_tick = u64::MAX;
                return Err(());
            }
            REBUILDS.fetch_add(1, Ordering::Relaxed);
        }

        let mut rel = Relevance::default();
        read_slots(env, &st.ids, conn, st.ids.fid_connect_area, |i, x, y, z| rel.connect[i] = Some((x, y, z)))?;
        read_slots(env, &st.ids, conn, st.ids.fid_relevent_pos, |i, x, y, _| rel.pos[i] = Some((x, y)))?;
        let range = zombie_range(env.get_byte_field(conn, st.ids.fid_relevant_range));
        let mut boxes = [Bounds { min_x: 0.0, max_x: 0.0, min_y: 0.0, max_y: 0.0 }; 2 * SLOTS];
        let mut n = relevance_bounds(&rel, range, &mut boxes);
        let s = shrink();
        if s != 0.0 {
            // Negative control: every box made smaller.
            for b in &mut boxes[..n] {
                *b = Bounds { min_x: b.min_x + s, max_x: b.max_x - s, min_y: b.min_y + s, max_y: b.max_y - s };
            }
        }
        if n == 0 {
            // No slot can accept anything: an empty query (an inverted box) keeps only the
            // unplaceable entries.
            boxes[0] = Bounds { min_x: 1.0, max_x: 0.0, min_y: 1.0, max_y: 0.0 };
            n = 1;
        }
        let total = st.grid.len() as u64;
        let kept = st.grid.query(&boxes[..n]);
        let failed = if let Some(h) = st.handoff.as_mut() {
            h.fill_list(env, st.out, st.arr, kept).is_err()
        } else {
            env.call_void(st.out, st.ids.m_clear, &[]);
            let mut failed = env.take_exception();
            for &i in kept {
                if failed {
                    break;
                }
                let o = env.array_element(st.arr, i as i32);
                env.call_boolean(st.out, st.ids.m_add, &[JValue { l: o }]);
                env.delete_local_ref(o);
                failed = env.take_exception();
            }
            failed
        };
        if failed {
            return Err(());
        }
        CALLS.fetch_add(1, Ordering::Relaxed);
        KEPT.fetch_add(kept.len() as u64, Ordering::Relaxed);
        TOTAL.fetch_add(total, Ordering::Relaxed);

        if VERIFY.load(Ordering::Relaxed) {
            let mut next = kept.iter().copied().peekable();
            for i in 0..total as u32 {
                let is_kept = next.peek() == Some(&i);
                if is_kept {
                    next.next();
                }
                let o = env.array_element(st.arr, i as i32);
                if o.is_null() {
                    continue;
                }
                let (x, y) = (env.call_float(o, st.ids.m_get_x, &[]), env.call_float(o, st.ids.m_get_y, &[]));
                env.delete_local_ref(o);
                let rel_stock =
                    env.call_boolean(conn, st.ids.m_relevant_to, &[JValue { f: x }, JValue { f: y }, JValue { f: range }]);
                if env.take_exception() {
                    continue;
                }
                if is_kept {
                    if rel_stock {
                        VERIFY_KEPT_RELEVANT.fetch_add(1, Ordering::Relaxed);
                    }
                } else {
                    VERIFY_CHECKED.fetch_add(1, Ordering::Relaxed);
                    if rel_stock {
                        VERIFY_VIOLATIONS.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
        }
        Ok(())
    }
}

/// `NetworkZombiePacker.getZombieData(UdpConnection, ZombieSynchronizationPacket)I`.
pub unsafe extern "C" fn on_get_zombie_data(_user: *mut c_void, call: *mut RawCall, ret: *mut RawValue) -> i32 {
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
        let (Some(env), packer) = (Env::from_raw(info.env), info.this) else {
            FALLBACKS.fetch_add(1, Ordering::Relaxed);
            return proceed(api, call, ret);
        };
        let mut arg0 = RawValue::VOID;
        let conn = if unsafe { (api.call_get_arg)(call, 0, &mut arg0) } == API_OK && arg0.tag == TAG_OBJECT {
            arg0.bits as usize as JObject
        } else {
            core::ptr::null_mut()
        };
        if packer.is_null() || conn.is_null() {
            FALLBACKS.fetch_add(1, Ordering::Relaxed);
            return proceed(api, call, ret);
        }
        if DEPTH.get() != 0 {
            NESTED.fetch_add(1, Ordering::Relaxed);
            return proceed(api, call, ret);
        }

        let t0 = std::time::Instant::now();
        let mut swap: Option<(JObject, JObject, FieldId)> = None;
        if let Ok(mut guard) = STATE.try_lock() {
            if guard.is_none() {
                match unsafe { new_state(env) } {
                    Some(st) => *guard = Some(st),
                    None => {
                        ON.store(false, Ordering::Relaxed);
                        let at = *INIT_FAILED_AT.lock().unwrap_or_else(|e| e.into_inner());
                        ferric_log(&format!("knox-ferric: packer filter off: could not {at}"));
                    }
                }
            }
            if let Some(st) = guard.as_mut() {
                if st.env != env {
                    OTHER_THREAD.fetch_add(1, Ordering::Relaxed);
                } else {
                    let list = unsafe { env.get_object_field(packer, st.ids.fid_processing) };
                    let ok = !list.is_null()
                        && unsafe { env.is_instance_of(list, st.ids.c_array_list) }
                        && unsafe { fill(st, list, conn) }.is_ok();
                    if ok {
                        unsafe { env.set_object_field(packer, st.ids.fid_processing, st.out) };
                        swap = Some((list, st.out, st.ids.fid_processing));
                    } else {
                        unsafe {
                            env.take_exception();
                            env.delete_local_ref(list);
                        }
                        FALLBACKS.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
        } else {
            OTHER_THREAD.fetch_add(1, Ordering::Relaxed);
        }
        let mut hook_ns = t0.elapsed().as_nanos() as u64;

        DEPTH.set(1);
        let code = proceed(api, call, ret);
        DEPTH.set(0);

        if let Some((list, _, fid)) = swap {
            let t1 = std::time::Instant::now();
            // Put the stock list back whatever the call did. Under a pending exception JNI allows
            // no field writes, so a throw is set aside, the field restored, and the throw re-raised.
            unsafe {
                let thrown = env.exception_occurred();
                if !thrown.is_null() {
                    env.exception_clear();
                }
                env.set_object_field(packer, fid, list);
                if !thrown.is_null() {
                    env.throw(thrown);
                    env.delete_local_ref(thrown);
                    THROWN.fetch_add(1, Ordering::Relaxed);
                }
                env.delete_local_ref(list);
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
