//! `KNOX_FERRIC_LOS_GRID=1`: `IsoPlayer.updateLOS` walks only the moving objects that can be in
//! the player's server-side line-of-sight window, instead of every object in the cell (`los.rs`
//! explains why that keeps every game-state effect of the loop).
//!
//! * Hook on `IsoPlayer.updateLOS()V`: reads the player's position and `ServerLOS`'s stored
//!   window centre for it, takes (or reuses) a snapshot of `IsoCell.objectList`, queries the
//!   grid, and fills one reused `LinkedHashSet` with the objects inside, in the stock set's
//!   iteration order. Then it runs the stock method.
//! * Hook on `IsoCell.getObjectList()`: the first call made inside that `updateLOS` (the loop's
//!   own, at bytecode 137; nothing before it in the method reaches `getObjectList`) gets the
//!   filtered set. Every other call gets the stock set untouched.
//!
//! The snapshot is rebuilt when the server tick changes, when the cell's set is a different
//! object, or when its `HashMap.modCount` changed (every add or remove bumps it), so the kept
//! objects are always members of the live set, in its current order. Positions in the snapshot
//! can be up to one tick old; `KNOX_FERRIC_LOS_MARGIN` (tiles, default 16) covers the movement.
//!
//! Anything unexpected (a class, field or method missing, a Java exception in our JNI calls,
//! another thread) makes that call fall back to the stock set and is counted.
//!
//! `KNOX_FERRIC_LOS_VERIFY=1` checks the claim on the running server: for every object a call
//! leaves out, it asks the stock `ServerLOS.isCouldSee(player, object.getCurrentSquare())` and
//! counts a violation if it is true. `KNOX_FERRIC_LOS_HALF` (default 49) shrinks the box for the
//! negative control: with a box smaller than the window, violations must appear.

use core::ffi::c_void;
use std::cell::Cell;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

use crate::handoff;
use crate::jni::{Env, FieldId, JObject, JValue, MethodId};
use crate::los::{DEFAULT_CELL, LosGrid, window_bounds};
use crate::{API, API_OK, CallInfo, HOOK_OK, HOOK_PANICKED, PRE_TICKS, RawCall, RawValue, TAG_OBJECT, ferric_log, proceed};

pub static GRID_ON: AtomicBool = AtomicBool::new(false);
pub static VERIFY: AtomicBool = AtomicBool::new(false);
static HALF_BITS: AtomicU32 = AtomicU32::new(0);
static MARGIN_BITS: AtomicU32 = AtomicU32::new(0);

// Per-tick sums, drained by `on_postupdate`.
pub static CALLS: AtomicU64 = AtomicU64::new(0);
pub static KEPT: AtomicU64 = AtomicU64::new(0);
pub static TOTAL: AtomicU64 = AtomicU64::new(0);
pub static REBUILDS: AtomicU64 = AtomicU64::new(0);
pub static PASSTHROUGH: AtomicU64 = AtomicU64::new(0);
/// Nanoseconds in `build` (snapshot, query, filling the set; verify work included when on).
pub static BUILD_NS: AtomicU64 = AtomicU64::new(0);
// Run totals.
pub static FALLBACKS: AtomicU64 = AtomicU64::new(0);
pub static OTHER_THREAD: AtomicU64 = AtomicU64::new(0);
pub static NESTED: AtomicU64 = AtomicU64::new(0);
pub static NO_WINDOW: AtomicU64 = AtomicU64::new(0);
pub static VERIFY_CHECKED: AtomicU64 = AtomicU64::new(0);
pub static VERIFY_VIOLATIONS: AtomicU64 = AtomicU64::new(0);
pub static VERIFY_KEPT_COULD_SEE: AtomicU64 = AtomicU64::new(0);
pub static VERIFY_PLAYER_INDEX_NONZERO: AtomicU64 = AtomicU64::new(0);
/// Verify mode: calls where the snapshot's length differed from the live set's `size()`.
pub static VERIFY_STALE: AtomicU64 = AtomicU64::new(0);
/// Characters found further than half the margin from their snapshot position before a query,
/// and so moved in the grid (`LosGrid::relocate`): a player's first position after joining, a
/// teleport. Run total.
pub static RELOCATED: AtomicU64 = AtomicU64::new(0);
pub static INIT_FAILED_AT: Mutex<&'static str> = Mutex::new("");

/// Grid capacity reserved at start-up (objects); the buffers grow past it only if the cell does.
const CAPACITY: usize = 32 * 1024;

pub fn configure(on: bool, verify: bool, half: f32, margin: f32) {
    GRID_ON.store(on, Ordering::Relaxed);
    VERIFY.store(on && verify, Ordering::Relaxed);
    HALF_BITS.store(half.to_bits(), Ordering::Relaxed);
    MARGIN_BITS.store(margin.to_bits(), Ordering::Relaxed);
}

pub fn half() -> f32 {
    f32::from_bits(HALF_BITS.load(Ordering::Relaxed))
}

pub fn margin() -> f32 {
    f32::from_bits(MARGIN_BITS.load(Ordering::Relaxed))
}


struct Ids {
    c_moving: JObject,
    c_hash_set: JObject,
    fid_x: FieldId,
    fid_y: FieldId,
    m_get_cell: MethodId,
    m_get_square: MethodId,
    fid_object_list: FieldId,
    c_los: JObject,
    fid_los_instance: FieldId,
    m_find_data: MethodId,
    m_is_could_see: MethodId,
    fid_px: FieldId,
    fid_py: FieldId,
    fid_player_index: FieldId,
    fid_hs_map: FieldId,
    fid_mod_count: FieldId,
    m_to_array: MethodId,
    m_size: MethodId,
    m_lhs_add: MethodId,
    m_lhs_clear: MethodId,
}

struct State {
    env: Env,
    ids: Ids,
    grid: LosGrid,
    /// The filtered set handed to the loop (global reference, lives for the process).
    out: JObject,
    /// `KNOX_FERRIC_HANDOFF=1` and the jar's classes found: the `Subset` view handed instead of
    /// `out`, and the bulk snapshot reader.
    handoff: Option<handoff::Out>,
    /// Snapshot: `objectList.toArray()` (global reference), the set it came from, its modCount.
    arr: JObject,
    arr_set: JObject,
    arr_mod: i32,
    arr_tick: u64,
    /// Hand-off only: snapshot indices of the characters (players), re-read before every query.
    chars: Vec<u32>,
}

// SAFETY: every `JObject` in `State` is a global reference and every ID is a JNI field or method
// ID; JNI makes both valid on any thread. `env` is only used after checking it is the calling
// thread's own (`on_update_los` compares it with the caller's `JNIEnv`).
unsafe impl Send for State {}

static STATE: Mutex<Option<State>> = Mutex::new(None);

thread_local! {
    /// Set by `on_update_los` for the duration of the stock call: the filtered set the next
    /// `getObjectList` on this thread returns (a global reference owned by `State`).
    static PENDING: Cell<JObject> = const { Cell::new(core::ptr::null_mut()) };
    static DEPTH: Cell<u32> = const { Cell::new(0) };
}

/// `KNOX_FERRIC_REDIRECT=1` and both redirect patches registered: the filtered set goes to the
/// Java static `knox.ferric.ObjectListRedirect.pending`, which the patched `getObjectList` call in
/// each `updateLOS` takes, and `IsoCell.getObjectList` itself is not hooked.
pub static REDIRECT: AtomicBool = AtomicBool::new(false);
/// `ObjectListRedirect.taken` / `.passed`, sampled at the end of the run.
pub static REDIRECT_TAKEN: AtomicU64 = AtomicU64::new(0);
pub static REDIRECT_PASSED: AtomicU64 = AtomicU64::new(0);
/// Set if the redirect class could not be loaded or set up (then nothing is filtered).
pub static REDIRECT_FAILED: AtomicBool = AtomicBool::new(false);

#[derive(Clone, Copy)]
struct Redirect {
    class: JObject,
    fid_pending: FieldId,
    fid_taken: FieldId,
    fid_passed: FieldId,
}

thread_local! {
    static RD: Cell<Option<Redirect>> = const { Cell::new(None) };
}

/// The redirect class on this thread (loaded, and `owner` set to this thread, on first use).
///
/// # Safety
/// `env` is the calling thread's `JNIEnv`, no exception pending.
unsafe fn redirect(env: Env) -> Option<Redirect> {
    if let Some(r) = RD.get() {
        return Some(r);
    }
    if REDIRECT_FAILED.load(Ordering::Relaxed) {
        return None;
    }
    unsafe {
        let class = env.load_class(c"knox.ferric.ObjectListRedirect");
        let thread = env.find_class(c"java/lang/Thread");
        let r = if class.is_null() || thread.is_null() || env.take_exception() {
            None
        } else {
            let current = env.get_static_method_id(thread, c"currentThread", c"()Ljava/lang/Thread;");
            let fid_owner = env.get_static_field_id(class, c"owner", c"Ljava/lang/Thread;");
            let r = Redirect {
                class,
                fid_pending: env.get_static_field_id(class, c"pending", c"Ljava/util/Set;"),
                fid_taken: env.get_static_field_id(class, c"taken", c"J"),
                fid_passed: env.get_static_field_id(class, c"passed", c"J"),
            };
            let ok = !env.take_exception()
                && ![current, fid_owner, r.fid_pending, r.fid_taken, r.fid_passed].iter().any(|p| p.is_null());
            if ok {
                let me = env.call_static_object(thread, current, &[]);
                if !me.is_null() && !env.take_exception() {
                    env.set_static_object_field(class, fid_owner, me);
                }
                env.delete_local_ref(me);
            }
            (ok && !env.take_exception()).then_some(r)
        };
        env.delete_local_ref(thread);
        match r {
            Some(r) => RD.set(Some(r)),
            None => {
                env.delete_global_ref(class);
                REDIRECT_FAILED.store(true, Ordering::Relaxed);
                ferric_log("knox-ferric: redirect class not usable; LOS grid and animal filter hand the loop the stock set");
            }
        }
        r
    }
}

/// Hands `filtered` (a global reference, or null for none) to the `getObjectList` call of the
/// `updateLOS` about to run on this thread: through the redirect class's static when the call
/// site is redirected, else through the `getObjectList` hook. `animal_hook` uses it too.
///
/// # Safety
/// `env` is the calling thread's `JNIEnv`, no exception pending.
pub unsafe fn set_pending(env: Env, filtered: JObject) {
    if REDIRECT.load(Ordering::Relaxed) {
        if let Some(r) = unsafe { redirect(env) } {
            unsafe { env.set_static_object_field(r.class, r.fid_pending, filtered) };
        }
        return;
    }
    PENDING.set(filtered);
}

thread_local! {
    /// The `JNIEnv` of the `updateLOS` hook running on this thread, for its panic handler.
    static HOOK_ENV: Cell<Option<Env>> = const { Cell::new(None) };
}

/// Records `env` for `clear_after_panic`.
pub fn enter(env: Env) {
    HOOK_ENV.set(Some(env));
}

/// For a hook's panic handler: clears the pending set (thread-local and redirect static), so no
/// later loop can take a set meant for another call.
pub fn clear_after_panic() {
    match HOOK_ENV.get() {
        // SAFETY: the env recorded by `enter` on this thread, inside the same hook call.
        Some(env) => unsafe { clear_pending(env) },
        None => PENDING.set(core::ptr::null_mut()),
    }
}

/// Clears the pending set after the stock call, preserving any exception it threw.
///
/// # Safety
/// `env` is the calling thread's `JNIEnv`.
pub unsafe fn clear_pending(env: Env) {
    PENDING.set(core::ptr::null_mut());
    if !REDIRECT.load(Ordering::Relaxed) {
        return;
    }
    let Some(r) = RD.get() else { return };
    unsafe {
        let thrown = env.exception_occurred();
        if !thrown.is_null() {
            env.exception_clear();
        }
        env.set_static_object_field(r.class, r.fid_pending, core::ptr::null_mut());
        if !thrown.is_null() {
            env.throw(thrown);
            env.delete_local_ref(thrown);
        }
    }
}

/// Copies the redirect class's counters into `REDIRECT_TAKEN` / `REDIRECT_PASSED`.
///
/// # Safety
/// `env` is the calling thread's `JNIEnv`, no exception pending.
pub unsafe fn sample_redirect(env: Env) {
    if let Some(r) = RD.get() {
        unsafe {
            REDIRECT_TAKEN.store(env.get_static_long_field(r.class, r.fid_taken).max(0) as u64, Ordering::Relaxed);
            REDIRECT_PASSED.store(env.get_static_long_field(r.class, r.fid_passed).max(0) as u64, Ordering::Relaxed);
        }
    }
}

fn init_failed(step: &'static str) -> Option<Ids> {
    *INIT_FAILED_AT.lock().unwrap_or_else(|e| e.into_inner()) = step;
    None
}

/// # Safety
/// `env` must be the calling thread's `JNIEnv`, with no exception pending.
unsafe fn resolve(env: Env) -> Option<Ids> {
    unsafe {
        let c_moving = env.load_class(c"zombie.iso.IsoMovingObject");
        let c_cell = env.load_class(c"zombie.iso.IsoCell");
        let c_los = env.load_class(c"zombie.network.ServerLOS");
        let c_data = env.load_class(c"zombie.network.ServerLOS$PlayerData");
        let c_player = env.load_class(c"zombie.characters.IsoPlayer");
        if [c_moving, c_cell, c_los, c_data, c_player].iter().any(|c| c.is_null()) {
            return init_failed("load game classes");
        }
        let local_hs = env.find_class(c"java/util/HashSet");
        let local_hm = env.find_class(c"java/util/HashMap");
        let local_set = env.find_class(c"java/util/Set");
        let local_lhs = env.find_class(c"java/util/LinkedHashSet");
        if env.take_exception() || [local_hs, local_hm, local_set, local_lhs].iter().any(|c| c.is_null()) {
            return init_failed("find java.util classes");
        }
        let ids = Ids {
            c_moving,
            c_hash_set: env.new_global_ref(local_hs),
            fid_x: env.get_field_id(c_moving, c"x", c"F"),
            fid_y: env.get_field_id(c_moving, c"y", c"F"),
            m_get_cell: env.get_method_id(c_moving, c"getCell", c"()Lzombie/iso/IsoCell;"),
            m_get_square: env.get_method_id(c_moving, c"getCurrentSquare", c"()Lzombie/iso/IsoGridSquare;"),
            fid_object_list: env.get_field_id(c_cell, c"objectList", c"Ljava/util/Set;"),
            c_los,
            fid_los_instance: env.get_static_field_id(c_los, c"instance", c"Lzombie/network/ServerLOS;"),
            m_find_data: env.get_method_id(
                c_los,
                c"findData",
                c"(Lzombie/characters/IsoPlayer;)Lzombie/network/ServerLOS$PlayerData;",
            ),
            m_is_could_see: env.get_method_id(
                c_los,
                c"isCouldSee",
                c"(Lzombie/characters/IsoPlayer;Lzombie/iso/IsoGridSquare;)Z",
            ),
            fid_px: env.get_field_id(c_data, c"px", c"I"),
            fid_py: env.get_field_id(c_data, c"py", c"I"),
            fid_player_index: env.get_field_id(c_player, c"playerIndex", c"I"),
            fid_hs_map: env.get_field_id(local_hs, c"map", c"Ljava/util/HashMap;"),
            fid_mod_count: env.get_field_id(local_hm, c"modCount", c"I"),
            m_to_array: env.get_method_id(local_set, c"toArray", c"()[Ljava/lang/Object;"),
            m_size: env.get_method_id(local_set, c"size", c"()I"),
            m_lhs_add: env.get_method_id(local_lhs, c"add", c"(Ljava/lang/Object;)Z"),
            m_lhs_clear: env.get_method_id(local_lhs, c"clear", c"()V"),
        };
        let pending = env.take_exception();
        for c in [local_hs, local_hm, local_set, local_lhs] {
            env.delete_local_ref(c);
        }
        env.delete_global_ref(c_cell);
        env.delete_global_ref(c_data);
        env.delete_global_ref(c_player);
        let ptrs = [
            ids.c_hash_set,
            ids.fid_x,
            ids.fid_y,
            ids.m_get_cell,
            ids.m_get_square,
            ids.fid_object_list,
            ids.fid_los_instance,
            ids.m_find_data,
            ids.m_is_could_see,
            ids.fid_px,
            ids.fid_py,
            ids.fid_player_index,
            ids.fid_hs_map,
            ids.fid_mod_count,
            ids.m_to_array,
            ids.m_size,
            ids.m_lhs_add,
            ids.m_lhs_clear,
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
        let lhs = env.find_class(c"java/util/LinkedHashSet");
        let ctor = if lhs.is_null() { core::ptr::null_mut() } else { env.get_method_id(lhs, c"<init>", c"(I)V") };
        let local = if ctor.is_null() || env.take_exception() {
            core::ptr::null_mut()
        } else {
            env.new_object(lhs, ctor, &[JValue { i: 8192 }])
        };
        let out = if local.is_null() || env.take_exception() { core::ptr::null_mut() } else { env.new_global_ref(local) };
        env.delete_local_ref(local);
        env.delete_local_ref(lhs);
        if out.is_null() {
            init_failed("create the filtered set");
            return None;
        }
        Some(State {
            env,
            ids,
            grid: LosGrid::with_capacity(CAPACITY, DEFAULT_CELL),
            out,
            handoff: if crate::HANDOFF.load(Ordering::Relaxed) {
                let h = handoff::Out::new(env);
                handoff::LOS_ACTIVE.store(h.is_some(), Ordering::Relaxed);
                h
            } else {
                None
            },
            arr: core::ptr::null_mut(),
            arr_set: core::ptr::null_mut(),
            arr_mod: 0,
            arr_tick: u64::MAX,
            chars: Vec::new(),
        })
    }
}

/// Builds the filtered set for `player`. `Err(())` means: hand the loop the stock set (any Java
/// exception we raised has been cleared).
///
/// # Safety
/// `st.env` is the calling thread's `JNIEnv`, no exception pending, `player` a live reference to
/// an `IsoPlayer`.
unsafe fn build(st: &mut State, player: JObject) -> Result<(), ()> {
    let env = st.env;
    let ids = &st.ids;
    unsafe {
        let x = env.get_float_field(player, ids.fid_x);
        let y = env.get_float_field(player, ids.fid_y);
        let los = env.get_static_object_field(ids.c_los, ids.fid_los_instance);
        if los.is_null() || env.take_exception() {
            return Err(());
        }
        let data = env.call_object(los, ids.m_find_data, &[JValue { l: player }]);
        if env.take_exception() {
            env.delete_local_ref(los);
            return Err(());
        }
        let window = if data.is_null() {
            NO_WINDOW.fetch_add(1, Ordering::Relaxed);
            None
        } else {
            let w = (env.get_int_field(data, ids.fid_px), env.get_int_field(data, ids.fid_py));
            env.delete_local_ref(data);
            Some(w)
        };

        let cell = env.call_object(player, ids.m_get_cell, &[]);
        if cell.is_null() || env.take_exception() {
            env.delete_local_ref(los);
            return Err(());
        }
        let set = env.get_object_field(cell, ids.fid_object_list);
        env.delete_local_ref(cell);
        if set.is_null() {
            env.delete_local_ref(los);
            return Err(());
        }

        // Rebuild the snapshot unless it is this tick's, of this set, with no add or remove since.
        let tick = PRE_TICKS.load(Ordering::Relaxed);
        let mod_count = if env.is_instance_of(set, ids.c_hash_set) {
            let map = env.get_object_field(set, ids.fid_hs_map);
            let m = if map.is_null() { None } else { Some(env.get_int_field(map, ids.fid_mod_count)) };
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
                env.delete_local_ref(los);
                return Err(());
            }
            st.arr = env.new_global_ref(local);
            env.delete_local_ref(local);
            st.arr_set = env.new_global_ref(set);
            st.arr_mod = mod_count.unwrap_or(0);
            st.arr_tick = tick;
            let n = env.array_length(st.arr);
            st.grid.clear();
            let mut read = false;
            if let Some(h) = st.handoff.as_mut()
                && h.set_items(env, st.arr).is_ok()
                && h.read(env, st.arr, n.max(0) as usize).is_ok()
            {
                read = true;
                if VERIFY.load(Ordering::Relaxed) {
                    let null = core::ptr::null_mut();
                    handoff::verify_read(env, h, st.arr, ids.c_moving, null, null, null, ids.fid_x, ids.fid_y);
                }
                let (kind, xy) = (h.kind(), h.xy());
                st.chars.clear();
                for i in 0..kind.len() {
                    if kind[i] == handoff::CHARACTER {
                        st.chars.push(i as u32);
                    }
                    if kind[i] == handoff::OTHER {
                        st.grid.push(f32::NAN, f32::NAN);
                    } else {
                        st.grid.push(xy[2 * i], xy[2 * i + 1]);
                    }
                }
            } else if st.handoff.is_some() {
                // The Java side failed: drop it for the rest of the run and read the old way.
                st.handoff = None;
                st.chars.clear();
                handoff::LOS_ACTIVE.store(false, Ordering::Relaxed);
                handoff::FALLBACKS.fetch_add(1, Ordering::Relaxed);
            }
            if !read {
                for i in 0..n {
                    let o = env.array_element(st.arr, i);
                    if !o.is_null() && env.is_instance_of(o, ids.c_moving) {
                        st.grid.push(env.get_float_field(o, ids.fid_x), env.get_float_field(o, ids.fid_y));
                    } else {
                        // Not placeable: always handed on, as the stock loop would see it.
                        st.grid.push(f32::NAN, f32::NAN);
                    }
                    env.delete_local_ref(o);
                }
            }
            st.grid.finish();
            if env.take_exception() {
                st.arr_tick = u64::MAX;
                env.delete_local_ref(set);
                env.delete_local_ref(los);
                return Err(());
            }
            REBUILDS.fetch_add(1, Ordering::Relaxed);
        }
        if VERIFY.load(Ordering::Relaxed) {
            let live = env.call_int(set, ids.m_size, &[]);
            if env.take_exception() || live < 0 || live as usize != st.grid.len() {
                VERIFY_STALE.fetch_add(1, Ordering::Relaxed);
            }
        }
        env.delete_local_ref(set);

        // A player can move much further than the margin within one tick (its first position
        // after joining, a teleport), between the snapshot and this query: the verify runs found
        // exactly that. So every query first re-reads the snapshot's characters (one call) and
        // moves any that went further than half the margin.
        if !st.chars.is_empty()
            && let Some(h) = st.handoff.as_mut()
        {
            match h.read_some(env, st.arr, &st.chars) {
                Ok(now) => {
                    let tol = 0.5 * margin();
                    for (j, &i) in st.chars.iter().enumerate() {
                        let (nx, ny) = (now[2 * j], now[2 * j + 1]);
                        let (ox, oy) = st.grid.pos(i);
                        if nx.is_finite() && ny.is_finite() && ((nx - ox).abs() > tol || (ny - oy).abs() > tol) {
                            st.grid.relocate(i, nx, ny);
                            RELOCATED.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                }
                Err(()) => {
                    st.handoff = None;
                    st.chars.clear();
                    handoff::LOS_ACTIVE.store(false, Ordering::Relaxed);
                    handoff::FALLBACKS.fetch_add(1, Ordering::Relaxed);
                    st.arr_tick = u64::MAX;
                    env.delete_local_ref(los);
                    return Err(());
                }
            }
        }

        let boxes = window_bounds((x, y), window, half(), margin());
        let n_objects = st.grid.len() as u32;
        let kept = st.grid.query(&boxes);
        let failed = if let Some(h) = st.handoff.as_mut() {
            h.fill(env, kept, core::ptr::null_mut()).is_err()
        } else {
            env.call_void(st.out, ids.m_lhs_clear, &[]);
            let mut failed = env.take_exception();
            for &i in kept {
                if failed {
                    break;
                }
                let o = env.array_element(st.arr, i as i32);
                env.call_boolean(st.out, ids.m_lhs_add, &[JValue { l: o }]);
                env.delete_local_ref(o);
                failed = env.take_exception();
            }
            failed
        };
        if failed {
            env.delete_local_ref(los);
            return Err(());
        }
        CALLS.fetch_add(1, Ordering::Relaxed);
        KEPT.fetch_add(kept.len() as u64, Ordering::Relaxed);
        TOTAL.fetch_add(u64::from(n_objects), Ordering::Relaxed);

        if VERIFY.load(Ordering::Relaxed) {
            if env.get_int_field(player, ids.fid_player_index) != 0 {
                VERIFY_PLAYER_INDEX_NONZERO.fetch_add(1, Ordering::Relaxed);
            }
            let mut next_kept = kept.iter().copied().peekable();
            let (mut viol, mut nviol) = ([0u32; 8], 0usize);
            for i in 0..n_objects {
                let is_kept = next_kept.peek() == Some(&i);
                if is_kept {
                    next_kept.next();
                }
                let o = env.array_element(st.arr, i as i32);
                if o.is_null() || !env.is_instance_of(o, ids.c_moving) {
                    env.delete_local_ref(o);
                    continue;
                }
                let sq = env.call_object(o, ids.m_get_square, &[]);
                if !sq.is_null() && !env.take_exception() {
                    let see = env.call_boolean(los, ids.m_is_could_see, &[JValue { l: player }, JValue { l: sq }]);
                    if !env.take_exception() && see {
                        if is_kept {
                            VERIFY_KEPT_COULD_SEE.fetch_add(1, Ordering::Relaxed);
                        } else {
                            VERIFY_VIOLATIONS.fetch_add(1, Ordering::Relaxed);
                            if nviol < viol.len() {
                                viol[nviol] = i;
                                nviol += 1;
                            }
                        }
                    }
                }
                if !is_kept {
                    VERIFY_CHECKED.fetch_add(1, Ordering::Relaxed);
                }
                env.take_exception();
                env.delete_local_ref(sq);
                env.delete_local_ref(o);
            }
            for &i in &viol[..nviol] {
                log_violation(env, st, i, (x, y), window);
            }
        }
        env.delete_local_ref(los);
        Ok(())
    }
}

static VIOLATIONS_LOGGED: AtomicU64 = AtomicU64::new(0);

/// Verify mode: one log line for a left-out object the stock `isCouldSee` accepted (at most 40
/// per run): what it is, the position the grid placed it at, where it is now, the square
/// `isCouldSee` was asked about, and the player's position and window, so a stale position, a
/// square away from the object's position and a query bug can be told apart.
///
/// # Safety
/// `env` the calling thread's, no exception pending; `i` an index into `st.arr`.
unsafe fn log_violation(env: Env, st: &State, i: u32, player: (f32, f32), window: Option<(i32, i32)>) {
    if VIOLATIONS_LOGGED.fetch_add(1, Ordering::Relaxed) >= 40 {
        return;
    }
    unsafe {
        let ids = &st.ids;
        let o = env.array_element(st.arr, i as i32);
        let (sx, sy) = st.grid.pos(i);
        let (lx, ly) = (env.get_float_field(o, ids.fid_x), env.get_float_field(o, ids.fid_y));
        let load = |n: &core::ffi::CStr| env.load_class(n);
        let (ca, cz, cc, cv, cq) = (
            load(c"zombie.characters.animals.IsoAnimal"),
            load(c"zombie.characters.IsoZombie"),
            load(c"zombie.characters.IsoGameCharacter"),
            load(c"zombie.vehicles.BaseVehicle"),
            load(c"zombie.iso.IsoGridSquare"),
        );
        let mut kind = match handoff::jni_kind(env, o, ids.c_moving, ca, cz, cc) {
            handoff::ANIMAL => "animal",
            handoff::ZOMBIE => "zombie",
            handoff::CHARACTER => "character",
            handoff::MOVING => "other moving",
            _ => "not moving",
        };
        if kind == "other moving" && !cv.is_null() && env.is_instance_of(o, cv) {
            kind = "vehicle";
        }
        let sq = env.call_object(o, ids.m_get_square, &[]);
        let mut square = String::from("none");
        if !sq.is_null() && !env.take_exception() && !cq.is_null() {
            let gx = env.get_method_id(cq, c"getX", c"()I");
            let gy = env.get_method_id(cq, c"getY", c"()I");
            let gz = env.get_method_id(cq, c"getZ", c"()I");
            if !gx.is_null() && !gy.is_null() && !gz.is_null() && !env.take_exception() {
                let (qx, qy, qz) = (env.call_int(sq, gx, &[]), env.call_int(sq, gy, &[]), env.call_int(sq, gz, &[]));
                if !env.take_exception() {
                    square = format!("({qx}, {qy}, {qz})");
                }
            }
        }
        env.take_exception();
        env.delete_local_ref(sq);
        env.delete_local_ref(o);
        for c in [ca, cz, cc, cv, cq] {
            env.delete_global_ref(c);
        }
        ferric_log(&format!(
            "knox-ferric: LOS verify violation at tick {}: {kind}, snapshot ({sx}, {sy}), now ({lx}, {ly}), square {square}; player ({}, {}), window {:?}",
            PRE_TICKS.load(Ordering::Relaxed),
            player.0,
            player.1,
            window,
        ));
    }
}

/// `IsoPlayer.updateLOS()V`.
pub unsafe extern "C" fn on_update_los(_user: *mut c_void, call: *mut RawCall, ret: *mut RawValue) -> i32 {
    catch_unwind(AssertUnwindSafe(|| {
        let Some(api) = (unsafe { API.load(Ordering::Acquire).as_ref() }) else {
            return HOOK_PANICKED;
        };
        if !GRID_ON.load(Ordering::Relaxed) {
            return proceed(api, call, ret);
        }
        let mut info = CallInfo::empty();
        if unsafe { (api.call_info)(call, &mut info) } != API_OK {
            FALLBACKS.fetch_add(1, Ordering::Relaxed);
            return proceed(api, call, ret);
        }
        let (Some(env), player) = (Env::from_raw(info.env), info.this) else {
            FALLBACKS.fetch_add(1, Ordering::Relaxed);
            return proceed(api, call, ret);
        };
        if DEPTH.get() != 0 {
            NESTED.fetch_add(1, Ordering::Relaxed);
            return proceed(api, call, ret);
        }
        enter(env);

        let mut filtered = core::ptr::null_mut();
        if let Ok(mut guard) = STATE.try_lock() {
            if guard.is_none() {
                match unsafe { new_state(env) } {
                    Some(st) => *guard = Some(st),
                    None => {
                        GRID_ON.store(false, Ordering::Relaxed);
                        let at = *INIT_FAILED_AT.lock().unwrap_or_else(|e| e.into_inner());
                        ferric_log(&format!("knox-ferric: LOS grid off: could not {at}"));
                    }
                }
            }
            if let Some(st) = guard.as_mut() {
                if st.env != env {
                    OTHER_THREAD.fetch_add(1, Ordering::Relaxed);
                } else {
                    let t0 = std::time::Instant::now();
                    let built = !player.is_null() && unsafe { build(st, player) }.is_ok();
                    BUILD_NS.fetch_add(t0.elapsed().as_nanos() as u64, Ordering::Relaxed);
                    if built {
                        filtered = st.handoff.as_ref().map_or(st.out, |h| h.set());
                    } else {
                        FALLBACKS.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
        } else {
            OTHER_THREAD.fetch_add(1, Ordering::Relaxed);
        }

        unsafe { set_pending(env, filtered) };
        DEPTH.set(1);
        let code = proceed(api, call, ret);
        DEPTH.set(0);
        // Cleared even if the stock call threw (`clear_pending` sets a pending throw aside).
        unsafe { clear_pending(env) };
        code
    }))
    .unwrap_or_else(|_| {
        clear_after_panic();
        DEPTH.set(0);
        HOOK_PANICKED
    })
}

/// `IsoCell.getObjectList()Ljava/util/Set;`.
pub unsafe extern "C" fn on_get_object_list(_user: *mut c_void, call: *mut RawCall, ret: *mut RawValue) -> i32 {
    catch_unwind(AssertUnwindSafe(|| {
        let Some(api) = (unsafe { API.load(Ordering::Acquire).as_ref() }) else {
            return HOOK_PANICKED;
        };
        let filtered = PENDING.replace(core::ptr::null_mut());
        if filtered.is_null() {
            PASSTHROUGH.fetch_add(1, Ordering::Relaxed);
            return proceed(api, call, ret);
        }
        let mut info = CallInfo::empty();
        let env = if unsafe { (api.call_info)(call, &mut info) } == API_OK { Env::from_raw(info.env) } else { None };
        let Some(env) = env else {
            FALLBACKS.fetch_add(1, Ordering::Relaxed);
            return proceed(api, call, ret);
        };
        // `getObjectList` is `return this.objectList;`, so not running it changes nothing else.
        let local = unsafe { env.new_local_ref(filtered) };
        if local.is_null() || ret.is_null() {
            FALLBACKS.fetch_add(1, Ordering::Relaxed);
            unsafe { env.delete_local_ref(local) };
            return proceed(api, call, ret);
        }
        unsafe {
            *ret = RawValue {
                tag: TAG_OBJECT,
                bits: local as usize as u64,
            }
        };
        HOOK_OK
    }))
    .unwrap_or(HOOK_PANICKED)
}
