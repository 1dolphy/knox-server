//! Wall 4 on the running server: `zombie.network.IsoObjectID.allocateID()S` (`ids.rs`).
//!
//! * Always (the hook is cheap: allocations run at a few per second): counts allocations and how
//!   many IDs the stock counter handed out that its own map still held (a live object's ID, which
//!   the caller's `put` then overwrites).
//! * `KNOX_FERRIC_ID_GUARD=1`: such an ID is replaced by the next free one in the stock order, and
//!   the map's counter is moved there, so the next allocation continues after it.
//! * `KNOX_FERRIC_ID_AIM=1` (a test switch, not for play): once, at the first zombie allocation
//!   after the warm-up, the zombie map's counter is set just before the smallest live zombie ID.
//!   That is the state the counter reaches by itself after 65,535 allocations (hours of play at
//!   the creation rates measured here, minutes at a busier server), without waiting for it.

use core::ffi::c_void;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use crate::ids::{counter_before, first_free, stock_next};
use crate::jni::{Env, FieldId, JObject, JValue, MethodId};
use crate::{API, API_OK, CallInfo, HOOK_OK, HOOK_PANICKED, PRE_TICKS, RawCall, RawValue, ferric_log, proceed};

pub static GUARD: AtomicBool = AtomicBool::new(false);
pub static AIM: AtomicBool = AtomicBool::new(false);
static AIM_AFTER_TICK: AtomicU64 = AtomicU64::new(u64::MAX);

pub static ALLOCS: AtomicU64 = AtomicU64::new(0);
/// Stock IDs that were already in the allocating map.
pub static STOCK_LIVE: AtomicU64 = AtomicU64::new(0);
/// IDs the guard stepped over (the stock one included).
pub static SKIPPED: AtomicU64 = AtomicU64::new(0);
/// Guarded allocations that found every ID live and kept the stock one.
pub static FULL: AtomicU64 = AtomicU64::new(0);
/// Calls where a JNI step failed and the stock ID was kept unchecked.
pub static ERRORS: AtomicU64 = AtomicU64::new(0);
pub static AIMED: AtomicBool = AtomicBool::new(false);
pub static AIM_TARGET: AtomicU64 = AtomicU64::new(0);
pub static AIM_LIVE_IDS: AtomicU64 = AtomicU64::new(0);
pub static AIM_TICK: AtomicU64 = AtomicU64::new(0);
/// Zombie allocations after aiming, and how many of those the stock counter made onto a live ID.
pub static AFTER_AIM_ALLOCS: AtomicU64 = AtomicU64::new(0);
pub static AFTER_AIM_STOCK_LIVE: AtomicU64 = AtomicU64::new(0);

pub fn configure(guard: bool, aim: bool, aim_after_tick: u64) {
    GUARD.store(guard, Ordering::Relaxed);
    AIM.store(aim, Ordering::Relaxed);
    AIM_AFTER_TICK.store(aim_after_tick, Ordering::Relaxed);
}

struct Ids {
    c_short: JObject,
    m_value_of: MethodId,
    m_short_value: MethodId,
    m_contains_key: MethodId,
    m_key_set: MethodId,
    m_to_array: MethodId,
    fid_map: FieldId,
    fid_next: FieldId,
    fid_zombie_map: FieldId,
}

// SAFETY: global references and JNI IDs are valid on every thread.
unsafe impl Send for Ids {}
unsafe impl Sync for Ids {}

static IDS: OnceLock<Option<Ids>> = OnceLock::new();

/// # Safety
/// `env` is the calling thread's `JNIEnv`, no exception pending.
unsafe fn resolve(env: Env) -> Option<Ids> {
    unsafe {
        let c_ioid = env.load_class(c"zombie.network.IsoObjectID");
        let c_server_map = env.load_class(c"zombie.network.ServerMap");
        let short = env.find_class(c"java/lang/Short");
        let map = env.find_class(c"java/util/Map");
        let set = env.find_class(c"java/util/Set");
        if env.take_exception() || [c_ioid, c_server_map, short, map, set].iter().any(|c| c.is_null()) {
            for c in [short, map, set] {
                env.delete_local_ref(c);
            }
            env.delete_global_ref(c_ioid);
            env.delete_global_ref(c_server_map);
            return None;
        }
        let ids = Ids {
            c_short: env.new_global_ref(short),
            m_value_of: env.get_static_method_id(short, c"valueOf", c"(S)Ljava/lang/Short;"),
            m_short_value: env.get_method_id(short, c"shortValue", c"()S"),
            m_contains_key: env.get_method_id(map, c"containsKey", c"(Ljava/lang/Object;)Z"),
            m_key_set: env.get_method_id(map, c"keySet", c"()Ljava/util/Set;"),
            m_to_array: env.get_method_id(set, c"toArray", c"()[Ljava/lang/Object;"),
            fid_map: env.get_field_id(c_ioid, c"idToObjectMap", c"Ljava/util/concurrent/ConcurrentHashMap;"),
            fid_next: env.get_field_id(c_ioid, c"nextId", c"S"),
            fid_zombie_map: env.get_field_id(c_server_map, c"zombieMap", c"Lzombie/network/IsoObjectID;"),
        };
        let failed = env.take_exception();
        for c in [short, map, set] {
            env.delete_local_ref(c);
        }
        env.delete_global_ref(c_ioid);
        env.delete_global_ref(c_server_map);
        let ptrs = [
            ids.c_short,
            ids.m_value_of,
            ids.m_short_value,
            ids.m_contains_key,
            ids.m_key_set,
            ids.m_to_array,
            ids.fid_map,
            ids.fid_next,
            ids.fid_zombie_map,
        ];
        if failed || ptrs.iter().any(|p| p.is_null()) {
            env.delete_global_ref(ids.c_short);
            return None;
        }
        Some(ids)
    }
}

fn ids(env: Env) -> Option<&'static Ids> {
    IDS.get_or_init(|| {
        let r = unsafe { resolve(env) };
        if r.is_none() {
            ferric_log("knox-ferric: IsoObjectID guard off: classes, fields or methods not found");
        }
        r
    })
    .as_ref()
}

fn env_of(api: &crate::FerricApi, call: *mut RawCall) -> Option<(Env, JObject)> {
    let mut info = CallInfo::empty();
    if unsafe { (api.call_info)(call, &mut info) } != API_OK || info.this.is_null() {
        return None;
    }
    Env::from_raw(info.env).map(|e| (e, info.this))
}

/// Is `id` a key of `map` (a `ConcurrentHashMap<Short, T>`)? `Err` after a Java exception (cleared).
///
/// # Safety
/// `env` is the calling thread's, no exception pending, `map` a live reference.
unsafe fn holds(env: Env, ids: &Ids, map: JObject, id: i16) -> Result<bool, ()> {
    unsafe {
        let boxed = env.call_static_object(ids.c_short, ids.m_value_of, &[JValue { s: id }]);
        if boxed.is_null() || env.take_exception() {
            return Err(());
        }
        let r = env.call_boolean(map, ids.m_contains_key, &[JValue { l: boxed }]);
        let failed = env.take_exception();
        env.delete_local_ref(boxed);
        if failed { Err(()) } else { Ok(r) }
    }
}

/// `IsoObjectID.allocateID()S`.
pub unsafe extern "C" fn on_allocate_id(_user: *mut c_void, call: *mut RawCall, ret: *mut RawValue) -> i32 {
    catch_unwind(AssertUnwindSafe(|| {
        let Some(api) = (unsafe { API.load(Ordering::Acquire).as_ref() }) else {
            return HOOK_PANICKED;
        };
        let code = proceed(api, call, ret);
        if code != HOOK_OK || ret.is_null() {
            return code;
        }
        ALLOCS.fetch_add(1, Ordering::Relaxed);
        let stock = unsafe { (*ret).bits } as i16;
        let Some((env, this)) = env_of(api, call) else {
            ERRORS.fetch_add(1, Ordering::Relaxed);
            return code;
        };
        let Some(ids) = ids(env) else {
            return code;
        };
        unsafe {
            let map = env.get_object_field(this, ids.fid_map);
            if map.is_null() {
                ERRORS.fetch_add(1, Ordering::Relaxed);
                return code;
            }
            match holds(env, ids, map, stock) {
                Err(()) => {
                    ERRORS.fetch_add(1, Ordering::Relaxed);
                }
                Ok(false) => {}
                Ok(true) => {
                    STOCK_LIVE.fetch_add(1, Ordering::Relaxed);
                    if GUARD.load(Ordering::Relaxed) {
                        let mut failed = false;
                        // A JNI failure ends the search ("free") and the answer is discarded.
                        let found = first_free(stock_next(stock), |id| match holds(env, ids, map, id) {
                            Ok(live) => live,
                            Err(()) => {
                                failed = true;
                                false
                            }
                        });
                        match (failed, found) {
                            (true, _) => {
                                ERRORS.fetch_add(1, Ordering::Relaxed);
                            }
                            (false, None) => {
                                FULL.fetch_add(1, Ordering::Relaxed);
                            }
                            (false, Some((free, skipped))) => {
                                env.set_short_field(this, ids.fid_next, free);
                                (*ret).bits = i64::from(free) as u64;
                                SKIPPED.fetch_add(u64::from(skipped) + 1, Ordering::Relaxed);
                            }
                        }
                    }
                }
            }
            env.delete_local_ref(map);
        }
        HOOK_OK
    }))
    .unwrap_or(HOOK_PANICKED)
}

/// Before a zombie allocation (`ServerMap.getUniqueZombieId`, whose receiver owns `zombieMap`):
/// the one-time aim of `KNOX_FERRIC_ID_AIM=1`.
///
/// # Safety
/// Called from a hook with that call's `api` and `call`.
pub unsafe fn before_zombie_id(api: &crate::FerricApi, call: *mut RawCall) {
    if !AIM.load(Ordering::Relaxed) || AIMED.load(Ordering::Relaxed) {
        return;
    }
    if PRE_TICKS.load(Ordering::Relaxed) <= AIM_AFTER_TICK.load(Ordering::Relaxed) {
        return;
    }
    let Some((env, server_map)) = env_of(api, call) else {
        return;
    };
    let Some(ids) = ids(env) else {
        return;
    };
    unsafe {
        let zmap = env.get_object_field(server_map, ids.fid_zombie_map);
        let chm = if zmap.is_null() { core::ptr::null_mut() } else { env.get_object_field(zmap, ids.fid_map) };
        let keys = if chm.is_null() { core::ptr::null_mut() } else { env.call_object(chm, ids.m_key_set, &[]) };
        let arr = if keys.is_null() || env.take_exception() { core::ptr::null_mut() } else { env.call_object(keys, ids.m_to_array, &[]) };
        if !arr.is_null() && !env.take_exception() {
            let n = env.array_length(arr);
            let mut min: Option<i16> = None;
            for i in 0..n {
                let k = env.array_element(arr, i);
                if !k.is_null() {
                    let v = env.call_short(k, ids.m_short_value, &[]);
                    if !env.take_exception() {
                        min = Some(min.map_or(v, |m: i16| m.min(v)));
                    }
                }
                env.delete_local_ref(k);
            }
            if let Some(target) = min {
                env.set_short_field(zmap, ids.fid_next, counter_before(target));
                AIM_TARGET.store(i64::from(target) as u64, Ordering::Relaxed);
                AIM_LIVE_IDS.store(n as u64, Ordering::Relaxed);
                AIM_TICK.store(PRE_TICKS.load(Ordering::Relaxed), Ordering::Relaxed);
                AIMED.store(true, Ordering::Relaxed);
                ferric_log(&format!("knox-ferric: zombie ID counter aimed at live ID {target} ({n} live)"));
            }
        }
        env.take_exception();
        for o in [arr, keys, chm, zmap] {
            env.delete_local_ref(o);
        }
    }
}

/// After a zombie allocation: counts it, and the collisions the stock counter made in it, once
/// the counter has been aimed.
pub fn after_zombie_id(stock_live_before: u64) {
    if AIMED.load(Ordering::Relaxed) && AIM.load(Ordering::Relaxed) {
        AFTER_AIM_ALLOCS.fetch_add(1, Ordering::Relaxed);
        let made = STOCK_LIVE.load(Ordering::Relaxed).saturating_sub(stock_live_before);
        AFTER_AIM_STOCK_LIVE.fetch_add(made, Ordering::Relaxed);
    }
}
