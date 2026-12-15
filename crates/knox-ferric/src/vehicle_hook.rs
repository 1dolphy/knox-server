//! `KNOX_FERRIC_VEH_FILTER=1`: `IsoZombie.isVehicleBetween(FFF)Z` tests only the vehicles that can
//! lie between the zombie and the player (`vehicles.rs`), with the stock
//! `BaseVehicle.getIntersectPoint` on each, instead of every vehicle in the cell.
//!
//! The vehicle snapshot (positions and the largest reach of any vehicle's tested box) is taken
//! once per tick, or again when `IsoCell.vehicles`' `HashMap.modCount` changes, so the candidates
//! are always members of the live set. Positions may be a tick old and the box's origin may sit a
//! little off a vehicle's `x, y`: `KNOX_FERRIC_VEH_SLACK` tiles (default 4) cover both.
//!
//! `KNOX_FERRIC_VEH_VERIFY=1` also runs the stock method on every call, returns its answer, and
//! counts the calls where the filtered answer differs. `KNOX_FERRIC_VEH_REACH_SCALE=0
//! KNOX_FERRIC_VEH_SLACK=0` is the negative control (a box too small; mismatches must appear
//! wherever the stock method finds a vehicle in the way).

use core::ffi::c_void;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

use crate::jni::{Env, FieldId, JObject, JValue, MethodId};
use crate::los::{DEFAULT_CELL, LosGrid};
use crate::vehicles::{segment_bounds, vehicle_reach};
use crate::{API, API_OK, CallInfo, HOOK_OK, HOOK_PANICKED, PRE_TICKS, RawCall, RawValue, TAG_BOOLEAN, ferric_log, proceed};

pub static ON: AtomicBool = AtomicBool::new(false);
pub static VERIFY: AtomicBool = AtomicBool::new(false);
static SLACK_BITS: AtomicU32 = AtomicU32::new(0);
static SCALE_BITS: AtomicU32 = AtomicU32::new(0);

// Per-tick sums (drained by `on_postupdate`).
pub static CALLS: AtomicU64 = AtomicU64::new(0);
pub static CANDIDATES: AtomicU64 = AtomicU64::new(0);
pub static VEHICLES: AtomicU64 = AtomicU64::new(0);
pub static HOOK_NS: AtomicU64 = AtomicU64::new(0);
// Run totals.
pub static HITS: AtomicU64 = AtomicU64::new(0);
pub static REBUILDS: AtomicU64 = AtomicU64::new(0);
pub static FALLBACKS: AtomicU64 = AtomicU64::new(0);
pub static NO_SCRIPT: AtomicU64 = AtomicU64::new(0);
pub static MAX_REACH_BITS: AtomicU32 = AtomicU32::new(0);
pub static VERIFY_CALLS: AtomicU64 = AtomicU64::new(0);
pub static VERIFY_STOCK_TRUE: AtomicU64 = AtomicU64::new(0);
pub static VERIFY_MISMATCH: AtomicU64 = AtomicU64::new(0);
pub static INIT_FAILED_AT: Mutex<&'static str> = Mutex::new("");

pub fn configure(on: bool, verify: bool, slack: f32, reach_scale: f32) {
    ON.store(on, Ordering::Relaxed);
    VERIFY.store(on && verify, Ordering::Relaxed);
    SLACK_BITS.store(slack.to_bits(), Ordering::Relaxed);
    SCALE_BITS.store(reach_scale.to_bits(), Ordering::Relaxed);
}

pub fn slack() -> f32 {
    f32::from_bits(SLACK_BITS.load(Ordering::Relaxed))
}

pub fn reach_scale() -> f32 {
    f32::from_bits(SCALE_BITS.load(Ordering::Relaxed))
}

struct Ids {
    c_moving: JObject,
    c_hash_set: JObject,
    fid_x: FieldId,
    fid_y: FieldId,
    fid_z: FieldId,
    m_get_cell: MethodId,
    fid_vehicles: FieldId,
    fid_hs_map: FieldId,
    fid_mod_count: FieldId,
    m_to_array: MethodId,
    fid_script: FieldId,
    m_extents: MethodId,
    m_com: MethodId,
    fid_vx: FieldId,
    fid_vy: FieldId,
    fid_vz: FieldId,
    m_intersect: MethodId,
}

struct State {
    env: Env,
    ids: Ids,
    grid: LosGrid,
    arr: JObject,
    arr_set: JObject,
    arr_mod: i32,
    arr_tick: u64,
    max_reach: f32,
    v_start: JObject,
    v_end: JObject,
    v_out: JObject,
}

// SAFETY: global references and IDs only; `env` is used only on the thread it belongs to (checked).
unsafe impl Send for State {}

static STATE: Mutex<Option<State>> = Mutex::new(None);

fn failed(step: &'static str) -> Option<State> {
    *INIT_FAILED_AT.lock().unwrap_or_else(|e| e.into_inner()) = step;
    None
}

/// # Safety
/// `env` is the calling thread's `JNIEnv`, no exception pending.
unsafe fn new_state(env: Env) -> Option<State> {
    unsafe {
        let c_moving = env.load_class(c"zombie.iso.IsoMovingObject");
        let c_cell = env.load_class(c"zombie.iso.IsoCell");
        let c_vehicle = env.load_class(c"zombie.vehicles.BaseVehicle");
        let c_script = env.load_class(c"zombie.scripting.objects.VehicleScript");
        let c_vec = env.load_class(c"org.joml.Vector3f");
        if [c_moving, c_cell, c_vehicle, c_script, c_vec].iter().any(|c| c.is_null()) {
            return failed("load game classes");
        }
        let hs = env.find_class(c"java/util/HashSet");
        let hm = env.find_class(c"java/util/HashMap");
        let set = env.find_class(c"java/util/Set");
        if env.take_exception() || [hs, hm, set].iter().any(|c| c.is_null()) {
            return failed("find java.util classes");
        }
        let ids = Ids {
            c_moving,
            c_hash_set: env.new_global_ref(hs),
            fid_x: env.get_field_id(c_moving, c"x", c"F"),
            fid_y: env.get_field_id(c_moving, c"y", c"F"),
            fid_z: env.get_field_id(c_moving, c"z", c"F"),
            m_get_cell: env.get_method_id(c_moving, c"getCell", c"()Lzombie/iso/IsoCell;"),
            fid_vehicles: env.get_field_id(c_cell, c"vehicles", c"Ljava/util/Set;"),
            fid_hs_map: env.get_field_id(hs, c"map", c"Ljava/util/HashMap;"),
            fid_mod_count: env.get_field_id(hm, c"modCount", c"I"),
            m_to_array: env.get_method_id(set, c"toArray", c"()[Ljava/lang/Object;"),
            fid_script: env.get_field_id(c_vehicle, c"script", c"Lzombie/scripting/objects/VehicleScript;"),
            m_extents: env.get_method_id(c_script, c"getExtents", c"()Lorg/joml/Vector3f;"),
            m_com: env.get_method_id(c_script, c"getCenterOfMassOffset", c"()Lorg/joml/Vector3f;"),
            fid_vx: env.get_field_id(c_vec, c"x", c"F"),
            fid_vy: env.get_field_id(c_vec, c"y", c"F"),
            fid_vz: env.get_field_id(c_vec, c"z", c"F"),
            m_intersect: env.get_method_id(
                c_vehicle,
                c"getIntersectPoint",
                c"(Lorg/joml/Vector3f;Lorg/joml/Vector3f;Lorg/joml/Vector3f;)Lorg/joml/Vector3f;",
            ),
        };
        let ctor = env.get_method_id(c_vec, c"<init>", c"()V");
        let pending = env.take_exception();
        for c in [hs, hm, set] {
            env.delete_local_ref(c);
        }
        let ptrs = [
            ids.c_hash_set,
            ids.fid_x,
            ids.fid_y,
            ids.fid_z,
            ids.m_get_cell,
            ids.fid_vehicles,
            ids.fid_hs_map,
            ids.fid_mod_count,
            ids.m_to_array,
            ids.fid_script,
            ids.m_extents,
            ids.m_com,
            ids.fid_vx,
            ids.fid_vy,
            ids.fid_vz,
            ids.m_intersect,
            ctor,
        ];
        if pending || ptrs.iter().any(|p| p.is_null()) {
            return failed("resolve fields and methods");
        }
        let mut vecs = [core::ptr::null_mut(); 3];
        for v in &mut vecs {
            let local = env.new_object(c_vec, ctor, &[]);
            if local.is_null() || env.take_exception() {
                return failed("create vectors");
            }
            *v = env.new_global_ref(local);
            env.delete_local_ref(local);
        }
        for c in [c_cell, c_vehicle, c_script, c_vec] {
            env.delete_global_ref(c);
        }
        Some(State {
            env,
            ids,
            grid: LosGrid::with_capacity(4096, DEFAULT_CELL),
            arr: core::ptr::null_mut(),
            arr_set: core::ptr::null_mut(),
            arr_mod: 0,
            arr_tick: u64::MAX,
            max_reach: 0.0,
            v_start: vecs[0],
            v_end: vecs[1],
            v_out: vecs[2],
        })
    }
}

/// # Safety
/// `st.env` is the calling thread's, no exception pending; `vehicle` a live `BaseVehicle`.
unsafe fn reach_of(st: &State, vehicle: JObject) -> Option<f32> {
    let (env, ids) = (st.env, &st.ids);
    unsafe {
        let script = env.get_object_field(vehicle, ids.fid_script);
        if script.is_null() {
            return None;
        }
        let ext = env.call_object(script, ids.m_extents, &[]);
        let com = if env.take_exception() { core::ptr::null_mut() } else { env.call_object(script, ids.m_com, &[]) };
        let ok = !env.take_exception() && !ext.is_null() && !com.is_null();
        let r = ok.then(|| {
            let v = |o: JObject| [env.get_float_field(o, ids.fid_vx), env.get_float_field(o, ids.fid_vy), env.get_float_field(o, ids.fid_vz)];
            vehicle_reach(v(ext), v(com))
        });
        for o in [ext, com, script] {
            env.delete_local_ref(o);
        }
        r
    }
}

/// The filtered answer for zombie `this` and target `(px, py, pz)`. `Err` falls back to the stock
/// method (any exception raised here cleared).
///
/// # Safety
/// `st.env` is the calling thread's, no exception pending; `zombie` a live `IsoZombie`.
unsafe fn filtered(st: &mut State, zombie: JObject, px: f32, py: f32, pz: f32) -> Result<bool, ()> {
    let env = st.env;
    unsafe {
        let ids = &st.ids;
        let cell = env.call_object(zombie, ids.m_get_cell, &[]);
        if cell.is_null() || env.take_exception() {
            return Err(());
        }
        let set = env.get_object_field(cell, ids.fid_vehicles);
        env.delete_local_ref(cell);
        if set.is_null() {
            return Err(());
        }
        let tick = PRE_TICKS.load(Ordering::Relaxed);
        let mod_count = if env.is_instance_of(set, ids.c_hash_set) {
            let map = env.get_object_field(set, ids.fid_hs_map);
            let m = (!map.is_null()).then(|| env.get_int_field(map, ids.fid_mod_count));
            env.delete_local_ref(map);
            m
        } else {
            None
        };
        let fresh = mod_count.is_some_and(|m| m == st.arr_mod)
            && st.arr_tick == tick
            && !st.arr.is_null()
            && env.is_same_object(set, st.arr_set);
        if !fresh {
            env.delete_global_ref(st.arr);
            env.delete_global_ref(st.arr_set);
            st.arr = core::ptr::null_mut();
            st.arr_set = core::ptr::null_mut();
            let local = env.call_object(set, ids.m_to_array, &[]);
            if local.is_null() || env.take_exception() {
                env.delete_local_ref(set);
                return Err(());
            }
            st.arr = env.new_global_ref(local);
            env.delete_local_ref(local);
            st.arr_set = env.new_global_ref(set);
            st.arr_mod = mod_count.unwrap_or(0);
            st.arr_tick = tick;
            st.grid.clear();
            let mut max_reach = 0.0f32;
            for i in 0..env.array_length(st.arr) {
                let v = env.array_element(st.arr, i);
                let placed = !v.is_null() && env.is_instance_of(v, st.ids.c_moving);
                let reach = if placed { reach_of(st, v) } else { None };
                match reach {
                    Some(r) if r.is_finite() => {
                        max_reach = max_reach.max(r);
                        st.grid.push(env.get_float_field(v, st.ids.fid_x), env.get_float_field(v, st.ids.fid_y));
                    }
                    // No script or no position: always tested, as the stock loop would.
                    _ => {
                        NO_SCRIPT.fetch_add(1, Ordering::Relaxed);
                        st.grid.push(f32::NAN, f32::NAN);
                    }
                }
                env.delete_local_ref(v);
            }
            st.grid.finish();
            st.max_reach = max_reach;
            MAX_REACH_BITS.fetch_max(max_reach.to_bits(), Ordering::Relaxed);
            if env.take_exception() {
                st.arr_tick = u64::MAX;
                env.delete_local_ref(set);
                return Err(());
            }
            REBUILDS.fetch_add(1, Ordering::Relaxed);
        }
        env.delete_local_ref(set);

        let ids = &st.ids;
        let (zx, zy, zz) = (env.get_float_field(zombie, ids.fid_x), env.get_float_field(zombie, ids.fid_y), env.get_float_field(zombie, ids.fid_z));
        // As the stock method: start = target + 0.1 up, end = the zombie + 0.1 up.
        for (v, (x, y, z)) in [(st.v_start, (px, py, pz + 0.1f32)), (st.v_end, (zx, zy, zz + 0.1f32))] {
            env.set_float_field(v, ids.fid_vx, x);
            env.set_float_field(v, ids.fid_vy, y);
            env.set_float_field(v, ids.fid_vz, z);
        }
        let n_vehicles = st.grid.len() as u64;
        let reach = st.max_reach * reach_scale() + slack();
        let candidates = st.grid.query(&[segment_bounds((px, py), (zx, zy), reach)]);
        let mut hit = false;
        let mut tested = 0u64;
        for &i in candidates {
            let v = env.array_element(st.arr, i as i32);
            if v.is_null() {
                continue;
            }
            let r = env.call_object(v, ids.m_intersect, &[JValue { l: st.v_start }, JValue { l: st.v_end }, JValue { l: st.v_out }]);
            let thrown = env.take_exception();
            env.delete_local_ref(v);
            tested += 1;
            if thrown {
                return Err(());
            }
            if !r.is_null() {
                env.delete_local_ref(r);
                hit = true;
                break;
            }
        }
        CALLS.fetch_add(1, Ordering::Relaxed);
        CANDIDATES.fetch_add(tested, Ordering::Relaxed);
        VEHICLES.fetch_add(n_vehicles, Ordering::Relaxed);
        if hit {
            HITS.fetch_add(1, Ordering::Relaxed);
        }
        Ok(hit)
    }
}

fn arg_f32(api: &crate::FerricApi, call: *mut RawCall, i: u32) -> Option<f32> {
    let mut v = RawValue::VOID;
    (unsafe { (api.call_get_arg)(call, i, &mut v) } == API_OK).then(|| f32::from_bits(v.bits as u32))
}

/// `IsoZombie.isVehicleBetween(FFF)Z`.
pub unsafe extern "C" fn on_vehicle_between(_user: *mut c_void, call: *mut RawCall, ret: *mut RawValue) -> i32 {
    catch_unwind(AssertUnwindSafe(|| {
        let Some(api) = (unsafe { API.load(Ordering::Acquire).as_ref() }) else {
            return HOOK_PANICKED;
        };
        if !ON.load(Ordering::Relaxed) || ret.is_null() {
            return proceed(api, call, ret);
        }
        let t0 = std::time::Instant::now();
        let mut info = CallInfo::empty();
        let env = (unsafe { (api.call_info)(call, &mut info) } == API_OK).then(|| Env::from_raw(info.env)).flatten();
        let args = (arg_f32(api, call, 0), arg_f32(api, call, 1), arg_f32(api, call, 2));
        let (Some(env), (Some(px), Some(py), Some(pz))) = (env, args) else {
            FALLBACKS.fetch_add(1, Ordering::Relaxed);
            return proceed(api, call, ret);
        };
        let mut answer = None;
        if let Ok(mut guard) = STATE.try_lock() {
            if guard.is_none() {
                match unsafe { new_state(env) } {
                    Some(st) => *guard = Some(st),
                    None => {
                        ON.store(false, Ordering::Relaxed);
                        let at = *INIT_FAILED_AT.lock().unwrap_or_else(|e| e.into_inner());
                        ferric_log(&format!("knox-ferric: vehicle filter off: could not {at}"));
                    }
                }
            }
            if let Some(st) = guard.as_mut()
                && st.env == env
                && !info.this.is_null()
            {
                answer = unsafe { filtered(st, info.this, px, py, pz) }.ok();
            }
        }
        HOOK_NS.fetch_add(t0.elapsed().as_nanos() as u64, Ordering::Relaxed);
        let Some(hit) = answer else {
            FALLBACKS.fetch_add(1, Ordering::Relaxed);
            return proceed(api, call, ret);
        };
        if VERIFY.load(Ordering::Relaxed) {
            let code = proceed(api, call, ret);
            if code == HOOK_OK {
                let stock = unsafe { (*ret).bits } != 0;
                VERIFY_CALLS.fetch_add(1, Ordering::Relaxed);
                if stock {
                    VERIFY_STOCK_TRUE.fetch_add(1, Ordering::Relaxed);
                }
                if stock != hit {
                    VERIFY_MISMATCH.fetch_add(1, Ordering::Relaxed);
                }
            }
            return code;
        }
        unsafe {
            *ret = RawValue {
                tag: TAG_BOOLEAN,
                bits: u64::from(hit),
            }
        };
        HOOK_OK
    }))
    .unwrap_or(HOOK_PANICKED)
}
