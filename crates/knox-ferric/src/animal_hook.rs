//! `KNOX_FERRIC_ANIMAL_FILTER=1`: `IsoAnimal.updateLOS` walks only the objects that can change
//! its outcome instead of every moving object on the server (`animals.rs` explains why that keeps
//! every game-state effect of the loop).
//!
//! * Hook on `IsoAnimal.updateLOS()V`: when the animal's `lastAlerted` is settled, takes (or
//!   reuses) a snapshot of `IsoCell.objectList` with each object's kind, queries a grid of the
//!   zombies around the animal (`KNOX_FERRIC_ANIMAL_RADIUS`, default 10, plus
//!   `KNOX_FERRIC_ANIMAL_MARGIN`, default 8 tiles, for movement since the snapshot), and fills one
//!   reused `LinkedHashSet` with every player and other character, those zombies, and the animal
//!   itself, in the stock set's order. It clears `spottedChr` if a dropped zombie is eligible,
//!   hands the set to the loop through `los_hook`'s `getObjectList` hook, runs the stock method,
//!   and afterwards clears `spottedChr` if an eligible dropped zombie came after the last call.
//! * Other animals, vehicles and physics objects are dropped: the stock loop calls nothing for
//!   them.
//!
//! The snapshot is rebuilt as in `los_hook` (new tick, different set, or a changed `modCount`).
//! Anything unexpected makes that call fall back to the stock set and is counted.
//!
//! `KNOX_FERRIC_ANIMAL_VERIFY=1` checks the claim on the running server: before each filtered
//! loop it reads every dropped zombie's live position, floor, square and grapple flag the way the
//! stock loop does, and counts a violation for an eligible one within `ZOMBIE_EFFECT_DIST`. A
//! smaller `KNOX_FERRIC_ANIMAL_RADIUS` with no margin is the negative control.
//!
//! `KNOX_FERRIC_ANIMAL_PLAYERS=1` (B3a; needs the hand-off jar) also drops the players farther
//! than `animals::player_effect_dist(spottingDist)` plus the margin. Players can jump within a
//! tick (joining, teleports), so each filtered loop first re-reads every player's live position
//! (`Snapshot.readSome`, one call) and measures from that. Dropped players take part in the two
//! `spottedChr` fixes exactly as dropped zombies do (an eligible player: on the animal's floor,
//! with a square, not invisible, not in ghost mode). Verify counts an eligible dropped player
//! within `player_effect_dist` as a violation; `KNOX_FERRIC_ANIMAL_PLAYER_SHRINK` (tiles, default
//! 0) shrinks the players' reach for the negative control.

use core::ffi::c_void;
use std::cell::Cell;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

use crate::animals::{ZOMBIE_EFFECT_DIST, distance_to, dropped_after, player_effect_dist, same_floor, settled};
use crate::handoff;
use crate::jni::{Env, FieldId, JObject, JValue, MethodId};
use crate::los::{Bounds, DEFAULT_CELL, LosGrid};
use crate::{API, API_OK, CallInfo, HOOK_PANICKED, PRE_TICKS, RawCall, RawValue, ferric_log, los_hook, proceed};

pub static ON: AtomicBool = AtomicBool::new(false);
pub static VERIFY: AtomicBool = AtomicBool::new(false);
/// `KNOX_FERRIC_ANIMAL_PLAYERS=1`: far players are dropped too.
pub static PLAYERS: AtomicBool = AtomicBool::new(false);
static RADIUS_BITS: AtomicU32 = AtomicU32::new(0);
static MARGIN_BITS: AtomicU32 = AtomicU32::new(0);
static PLAYER_SHRINK_BITS: AtomicU32 = AtomicU32::new(0);

// Per-tick sums, drained by `on_postupdate`.
pub static CALLS: AtomicU64 = AtomicU64::new(0);
pub static KEPT: AtomicU64 = AtomicU64::new(0);
pub static TOTAL: AtomicU64 = AtomicU64::new(0);
pub static REBUILDS: AtomicU64 = AtomicU64::new(0);
/// Nanoseconds in the hook outside the stock loop (verify work included when on).
pub static HOOK_NS: AtomicU64 = AtomicU64::new(0);
// Run totals.
/// Animals handed the stock set because `lastAlerted` was not settled.
pub static UNSETTLED: AtomicU64 = AtomicU64::new(0);
pub static PRE_CLEARED: AtomicU64 = AtomicU64::new(0);
pub static POST_CLEARED: AtomicU64 = AtomicU64::new(0);
/// After a filtered loop: `spottedChr` held an object the loop was not handed (should not happen).
pub static CHR_NOT_KEPT: AtomicU64 = AtomicU64::new(0);
/// After a filtered loop: `lastAlerted` was no longer settled (should not happen).
pub static RAISED_IN_LOOP: AtomicU64 = AtomicU64::new(0);
pub static FALLBACKS: AtomicU64 = AtomicU64::new(0);
pub static ERRORS: AtomicU64 = AtomicU64::new(0);
pub static OTHER_THREAD: AtomicU64 = AtomicU64::new(0);
pub static NESTED: AtomicU64 = AtomicU64::new(0);
pub static VERIFY_CHECKED: AtomicU64 = AtomicU64::new(0);
pub static VERIFY_VIOLATIONS: AtomicU64 = AtomicU64::new(0);
/// Verify mode: kept zombies that were eligible and within `ZOMBIE_EFFECT_DIST` (the cases the
/// filter must keep; a control is only meaningful when there are some).
pub static VERIFY_KEPT_NEAR: AtomicU64 = AtomicU64::new(0);
pub static VERIFY_STALE: AtomicU64 = AtomicU64::new(0);
/// Players: snapshots that split them out, players handed on and dropped (summed over calls).
pub static PLAYER_SPLITS: AtomicU64 = AtomicU64::new(0);
pub static PLAYERS_KEPT: AtomicU64 = AtomicU64::new(0);
pub static PLAYERS_DROPPED: AtomicU64 = AtomicU64::new(0);
/// Verify, players: eligible dropped ones checked, those within `player_effect_dist`
/// (violations), and eligible kept ones within it (the control needs some).
pub static VERIFY_PLAYERS_CHECKED: AtomicU64 = AtomicU64::new(0);
pub static VERIFY_PLAYERS_VIOLATIONS: AtomicU64 = AtomicU64::new(0);
pub static VERIFY_PLAYERS_KEPT_NEAR: AtomicU64 = AtomicU64::new(0);
pub static INIT_FAILED_AT: Mutex<&'static str> = Mutex::new("");

const CAPACITY: usize = 32 * 1024;

pub fn configure(on: bool, verify: bool, radius: f32, margin: f32) {
    ON.store(on, Ordering::Relaxed);
    VERIFY.store(on && verify, Ordering::Relaxed);
    RADIUS_BITS.store(radius.to_bits(), Ordering::Relaxed);
    MARGIN_BITS.store(margin.to_bits(), Ordering::Relaxed);
}

pub fn radius() -> f32 {
    f32::from_bits(RADIUS_BITS.load(Ordering::Relaxed))
}

pub fn margin() -> f32 {
    f32::from_bits(MARGIN_BITS.load(Ordering::Relaxed))
}

/// Players: on (`KNOX_FERRIC_ANIMAL_PLAYERS=1`) and the control's shrink in tiles.
pub fn configure_players(on: bool, shrink: f32) {
    PLAYERS.store(on, Ordering::Relaxed);
    PLAYER_SHRINK_BITS.store(shrink.to_bits(), Ordering::Relaxed);
}

pub fn player_shrink() -> f32 {
    f32::from_bits(PLAYER_SHRINK_BITS.load(Ordering::Relaxed))
}

struct Ids {
    c_moving: JObject,
    c_animal: JObject,
    c_zombie: JObject,
    c_character: JObject,
    c_player: JObject,
    c_hash_set: JObject,
    fid_x: FieldId,
    fid_y: FieldId,
    m_get_x: MethodId,
    m_get_y: MethodId,
    m_get_z: MethodId,
    m_get_cell: MethodId,
    m_get_square: MethodId,
    m_grapple_only: MethodId,
    m_get_behavior: MethodId,
    m_invisible: MethodId,
    m_ghost: MethodId,
    fid_adef: FieldId,
    fid_spotting: FieldId,
    fid_last_alerted: FieldId,
    fid_spotted_chr: FieldId,
    fid_object_list: FieldId,
    fid_hs_map: FieldId,
    fid_mod_count: FieldId,
    m_to_array: MethodId,
    m_size: MethodId,
    m_contains: MethodId,
    m_lhs_add: MethodId,
    m_lhs_clear: MethodId,
}

struct State {
    env: Env,
    ids: Ids,
    /// Zombie positions, pushed in snapshot order: grid index `g` is snapshot index `zombies[g]`.
    grid: LosGrid,
    zombies: Vec<u32>,
    /// Snapshot indices always handed on: other characters, anything not placeable, and players
    /// unless they are split out.
    always: Vec<u32>,
    /// Players split out (`PLAYERS`, hand-off read), ascending; empty otherwise.
    players: Vec<u32>,
    /// `zombies` and `players` merged, ascending: what the filter may drop.
    droppable: Vec<u32>,
    near_players: Vec<u32>,
    merged: Vec<u32>,
    kept: Vec<u32>,
    out: JObject,
    /// `KNOX_FERRIC_HANDOFF=1` and the jar's classes found: the `Subset` view handed instead of
    /// `out` (the animal itself as its extra element), and the bulk snapshot reader.
    handoff: Option<handoff::Out>,
    arr: JObject,
    arr_set: JObject,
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
        let c_moving = env.load_class(c"zombie.iso.IsoMovingObject");
        let c_animal = env.load_class(c"zombie.characters.animals.IsoAnimal");
        let c_zombie = env.load_class(c"zombie.characters.IsoZombie");
        let c_character = env.load_class(c"zombie.characters.IsoGameCharacter");
        let c_behavior = env.load_class(c"zombie.characters.animals.behavior.BaseAnimalBehavior");
        let c_cell = env.load_class(c"zombie.iso.IsoCell");
        let c_player = env.load_class(c"zombie.characters.IsoPlayer");
        let c_defs = env.load_class(c"zombie.characters.animals.AnimalDefinitions");
        if [c_moving, c_animal, c_zombie, c_character, c_behavior, c_cell, c_player, c_defs].iter().any(|c| c.is_null()) {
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
            c_animal,
            c_zombie,
            c_character,
            c_player,
            c_hash_set: env.new_global_ref(local_hs),
            fid_x: env.get_field_id(c_moving, c"x", c"F"),
            fid_y: env.get_field_id(c_moving, c"y", c"F"),
            m_get_x: env.get_method_id(c_moving, c"getX", c"()F"),
            m_get_y: env.get_method_id(c_moving, c"getY", c"()F"),
            m_get_z: env.get_method_id(c_moving, c"getZ", c"()F"),
            m_get_cell: env.get_method_id(c_moving, c"getCell", c"()Lzombie/iso/IsoCell;"),
            m_get_square: env.get_method_id(c_moving, c"getCurrentSquare", c"()Lzombie/iso/IsoGridSquare;"),
            m_grapple_only: env.get_method_id(c_zombie, c"isReanimatedForGrappleOnly", c"()Z"),
            m_get_behavior: env.get_method_id(
                c_animal,
                c"getBehavior",
                c"()Lzombie/characters/animals/behavior/BaseAnimalBehavior;",
            ),
            m_invisible: env.get_method_id(c_character, c"isInvisible", c"()Z"),
            m_ghost: env.get_method_id(c_player, c"isGhostMode", c"()Z"),
            fid_adef: env.get_field_id(c_animal, c"adef", c"Lzombie/characters/animals/AnimalDefinitions;"),
            fid_spotting: env.get_field_id(c_defs, c"spottingDist", c"I"),
            fid_last_alerted: env.get_field_id(c_behavior, c"lastAlerted", c"F"),
            fid_spotted_chr: env.get_field_id(c_animal, c"spottedChr", c"Lzombie/iso/IsoMovingObject;"),
            fid_object_list: env.get_field_id(c_cell, c"objectList", c"Ljava/util/Set;"),
            fid_hs_map: env.get_field_id(local_hs, c"map", c"Ljava/util/HashMap;"),
            fid_mod_count: env.get_field_id(local_hm, c"modCount", c"I"),
            m_to_array: env.get_method_id(local_set, c"toArray", c"()[Ljava/lang/Object;"),
            m_size: env.get_method_id(local_set, c"size", c"()I"),
            m_contains: env.get_method_id(local_set, c"contains", c"(Ljava/lang/Object;)Z"),
            m_lhs_add: env.get_method_id(local_lhs, c"add", c"(Ljava/lang/Object;)Z"),
            m_lhs_clear: env.get_method_id(local_lhs, c"clear", c"()V"),
        };
        let pending = env.take_exception();
        for c in [local_hs, local_hm, local_set, local_lhs] {
            env.delete_local_ref(c);
        }
        env.delete_global_ref(c_behavior);
        env.delete_global_ref(c_cell);
        env.delete_global_ref(c_defs);
        let ptrs = [
            ids.c_hash_set,
            ids.fid_x,
            ids.fid_y,
            ids.m_get_x,
            ids.m_get_y,
            ids.m_get_z,
            ids.m_get_cell,
            ids.m_get_square,
            ids.m_grapple_only,
            ids.m_get_behavior,
            ids.m_invisible,
            ids.m_ghost,
            ids.fid_adef,
            ids.fid_spotting,
            ids.fid_last_alerted,
            ids.fid_spotted_chr,
            ids.fid_object_list,
            ids.fid_hs_map,
            ids.fid_mod_count,
            ids.m_to_array,
            ids.m_size,
            ids.m_contains,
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
            env.new_object(lhs, ctor, &[JValue { i: 4096 }])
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
            zombies: Vec::with_capacity(CAPACITY),
            always: Vec::with_capacity(4096),
            players: Vec::with_capacity(4096),
            droppable: Vec::with_capacity(CAPACITY),
            near_players: Vec::with_capacity(4096),
            merged: Vec::with_capacity(CAPACITY),
            kept: Vec::with_capacity(CAPACITY),
            out,
            handoff: if crate::HANDOFF.load(Ordering::Relaxed) {
                let h = handoff::Out::new(env);
                handoff::ANIMAL_ACTIVE.store(h.is_some(), Ordering::Relaxed);
                h
            } else {
                None
            },
            arr: core::ptr::null_mut(),
            arr_set: core::ptr::null_mut(),
            arr_mod: 0,
            arr_tick: u64::MAX,
        })
    }
}

/// Whether the stock loop would call `spotted` for the droppable object at snapshot index `i`:
/// a zombie that is not grapple-only, or (`i` in `players`) a player that is neither invisible nor
/// in ghost mode; either on the animal's floor and with a square. `Err` on a Java exception
/// (cleared).
///
/// # Safety
/// `env` is the calling thread's, no exception pending, `arr` the snapshot array.
unsafe fn eligible(env: Env, ids: &Ids, arr: JObject, i: u32, animal_z: f32, players: &[u32]) -> Result<bool, ()> {
    unsafe {
        let o = env.array_element(arr, i as i32);
        if o.is_null() {
            return Ok(false);
        }
        let skip = if players.binary_search(&i).is_ok() {
            env.call_boolean(o, ids.m_invisible, &[]) || (!env.exception_check() && env.call_boolean(o, ids.m_ghost, &[]))
        } else {
            env.call_boolean(o, ids.m_grapple_only, &[])
        };
        let mut r = Ok(false);
        if env.take_exception() {
            r = Err(());
        } else if !skip {
            let z = env.call_float(o, ids.m_get_z, &[]);
            if env.take_exception() {
                r = Err(());
            } else if same_floor(z, animal_z) {
                let sq = env.call_object(o, ids.m_get_square, &[]);
                r = if env.take_exception() { Err(()) } else { Ok(!sq.is_null()) };
                env.delete_local_ref(sq);
            }
        }
        env.delete_local_ref(o);
        r
    }
}

/// What `prepare` found: whether a dropped zombie is eligible (so the fixes apply), the animal's
/// floor, and the behaviour (local reference) for the after-loop check.
struct Prepared {
    any_dropped: bool,
    animal_z: f32,
}

/// Snapshot, query and filtered set for `animal`; clears `spottedChr` when the fixes apply.
/// `Ok(None)`: hand the loop the stock set without counting a fallback (lastAlerted unsettled).
///
/// # Safety
/// `st.env` is the calling thread's `JNIEnv`, no exception pending, `animal` a live `IsoAnimal`.
unsafe fn prepare(st: &mut State, animal: JObject) -> Result<Option<Prepared>, ()> {
    let env = st.env;
    unsafe {
        let behavior = env.call_object(animal, st.ids.m_get_behavior, &[]);
        if behavior.is_null() || env.take_exception() {
            return Err(());
        }
        let last_alerted = env.get_float_field(behavior, st.ids.fid_last_alerted);
        env.delete_local_ref(behavior);
        if !settled(last_alerted) {
            UNSETTLED.fetch_add(1, Ordering::Relaxed);
            return Ok(None);
        }
        let ax = env.get_float_field(animal, st.ids.fid_x);
        let ay = env.get_float_field(animal, st.ids.fid_y);
        let animal_z = env.call_float(animal, st.ids.m_get_z, &[]);
        let cell = env.call_object(animal, st.ids.m_get_cell, &[]);
        if cell.is_null() || env.take_exception() {
            return Err(());
        }
        let set = env.get_object_field(cell, st.ids.fid_object_list);
        env.delete_local_ref(cell);
        if set.is_null() {
            return Err(());
        }
        let r = fill(st, animal, set, ax, ay, animal_z);
        env.delete_local_ref(set);
        r.map(Some)
    }
}

/// # Safety
/// As for `prepare`; `set` is the cell's `objectList`.
unsafe fn fill(st: &mut State, animal: JObject, set: JObject, ax: f32, ay: f32, animal_z: f32) -> Result<Prepared, ()> {
    let env = st.env;
    unsafe {
        let tick = PRE_TICKS.load(Ordering::Relaxed);
        let mod_count = if env.is_instance_of(set, st.ids.c_hash_set) {
            let map = env.get_object_field(set, st.ids.fid_hs_map);
            let m = if map.is_null() { None } else { Some(env.get_int_field(map, st.ids.fid_mod_count)) };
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
            let local = env.call_object(set, st.ids.m_to_array, &[]);
            if local.is_null() || env.take_exception() {
                return Err(());
            }
            st.arr = env.new_global_ref(local);
            env.delete_local_ref(local);
            st.arr_set = env.new_global_ref(set);
            st.arr_mod = mod_count.unwrap_or(0);
            st.arr_tick = tick;
            let n = env.array_length(st.arr);
            st.grid.clear();
            st.zombies.clear();
            st.always.clear();
            st.players.clear();
            let split = PLAYERS.load(Ordering::Relaxed) && st.handoff.is_some();
            let mut read = false;
            if let Some(h) = st.handoff.as_mut()
                && h.set_items(env, st.arr).is_ok()
                && h.read(env, st.arr, n.max(0) as usize).is_ok()
            {
                read = true;
                if VERIFY.load(Ordering::Relaxed) {
                    let ids = &st.ids;
                    handoff::verify_read(
                        env,
                        h,
                        st.arr,
                        ids.c_moving,
                        ids.c_animal,
                        ids.c_zombie,
                        ids.c_character,
                        ids.fid_x,
                        ids.fid_y,
                    );
                }
                let (kind, xy) = (h.kind(), h.xy());
                for (i, &k) in kind.iter().enumerate() {
                    match k {
                        handoff::CHARACTER if split => {
                            let o = env.array_element(st.arr, i as i32);
                            let player = !o.is_null() && env.is_instance_of(o, st.ids.c_player);
                            env.delete_local_ref(o);
                            if player { st.players.push(i as u32) } else { st.always.push(i as u32) }
                        }
                        // Same split as the JNI path below.
                        handoff::OTHER | handoff::CHARACTER => st.always.push(i as u32),
                        handoff::ZOMBIE => {
                            st.grid.push(xy[2 * i], xy[2 * i + 1]);
                            st.zombies.push(i as u32);
                        }
                        _ => {}
                    }
                }
            } else if st.handoff.is_some() {
                st.handoff = None;
                handoff::ANIMAL_ACTIVE.store(false, Ordering::Relaxed);
                handoff::FALLBACKS.fetch_add(1, Ordering::Relaxed);
            }
            for i in (if read { n } else { 0 })..n {
                let o = env.array_element(st.arr, i);
                if o.is_null() || !env.is_instance_of(o, st.ids.c_moving) {
                    st.always.push(i as u32);
                } else if env.is_instance_of(o, st.ids.c_animal) {
                    // Dropped: the loop calls nothing for another animal (the animal itself is
                    // added separately).
                } else if env.is_instance_of(o, st.ids.c_zombie) {
                    st.grid.push(env.get_float_field(o, st.ids.fid_x), env.get_float_field(o, st.ids.fid_y));
                    st.zombies.push(i as u32);
                } else if env.is_instance_of(o, st.ids.c_character) {
                    st.always.push(i as u32);
                }
                // Anything else (vehicles, physics objects) is dropped: no call either.
                env.delete_local_ref(o);
            }
            st.grid.finish();
            if !read {
                st.players.clear(); // the JNI path: no live re-read, so players stay handed on
            }
            merge_into(&mut st.droppable, &st.zombies, &st.players);
            if env.take_exception() {
                st.arr_tick = u64::MAX;
                return Err(());
            }
            if !st.players.is_empty() {
                PLAYER_SPLITS.fetch_add(1, Ordering::Relaxed);
            }
            REBUILDS.fetch_add(1, Ordering::Relaxed);
        }
        if VERIFY.load(Ordering::Relaxed) {
            let live = env.call_int(set, st.ids.m_size, &[]);
            let n = env.array_length(st.arr);
            if env.take_exception() || live != n {
                VERIFY_STALE.fetch_add(1, Ordering::Relaxed);
            }
        }

        let reach = radius() + margin();
        let near = st.grid.query(&[Bounds::around(ax, ay, reach)]);
        st.kept.clear();
        let (mut a, mut b) = (0usize, 0usize);
        while a < st.always.len() || b < near.len() {
            let za = near.get(b).map(|&g| st.zombies[g as usize]);
            match (st.always.get(a), za) {
                (Some(&x), Some(z)) if x < z => {
                    st.kept.push(x);
                    a += 1;
                }
                (_, Some(z)) => {
                    st.kept.push(z);
                    b += 1;
                }
                (Some(&x), None) => {
                    st.kept.push(x);
                    a += 1;
                }
                (None, None) => break,
            }
        }
        st.near_players.clear();
        let mut spotting = 0;
        if !st.players.is_empty() {
            let adef = env.get_object_field(animal, st.ids.fid_adef);
            if adef.is_null() || env.take_exception() {
                return Err(()); // stock would throw on `adef.spottingDist` for a wild animal
            }
            spotting = env.get_int_field(adef, st.ids.fid_spotting);
            env.delete_local_ref(adef);
            let reach_p = player_effect_dist(spotting) + margin() - player_shrink();
            let Some(h) = st.handoff.as_mut() else {
                st.arr_tick = u64::MAX;
                return Err(());
            };
            match h.read_some(env, st.arr, &st.players) {
                Ok(now) => {
                    for (j, &i) in st.players.iter().enumerate() {
                        // A NaN distance is kept (stock's tests are all false for it anyway).
                        let d = distance_to(now[2 * j], now[2 * j + 1], ax, ay);
                        if d.is_nan() || d <= reach_p {
                            st.near_players.push(i);
                        }
                    }
                }
                Err(()) => {
                    st.handoff = None;
                    handoff::ANIMAL_ACTIVE.store(false, Ordering::Relaxed);
                    handoff::FALLBACKS.fetch_add(1, Ordering::Relaxed);
                    st.arr_tick = u64::MAX;
                    return Err(());
                }
            }
            merge_into(&mut st.merged, &st.kept, &st.near_players);
            core::mem::swap(&mut st.kept, &mut st.merged);
            PLAYERS_KEPT.fetch_add(st.near_players.len() as u64, Ordering::Relaxed);
            PLAYERS_DROPPED.fetch_add((st.players.len() - st.near_players.len()) as u64, Ordering::Relaxed);
        }
        let n_objects = env.array_length(st.arr) as u64;

        let (ids, arr) = (&st.ids, st.arr);
        let players = &st.players;
        let mut failed = false;
        let any_dropped = dropped_after(&st.droppable, &st.kept, None).any(|i| match eligible(env, ids, arr, i, animal_z, players) {
            Ok(e) => e,
            Err(()) => {
                failed = true;
                true
            }
        });
        if failed {
            return Err(());
        }

        if VERIFY.load(Ordering::Relaxed) {
            verify(env, ids, arr, &st.droppable, &st.kept, animal, animal_z, players, spotting)?;
        }

        let contains = env.call_boolean(set, ids.m_contains, &[JValue { l: animal }]);
        if env.take_exception() {
            return Err(());
        }
        if let Some(h) = st.handoff.as_mut() {
            // The animal itself last, as the old path added it.
            let extra = if contains { animal } else { core::ptr::null_mut() };
            h.fill(env, &st.kept, extra)?;
        } else {
            env.call_void(st.out, ids.m_lhs_clear, &[]);
            let mut failed = env.take_exception();
            for &i in &st.kept {
                if failed {
                    break;
                }
                let o = env.array_element(arr, i as i32);
                env.call_boolean(st.out, ids.m_lhs_add, &[JValue { l: o }]);
                env.delete_local_ref(o);
                failed = env.take_exception();
            }
            if !failed && contains {
                env.call_boolean(st.out, ids.m_lhs_add, &[JValue { l: animal }]);
            }
            if failed || env.take_exception() {
                return Err(());
            }
        }
        if any_dropped {
            let chr = env.get_object_field(animal, ids.fid_spotted_chr);
            if !chr.is_null() {
                env.set_object_field(animal, ids.fid_spotted_chr, core::ptr::null_mut());
                PRE_CLEARED.fetch_add(1, Ordering::Relaxed);
            }
            env.delete_local_ref(chr);
        }
        CALLS.fetch_add(1, Ordering::Relaxed);
        KEPT.fetch_add(st.kept.len() as u64 + 1, Ordering::Relaxed);
        TOTAL.fetch_add(n_objects, Ordering::Relaxed);
        Ok(Prepared { any_dropped, animal_z })
    }
}

/// # Safety
/// As for `fill`.
#[allow(clippy::too_many_arguments)]
unsafe fn verify(
    env: Env,
    ids: &Ids,
    arr: JObject,
    droppable: &[u32],
    kept: &[u32],
    animal: JObject,
    animal_z: f32,
    players: &[u32],
    spotting: i32,
) -> Result<(), ()> {
    unsafe {
        let ax = env.call_float(animal, ids.m_get_x, &[]);
        let ay = env.call_float(animal, ids.m_get_y, &[]);
        if env.take_exception() {
            return Err(());
        }
        let mut k = 0usize;
        for &z in droppable {
            while k < kept.len() && kept[k] < z {
                k += 1;
            }
            let is_kept = k < kept.len() && kept[k] == z;
            if !eligible(env, ids, arr, z, animal_z, players)? {
                continue;
            }
            let o = env.array_element(arr, z as i32);
            let (zx, zy) = (env.call_float(o, ids.m_get_x, &[]), env.call_float(o, ids.m_get_y, &[]));
            env.delete_local_ref(o);
            if env.take_exception() {
                return Err(());
            }
            let d = distance_to(zx, zy, ax, ay);
            let player = players.binary_search(&z).is_ok();
            // Within reach of an effect: the stock tests that matter are all `<` or `<=` on `d`.
            let near = d <= if player { player_effect_dist(spotting) } else { ZOMBIE_EFFECT_DIST };
            let (kept_near, checked, violations) = if player {
                (&VERIFY_PLAYERS_KEPT_NEAR, &VERIFY_PLAYERS_CHECKED, &VERIFY_PLAYERS_VIOLATIONS)
            } else {
                (&VERIFY_KEPT_NEAR, &VERIFY_CHECKED, &VERIFY_VIOLATIONS)
            };
            if is_kept {
                if near {
                    kept_near.fetch_add(1, Ordering::Relaxed);
                }
            } else {
                checked.fetch_add(1, Ordering::Relaxed);
                if near {
                    violations.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
        Ok(())
    }
}

/// `a` and `b` (each ascending, no common element) merged into `out`, ascending.
fn merge_into(out: &mut Vec<u32>, a: &[u32], b: &[u32]) {
    out.clear();
    let (mut i, mut j) = (0, 0);
    while i < a.len() && j < b.len() {
        if a[i] < b[j] {
            out.push(a[i]);
            i += 1;
        } else {
            out.push(b[j]);
            j += 1;
        }
    }
    out.extend_from_slice(&a[i..]);
    out.extend_from_slice(&b[j..]);
}

/// After the stock loop: if `spottedChr` holds an object, clear it when an eligible dropped zombie
/// comes after that object's place in the stock order.
///
/// # Safety
/// As for `prepare`.
unsafe fn finish(st: &mut State, animal: JObject, p: &Prepared) {
    let env = st.env;
    unsafe {
        let behavior = env.call_object(animal, st.ids.m_get_behavior, &[]);
        if !behavior.is_null() && !env.take_exception() && !settled(env.get_float_field(behavior, st.ids.fid_last_alerted)) {
            RAISED_IN_LOOP.fetch_add(1, Ordering::Relaxed);
        }
        env.delete_local_ref(behavior);
        if !p.any_dropped {
            return;
        }
        let chr = env.get_object_field(animal, st.ids.fid_spotted_chr);
        if chr.is_null() {
            return;
        }
        let mut at = None;
        for &k in &st.kept {
            let o = env.array_element(st.arr, k as i32);
            let same = env.is_same_object(o, chr);
            env.delete_local_ref(o);
            if same {
                at = Some(k);
                break;
            }
        }
        let Some(at) = at else {
            CHR_NOT_KEPT.fetch_add(1, Ordering::Relaxed);
            env.delete_local_ref(chr);
            return;
        };
        let (ids, arr, players) = (&st.ids, st.arr, &st.players);
        let mut failed = false;
        let later = dropped_after(&st.droppable, &st.kept, Some(at)).any(|i| match eligible(env, ids, arr, i, p.animal_z, players) {
            Ok(e) => e,
            Err(()) => {
                failed = true;
                true
            }
        });
        if failed {
            ERRORS.fetch_add(1, Ordering::Relaxed);
        } else if later {
            env.set_object_field(animal, ids.fid_spotted_chr, core::ptr::null_mut());
            POST_CLEARED.fetch_add(1, Ordering::Relaxed);
        }
        env.take_exception();
        env.delete_local_ref(chr);
    }
}

/// `IsoAnimal.updateLOS()V`.
pub unsafe extern "C" fn on_update_los(_user: *mut c_void, call: *mut RawCall, ret: *mut RawValue) -> i32 {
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
        let (Some(env), animal) = (Env::from_raw(info.env), info.this) else {
            FALLBACKS.fetch_add(1, Ordering::Relaxed);
            return proceed(api, call, ret);
        };
        if DEPTH.get() != 0 {
            NESTED.fetch_add(1, Ordering::Relaxed);
            return proceed(api, call, ret);
        }
        los_hook::enter(env);

        let t0 = std::time::Instant::now();
        let mut prepared = None;
        let mut filtered = core::ptr::null_mut();
        if let Ok(mut guard) = STATE.try_lock() {
            if guard.is_none() {
                match unsafe { new_state(env) } {
                    Some(st) => *guard = Some(st),
                    None => {
                        ON.store(false, Ordering::Relaxed);
                        let at = *INIT_FAILED_AT.lock().unwrap_or_else(|e| e.into_inner());
                        ferric_log(&format!("knox-ferric: animal filter off: could not {at}"));
                    }
                }
            }
            if let Some(st) = guard.as_mut() {
                if st.env != env {
                    OTHER_THREAD.fetch_add(1, Ordering::Relaxed);
                } else if !animal.is_null() {
                    match unsafe { prepare(st, animal) } {
                        Ok(Some(p)) => {
                            prepared = Some(p);
                            filtered = st.handoff.as_ref().map_or(st.out, |h| h.set());
                        }
                        Ok(None) => {}
                        Err(()) => {
                            FALLBACKS.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                }
            }
        } else {
            OTHER_THREAD.fetch_add(1, Ordering::Relaxed);
        }
        let mut hook_ns = t0.elapsed().as_nanos() as u64;

        unsafe { los_hook::set_pending(env, filtered) };
        DEPTH.set(1);
        let code = proceed(api, call, ret);
        DEPTH.set(0);
        unsafe { los_hook::clear_pending(env) };

        if let Some(p) = prepared {
            let t1 = std::time::Instant::now();
            if let Ok(mut guard) = STATE.try_lock() {
                if let Some(st) = guard.as_mut() {
                    // Only after a clean return: a thrown exception is left to the caller.
                    if code == crate::HOOK_OK && !unsafe { env.exception_check() } {
                        unsafe { finish(st, animal, &p) };
                    }
                }
            }
            hook_ns += t1.elapsed().as_nanos() as u64;
        }
        HOOK_NS.fetch_add(hook_ns, Ordering::Relaxed);
        code
    }))
    .unwrap_or_else(|_| {
        los_hook::clear_after_panic();
        DEPTH.set(0);
        HOOK_PANICKED
    })
}
