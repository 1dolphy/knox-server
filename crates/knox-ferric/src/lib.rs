//! `knox-ferric`: Native `ferric` JVM agent mod (`libknox_ferric.dylib`) attaching `KnoxSim`
//! directly into Project Zomboid 42.22.2's `GameServer` (`ServerMap` & `ZombiePopulationManager`).
//!
//! Speaks `ferric`'s versioned C ABI (`ABI_VERSION = 4`) directly with zero cross-workspace
//! compile dependencies, catching all panics inside the mod boundary (`panic = "unwind"`).
//!
//! Hooks:
//! - `zombie/network/ServerMap.preupdate()V` & `postupdate()V`: drives `KnoxSim` in lockstep
//!   with the dedicated server tick and records sub-microsecond step telemetry.
//! - `zombie/popman/ZombiePopulationManager.n_init(ZZIIII)V`: captures map cell bounds.
//! - `zombie/popman/ZombiePopulationManager.n_updateMain(FD)V`: intercepts `libPZPopMan`;
//!   when `KNOX_FERRIC_TAKEOVER=1`, bypasses vanilla C++ `libPZPopMan` completely!
//! - `zombie/popman/ZombiePopulationManager.n_worldSound(IIII)V`: feeds engine world sounds
//!   directly into `KnoxSim::emit_sound`!
//! - `zombie/popman/LoadedAreas.set()Z` / `add(IIII)V` and `ZombiePopulationManager.n_loadedAreas(I[IZ)V`
//!   (observe only): how many areas the stock server offers the native population manager per
//!   update and how many it actually hands over. `LoadedAreas.add` drops every area past its
//!   `MAX_AREAS = 64`, so the difference is what the stock server silently forgets.
//!   With `KNOX_FERRIC_MERGE_CELLS=1` the per-server-cell list is replaced by an exact rectangle
//!   cover of the same cells (`areas.rs`), so it fits the 64 entries far past ten spread players.
//! - With `KNOX_FERRIC_PROFILE=1`: inclusive time and call count per server tick of the stock
//!   server's main subsystems ([`PROFILED`]). Each hooked call costs about 0.3 us of hook
//!   overhead, which is reported with the call counts.
//! - `zombie/network/ServerMap.getUniqueZombieId()S` (observe only): zombie network IDs come from a
//!   16-bit counter that wraps without checking whether an ID is still live; counts allocations.
//! - `zombie/network/IsoObjectID.allocateID()S`: counts network IDs the stock 16-bit counter
//!   hands out while its own map still holds them; `KNOX_FERRIC_ID_GUARD=1` replaces such an ID by
//!   the next free one (`ids.rs`, `ids_hook.rs`).
//! - With `KNOX_FERRIC_VEH_FILTER=1`: `IsoZombie.isVehicleBetween(FFF)Z` tests only the vehicles
//!   near the zombie-player segment, with the stock `getIntersectPoint` (`vehicles.rs`,
//!   `vehicle_hook.rs`).
//! - With `KNOX_FERRIC_LOS_GRID=1`: `IsoPlayer.updateLOS()V` and `IsoCell.getObjectList()` make the
//!   per-player line-of-sight loop walk only the objects that can be in the player's `ServerLOS`
//!   window instead of every object in the cell (`los.rs`, `los_hook.rs`).

mod animal_hook;
mod animals;
mod areas;
mod chunk_measure;
mod auth;
mod conn_slots;
mod auth_hook;
mod entity_hook;
mod handoff;
mod header_pool;
mod admission;
mod chunk_cache;
mod fast_save;
mod parallel_packer;
mod fast_zombie_ingest;
mod live_telemetry;
mod world_horde;
mod ids;
mod ids_hook;
mod jni;
mod edge_probe;
mod knox_zombies;
mod player_db;
// The client mod uses `decode`; the server only `encode`.
#[allow(dead_code)]
mod zombie_wire;
mod los;
mod los_hook;
mod packer_hook;
mod relevance;
mod save_wake;
mod door_slot;
mod scan_fixes;
mod slow;
mod tick_gate;
mod vehicle_hook;
mod vehicles;

use core::ffi::c_void;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

use areas::{CellMerger, Rect};
use knox_horde::World as HordeWorld;
use knox_sim::{KnoxSim, PlayerInput, SimConfig, SoundEvent};
use knox_world::ChunkStore;
use std::sync::Arc;

// --- Ferric ABI v4 C definitions (matches `ferric-sdk/src/abi.rs`) ---
// The agent accepts exactly its own version: an ABI-3 agent refuses this mod, and the reverse.
const ABI_VERSION: u32 = 4;
const API_OK: i32 = 0;
const HOOK_OK: i32 = 0;
const HOOK_THROWN: i32 = 1;
const HOOK_PANICKED: i32 = 2;
const REGISTER_EXACT: u32 = 0;
/// `RawPatch.kind`: turn calls to one method into calls to a static method (ferric `redirect_call`).
const PATCH_REDIRECT: u32 = 2;

/// `ferric-sdk` `RawPatch` (ABI 4), for `register_patch`.
#[repr(C)]
struct RawPatch {
    kind: u32,
    /// How many call sites the method must have (0: at least one); otherwise it is not applied.
    expect: u32,
    from: i32,
    to: i32,
    call_owner: FerricStr,
    call_name: FerricStr,
    call_descriptor: FerricStr,
    to_owner: FerricStr,
    to_name: FerricStr,
    to_descriptor: FerricStr,
}

/// The jar holding `knox.ferric.ObjectListRedirect`, in the mods directory (built by `mmo_probe.sh`
/// from `crates/knox-ferric/java`).
const REDIRECT_JAR: &str = "knox-ferric-redirect.jar";

/// `KNOX_FERRIC_HANDOFF=1` with the jar added: the filtering hooks hand their loops a
/// `knox.ferric.Subset` view and read snapshots in one call (`handoff.rs`).
pub static HANDOFF: AtomicBool = AtomicBool::new(false);
const LOG_INFO: u32 = 2;
const TAG_INT: u8 = b'I';
const TAG_FLOAT: u8 = b'F';
const TAG_DOUBLE: u8 = b'D';
const TAG_VOID: u8 = b'V';
const TAG_BOOLEAN: u8 = b'Z';
const TAG_OBJECT: u8 = b'L';
const TAG_LONG: u8 = b'J';
/// `RawPatch.kind`: change an `int` literal (`from` to `to`) in one method (ferric `patch_int`).
const PATCH_INT: u32 = 1;
/// `zombie.popman.LoadedAreas.MAX_AREAS` in 42.22.2 (`javap -constants`).
const STOCK_MAX_AREAS: u64 = 64;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct FerricStr {
    pub ptr: *const u8,
    pub len: usize,
}

impl FerricStr {
    fn from_str(s: &str) -> Self {
        Self {
            ptr: s.as_ptr(),
            len: s.len(),
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct RawValue {
    pub tag: u8,
    pub bits: u64,
}

impl RawValue {
    const VOID: Self = Self {
        tag: TAG_VOID,
        bits: 0,
    };
}

#[repr(C)]
pub struct RawCall {
    _opaque: [u8; 0],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct CallInfo {
    pub env: *mut c_void,
    pub this: *mut c_void,
    pub class: FerricStr,
    pub method: FerricStr,
    pub descriptor: FerricStr,
    pub arg_count: u32,
    pub is_static: u8,
    pub return_tag: u8,
}

impl CallInfo {
    fn empty() -> Self {
        let none = FerricStr {
            ptr: core::ptr::null(),
            len: 0,
        };
        Self {
            env: core::ptr::null_mut(),
            this: core::ptr::null_mut(),
            class: none,
            method: none,
            descriptor: none,
            arg_count: 0,
            is_static: 0,
            return_tag: 0,
        }
    }
}

type HookCallback =
    unsafe extern "C" fn(user: *mut c_void, call: *mut RawCall, ret: *mut RawValue) -> i32;
type ShutdownCallback = unsafe extern "C" fn(user: *mut c_void);
type ObserverSlowCallback =
    unsafe extern "C" fn(user: *mut c_void, values: *const RawValue, count: u32);

#[repr(C)]
pub struct FerricApi {
    pub abi_version: u32,
    pub size: u32,
    pub log: unsafe extern "C" fn(level: u32, message: FerricStr),
    pub register: unsafe extern "C" fn(
        mod_handle: *mut c_void,
        kind: u32,
        class: FerricStr,
        method: FerricStr,
        descriptor: FerricStr,
        callback: HookCallback,
        user: *mut c_void,
    ) -> i32,
    pub call_info: unsafe extern "C" fn(call: *mut RawCall, out: *mut CallInfo) -> i32,
    pub call_get_arg:
        unsafe extern "C" fn(call: *mut RawCall, index: u32, out: *mut RawValue) -> i32,
    pub call_set_arg: unsafe extern "C" fn(call: *mut RawCall, index: u32, value: RawValue) -> i32,
    pub call_proceed: unsafe extern "C" fn(call: *mut RawCall, out: *mut RawValue) -> i32,
    pub add_class_path_jar:
        unsafe extern "C" fn(mod_handle: *mut c_void, file_name: FerricStr) -> i32,
    pub on_vm_death: unsafe extern "C" fn(
        mod_handle: *mut c_void,
        callback: ShutdownCallback,
        user: *mut c_void,
    ) -> i32,
    pub agent_allocations: unsafe extern "C" fn() -> u64,
    pub register_observer: unsafe extern "C" fn(
        mod_handle: *mut c_void,
        phase: u32,
        class: FerricStr,
        method: FerricStr,
        descriptor: FerricStr,
        signature: FerricStr,
        fast: *const c_void,
        slow: ObserverSlowCallback,
        user: *mut c_void,
    ) -> i32,
    // --- added in ABI version 4 (unused here; present so the table size matches) ---
    pub register_patch: unsafe extern "C" fn(
        mod_handle: *mut c_void,
        class: FerricStr,
        method: FerricStr,
        descriptor: FerricStr,
        patch: *const c_void,
    ) -> i32,
}

static API: AtomicPtr<FerricApi> = AtomicPtr::new(core::ptr::null_mut());
static PRE_TICKS: AtomicU64 = AtomicU64::new(0);
static POST_TICKS: AtomicU64 = AtomicU64::new(0);
static POPMAN_INIT: AtomicU64 = AtomicU64::new(0);
static POPMAN_UPDATE: AtomicU64 = AtomicU64::new(0);
static POPMAN_SKIPPED: AtomicU64 = AtomicU64::new(0);
static WORLD_SOUNDS: AtomicU64 = AtomicU64::new(0);
static AGENT_ALLOC_AT_WARMUP: AtomicU64 = AtomicU64::new(0);
static RESULTS_WRITTEN: AtomicBool = AtomicBool::new(false);
// `LoadedAreas` telemetry. Index 0: the per-player list, 1: the per-server-cell list. The server
// calls `set()` on the player list then the cell list every update (`updateLoadedAreas`), so the
// call parity names the list; `AREA_PARITY_MISMATCH` checks that against `n_loadedAreas`'s flag.
static AREA_SET_CALLS: AtomicU64 = AtomicU64::new(0);
static AREA_ADDS_IN_SET: AtomicU64 = AtomicU64::new(0);
static AREA_LAST_SET_KIND: AtomicU64 = AtomicU64::new(u64::MAX);
static AREA_OFFERED_MAX: [AtomicU64; 2] = [AtomicU64::new(0), AtomicU64::new(0)];
static AREA_OFFERED_LAST: [AtomicU64; 2] = [AtomicU64::new(0), AtomicU64::new(0)];
static AREA_OVER_CAP_SETS: [AtomicU64; 2] = [AtomicU64::new(0), AtomicU64::new(0)];
static AREA_SENT_MAX: [AtomicU64; 2] = [AtomicU64::new(0), AtomicU64::new(0)];
static AREA_SENT_CALLS: [AtomicU64; 2] = [AtomicU64::new(0), AtomicU64::new(0)];
static AREA_PARITY_MISMATCH: AtomicU64 = AtomicU64::new(0);
// Cell-list merging (`KNOX_FERRIC_MERGE_CELLS=1`).
static MERGE_CELLS: AtomicBool = AtomicBool::new(false);
static CELL_MERGE: OnceLock<Mutex<CellMergeState>> = OnceLock::new();
static CELL_MERGED_MAX: AtomicU64 = AtomicU64::new(0);
static CELL_MERGED_LAST: AtomicU64 = AtomicU64::new(0);
static CELL_MERGE_UPDATES: AtomicU64 = AtomicU64::new(0);
static CELL_MERGE_SHORT: AtomicU64 = AtomicU64::new(0);
static CELL_MERGE_REFUSED: AtomicU64 = AtomicU64::new(0);
/// Cells one update may offer before merging turns itself off (keeps the buffers fixed-size).
const CELL_OFFER_CAP: usize = 8192;
/// The cell list of the most recent update, in the order the stock code offered it (index 64 and
/// up is what `LoadedAreas.add` drops), plus what actually went through to `add`. Written to
/// `<results>.cells` so a probe can tell which players' cells the native side never heard of.
static CELL_LOG: OnceLock<Mutex<CellLog>> = OnceLock::new();
struct CellLog {
    building: Vec<Rect>,
    passed: Vec<Rect>,
    last_offered: Vec<Rect>,
    last_passed: Vec<Rect>,
    in_cells_set: bool,
}

/// The cover handed to the population manager is computed from the previous update's cells and
/// written into this update's `add` calls (the hook cannot add calls of its own): the stock list
/// reaches the native side one update late, as an exact cover. If this update makes fewer calls
/// than the cover has rectangles, the rest wait for the next update (`CELL_MERGE_SHORT`).
struct CellMergeState {
    merger: CellMerger,
    offered: Vec<Rect>,
    emit: Vec<Rect>,
    cursor: usize,
    in_cells_set: bool,
    emitting: bool,
    refused: bool,
}

/// Stock-server methods timed per tick under `KNOX_FERRIC_PROFILE=1`: (name, class, method, descriptor).
const PROFILED: [(&str, &str, &str, &str); 41] = [
    ("ingame_update", "zombie/gameStates/IngameState", "update", "()Lzombie/gameStates/GameStateMachine$StateAction;"),
    ("world_update", "zombie/iso/IsoWorld", "update", "()V"),
    ("cell_update", "zombie/iso/IsoCell", "update", "()V"),
    ("zombie_update", "zombie/characters/IsoZombie", "update", "()V"),
    ("player_update", "zombie/characters/IsoPlayer", "update", "()V"),
    ("popman_update_main", "zombie/popman/ZombiePopulationManager", "updateMain", "()V"),
    ("zombie_packer_post", "zombie/popman/NetworkZombiePacker", "postupdate", "()V"),
    ("character_in", "zombie/network/ServerMap", "characterIn", "(Lzombie/characters/IsoPlayer;)V"),
    ("player_download", "zombie/network/PlayerDownloadServer", "update", "()V"),
    ("collision_state", "zombie/MapCollisionData", "updateGameState", "()V"),
    ("vehicles_server", "zombie/vehicles/VehicleManager", "serverUpdate", "()V"),
    ("net_packets", "zombie/network/GameServer", "mainLoopDealWithNetData", "(Lzombie/network/ZomboidNetData;)V"),
    // Inside `IsoPlayer.update` (players, and animals: `IsoAnimal extends IsoPlayer` in 42).
    ("animal_update", "zombie/characters/animals/IsoAnimal", "update", "()V"),
    ("animal_instances", "zombie/popman/animal/AnimalInstanceManager", "update", "(Lzombie/characters/animals/IsoAnimal;)V"),
    ("player_remote", "zombie/characters/IsoPlayer", "updateRemotePlayer", "()Z"),
    ("player_internal2", "zombie/characters/IsoPlayer", "updateInternal2", "()Z"),
    ("player_los", "zombie/characters/IsoPlayer", "updateLOS", "()V"),
    ("player_postupdate", "zombie/characters/IsoPlayer", "postupdate", "()V"),
    ("character_update", "zombie/characters/IsoGameCharacter", "update", "()V"),
    ("body_damage", "zombie/characters/BodyDamage/BodyDamage", "Update", "()V"),
    ("moodles", "zombie/characters/Moodles/Moodles", "Update", "()V"),
    ("state_machine", "zombie/ai/StateMachine", "update", "()V"),
    ("item_updater", "zombie/characters/IsoGameCharacter", "recursiveItemUpdater", "(Lzombie/inventory/ItemContainer;)V"),
    // Inside `updateLOS`, once per object the player can see: what is left after the grid.
    ("los_spot_player", "zombie/characters/IsoPlayer", "TestZombieSpotPlayer", "(Lzombie/iso/IsoMovingObject;)V"),
    ("los_test_if_seen", "zombie/characters/IsoGameCharacter", "TestIfSeen", "(ILzombie/characters/IsoPlayer;)Z"),
    ("zombie_spotted", "zombie/characters/IsoZombie", "spotted", "(Lzombie/iso/IsoMovingObject;Z)V"),
    // Inside `IsoZombie.spotted` (wall 0b): which of its calls costs the time.
    ("spotted_new", "zombie/characters/IsoZombie", "spottedNew", "(Lzombie/iso/IsoMovingObject;Z)V"),
    ("spotted_old", "zombie/characters/IsoZombie", "spottedOld", "(Lzombie/iso/IsoMovingObject;Z)V"),
    ("zombie_path_to_char", "zombie/characters/IsoZombie", "pathToCharacter", "(Lzombie/characters/IsoGameCharacter;)V"),
    ("zombie_set_target", "zombie/characters/IsoZombie", "setTarget", "(Lzombie/iso/IsoMovingObject;)V"),
    ("line_clear_collide", "zombie/pathfind/PolygonalMap2", "lineClearCollide", "(FFFFILzombie/iso/IsoMovingObject;)Z"),
    ("zombie_vehicle_between", "zombie/characters/IsoZombie", "isVehicleBetween", "(FFF)Z"),
    ("zombie_can_spotted", "zombie/popman/NetworkZombieManager", "canSpotted", "(Lzombie/characters/IsoZombie;)Z"),
    // Inside `IsoAnimal.update`: where an animal's tick goes.
    ("animal_internal", "zombie/characters/animals/IsoAnimal", "updateInternal", "()V"),
    ("animal_los", "zombie/characters/animals/IsoAnimal", "updateLOS", "()V"),
    ("animal_behavior", "zombie/characters/animals/behavior/BaseAnimalBehavior", "update", "()V"),
    ("animal_data", "zombie/characters/animals/datas/AnimalData", "update", "()V"),
    ("animal_zone", "zombie/characters/animals/IsoAnimal", "checkZone", "()V"),
    // Inside `NetworkZombiePacker.postupdate` (wall 0e).
    ("packer_update_auth", "zombie/popman/NetworkZombiePacker", "updateAuth", "()V"),
    ("packer_send", "zombie/popman/NetworkZombiePacker", "send", "(Lzombie/core/raknet/UdpConnection;)V"),
    (
        "packer_zombie_data",
        "zombie/popman/NetworkZombiePacker",
        "getZombieData",
        "(Lzombie/core/raknet/UdpConnection;Lzombie/network/packets/character/ZombieSynchronizationPacket;)I",
    ),
];
const NPROF: usize = PROFILED.len();
static PROFILE: AtomicBool = AtomicBool::new(false);
static PROF_NS: [AtomicU64; NPROF] = [const { AtomicU64::new(0) }; NPROF];
static PROF_CALLS: [AtomicU64; NPROF] = [const { AtomicU64::new(0) }; NPROF];
/// Nesting depth per profiled method: only the outermost call is timed (recursion, and a
/// subclass's `update` calling the superclass's, are not counted twice). Shared by all threads,
/// which is right for the main-loop methods profiled here.
static PROF_DEPTH: [AtomicU64; NPROF] = [const { AtomicU64::new(0) }; NPROF];
/// `KNOX_FERRIC_COUNT_LOS=1` (with the profile): counts `IsoUtils.DistanceTo` calls made while
/// `IsoPlayer.updateLOS` runs, one per object that loop scans. Costs a hook on every
/// `DistanceTo` call in the server, so it is for counting, not timing.
static COUNT_LOS: AtomicBool = AtomicBool::new(false);
static LOS_SCANNED: AtomicU64 = AtomicU64::new(0);
/// Of those, how many returned a distance under the loop's 20-tile cut-off.
static LOS_NEAR: AtomicU64 = AtomicU64::new(0);
const LOS_RANGE: f32 = 20.0;
const LOS_SLOT: usize = 16;

static ZOMBIE_IDS_ALLOCATED: AtomicU64 = AtomicU64::new(0);
static ZOMBIE_IDS_AT_WARMUP: AtomicU64 = AtomicU64::new(0);
static ZOMBIE_ID_LAST: AtomicU64 = AtomicU64::new(0);

struct BridgeRuntime {
    sim: KnoxSim,
    /// `KNOX_FERRIC_SIM=0`: observe the stock server only (no KnoxSim step in its tick).
    run_sim: bool,
    step_ns: Vec<u64>,
    /// The stock server's world update, `ServerMap.preupdate` entry to `postupdate` exit.
    update_ns: Vec<u64>,
    /// Main-loop period, `preupdate` to `preupdate` (packet handling and sleep included).
    period_ns: Vec<u64>,
    /// Wall-clock end of each measured world update (ms since the Unix epoch), so the slowest
    /// ticks can be found in the JVM's GC and safepoint log.
    update_end_ms: Vec<u64>,
    last_pre: Option<Instant>,
    /// Per profiled method: inclusive ns and calls in each measured tick (`KNOX_FERRIC_PROFILE=1`).
    prof_ns: Vec<Vec<u64>>,
    prof_calls: Vec<Vec<u64>>,
    los_scanned: Vec<u64>,
    los_near: Vec<u64>,
    /// `KNOX_FERRIC_LOS_GRID=1`, per measured tick: filtered `updateLOS` calls, objects handed to
    /// those loops, objects in the cell at those calls, snapshot rebuilds, `getObjectList` calls
    /// passed through untouched, microseconds spent building the filtered sets.
    los_grid: [Vec<u64>; 6],
    /// `KNOX_FERRIC_VEH_FILTER=1`, per measured tick: filtered `isVehicleBetween` calls,
    /// vehicles tested, vehicles in the cell summed over those calls, microseconds in the hook.
    veh: [Vec<u64>; 4],
    /// `KNOX_FERRIC_ANIMAL_FILTER=1`, per measured tick: filtered `IsoAnimal.updateLOS` calls,
    /// objects handed to those loops, objects in the cell at those calls, snapshot rebuilds,
    /// microseconds in the hook outside the stock loop.
    animal: [Vec<u64>; 5],
    /// `KNOX_FERRIC_PACKER_FILTER=1`, per measured tick: filtered `getZombieData` calls, zombie
    /// updates handed to those loops, zombie updates in the list at those calls, snapshot rebuilds,
    /// microseconds in the hook outside the stock loop.
    packer: [Vec<u64>; 5],
    /// `KNOX_FERRIC_AUTH_FILTER=1`, per measured tick: hook runs, zombies snapshotted, zombies
    /// filtered, candidate connections handed over, zombies x connections (the stock walk),
    /// hook microseconds.
    auth: [Vec<u64>; 6],
    /// `GameServer.getPlayerCount()` after each measured world update, alongside `update_ns`
    /// (`u32::MAX`: not read), so a session's results can give the tick times with players on.
    players: Vec<u32>,
    warmup: u64,
    /// The first results are written after this many measured ticks.
    target_ticks: u64,
    /// Ticks are measured up to this many: `target_ticks`, or more with
    /// `KNOX_FERRIC_SESSION_TICKS` (a play session, written again at shutdown).
    measure_cap: u64,
    takeover: bool,
    results_path: Option<String>,
}

static RUNTIME: OnceLock<Mutex<BridgeRuntime>> = OnceLock::new();

/// Players the server itself has in the world over the measured ticks
/// (`GameServer.getPlayerCount()`, the count the stock login check compares with MaxPlayers),
/// read once a measured tick. A run whose clients left before the measured ticks (part 4 series
/// 8: the stock server at half rate outlasted the load client's lifetime) measures an empty
/// server, and these say so. `u64::MAX`: never read.
static PLAYERS_MIN: AtomicU64 = AtomicU64::new(u64::MAX);
static PLAYERS_MAX: AtomicU64 = AtomicU64::new(0);
static PLAYERS_LAST: AtomicU64 = AtomicU64::new(u64::MAX);
static PLAYERS_FAILED: AtomicBool = AtomicBool::new(false);
struct PlayerCount {
    class: jni::JObject,
    m: jni::MethodId,
}
// SAFETY: a JNI global reference and a method ID are valid on any thread; only the main loop's
// thread calls `count_players`.
unsafe impl Send for PlayerCount {}
static PLAYER_COUNT: Mutex<Option<PlayerCount>> = Mutex::new(None);

/// The count read, or `None` when it could not be.
///
/// # Safety
/// `env` must be the calling thread's `JNIEnv`, with no exception pending.
unsafe fn count_players(env: jni::Env) -> Option<u32> {
    if PLAYERS_FAILED.load(Ordering::Relaxed) {
        return None;
    }
    let mut pc = PLAYER_COUNT.lock().unwrap_or_else(|e| e.into_inner());
    unsafe {
        if pc.is_none() {
            let class = env.load_class(c"zombie.network.GameServer");
            if class.is_null() {
                PLAYERS_FAILED.store(true, Ordering::Relaxed);
                return None;
            }
            let m = env.get_static_method_id(class, c"getPlayerCount", c"()I");
            if env.take_exception() || m.is_null() {
                env.delete_global_ref(class);
                PLAYERS_FAILED.store(true, Ordering::Relaxed);
                return None;
            }
            *pc = Some(PlayerCount { class, m });
        }
        if let Some(p) = pc.as_ref() {
            let n = env.call_static_int(p.class, p.m, &[]);
            if env.take_exception() || n < 0 {
                PLAYERS_FAILED.store(true, Ordering::Relaxed);
                return None;
            }
            PLAYERS_MIN.fetch_min(n as u64, Ordering::Relaxed);
            PLAYERS_MAX.fetch_max(n as u64, Ordering::Relaxed);
            PLAYERS_LAST.store(n as u64, Ordering::Relaxed);
            return Some(n as u32);
        }
    }
    None
}

/// `server_players_*` for the results: never read shows as -1.
fn players_report() -> String {
    let v = |a: &AtomicU64| match a.load(Ordering::Relaxed) {
        u64::MAX => -1,
        x => x as i64,
    };
    let max = if PLAYERS_MIN.load(Ordering::Relaxed) == u64::MAX { -1 } else { PLAYERS_MAX.load(Ordering::Relaxed) as i64 };
    format!(
        "server_players_measured_min={}\nserver_players_measured_max={max}\nserver_players_measured_last={}\nserver_players_read_failed={}\n",
        v(&PLAYERS_MIN),
        v(&PLAYERS_LAST),
        PLAYERS_FAILED.load(Ordering::Relaxed) as u8,
    )
}

fn ferric_log(msg: &str) {
    let p = API.load(Ordering::Acquire);
    if let Some(api) = unsafe { p.as_ref() } {
        unsafe { (api.log)(LOG_INFO, FerricStr::from_str(msg)) };
    }
}

fn agent_allocs() -> u64 {
    let p = API.load(Ordering::Acquire);
    if let Some(api) = unsafe { p.as_ref() } {
        unsafe { (api.agent_allocations)() }
    } else {
        0
    }
}

fn env_u64(key: &str, default: u64) -> u64 {
    std::env::var(key)
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(default)
}

/// (KnoxSim runs, KnoxSim takes the population over from stock `libPZPopMan`): the bench
/// switches `KNOX_FERRIC_SIM` and `KNOX_FERRIC_TAKEOVER`. Each is on only when set to a non-zero
/// number, so a server started with no `KNOX_FERRIC_*` set keeps the stock population manager and
/// seeds nothing (before 2026-11-29 both defaulted to 1: no stock zombies, 250,000 hordes).
fn bench_switches(get: impl Fn(&str) -> Option<String>) -> (bool, bool) {
    let on = |k: &str| get(k).and_then(|s| s.parse::<u64>().ok()).unwrap_or(0) != 0;
    (on("KNOX_FERRIC_SIM"), on("KNOX_FERRIC_TAKEOVER"))
}

unsafe extern "C" fn on_preupdate(
    _user: *mut c_void,
    call: *mut RawCall,
    ret: *mut RawValue,
) -> i32 {
    catch_unwind(AssertUnwindSafe(|| {
        let Some(api) = (unsafe { API.load(Ordering::Acquire).as_ref() }) else {
            return HOOK_PANICKED;
        };
        let n = PRE_TICKS.fetch_add(1, Ordering::Relaxed) + 1;
        if CONN_CAP.load(Ordering::Relaxed) != 255 && !CONN_VERIFIED.load(Ordering::Relaxed) {
            let mut info = CallInfo::empty();
            if unsafe { (api.call_info)(call, &mut info) } == API_OK
                && let Some(env) = jni::Env::from_raw(info.env)
            {
                // SAFETY: this hook's own thread (the main loop), before the stock call.
                unsafe { conn_verify(env) };
            }
        }
        if chunk_cache::ON.load(Ordering::Relaxed) {
            let mut info = CallInfo::empty();
            if unsafe { (api.call_info)(call, &mut info) } == API_OK
                && let Some(env) = jni::Env::from_raw(info.env)
            {
                // SAFETY: this hook's own thread (the main loop), before the stock call.
                unsafe { chunk_cache::clear(env) };
            }
        }
        if entity_hook::needs_arm() {
            let mut info = CallInfo::empty();
            if unsafe { (api.call_info)(call, &mut info) } == API_OK
                && let Some(env) = jni::Env::from_raw(info.env)
            {
                // SAFETY: this hook's own thread (the main loop), before the stock call.
                unsafe { entity_hook::arm_once(env) };
            }
        }
        let mut run_sim = false;
        let mut first_measured = false;
        // The tick that just ended (n - 1) was a measured one.
        let mut prev_measured = false;
        if let Some(rt_lock) = RUNTIME.get() {
            let mut rt = rt_lock.lock().unwrap_or_else(|e| e.into_inner());
            run_sim = rt.run_sim;
            prev_measured = n >= rt.warmup + 2 && n - 1 <= rt.warmup + rt.measure_cap;
            if n == rt.warmup + 1 {
                first_measured = true;
                AGENT_ALLOC_AT_WARMUP.store(agent_allocs(), Ordering::Relaxed);
                ZOMBIE_IDS_AT_WARMUP.store(ZOMBIE_IDS_ALLOCATED.load(Ordering::Relaxed), Ordering::Relaxed);
            }
            let t0 = Instant::now();
            if let Some(prev) = rt.last_pre {
                let period = t0.duration_since(prev).as_nanos() as u64;
                LAST_PERIOD_US.store(period / 1000, Ordering::Relaxed);
                if n > rt.warmup && rt.period_ns.len() < rt.measure_cap as usize {
                    rt.period_ns.push(period);
                }
            }
            rt.last_pre = Some(t0);
        }
        if entity_hook::timed() {
            let mut info = CallInfo::empty();
            if unsafe { (api.call_info)(call, &mut info) } == API_OK
                && let Some(env) = jni::Env::from_raw(info.env)
            {
                // SAFETY: this hook's own thread (the main loop), before the stock call.
                unsafe { entity_hook::tick(env, prev_measured) };
            }
        }
        if first_measured && tick_gate::needs_mark() {
            let mut info = CallInfo::empty();
            if unsafe { (api.call_info)(call, &mut info) } == API_OK
                && let Some(env) = jni::Env::from_raw(info.env)
            {
                // SAFETY: this hook's own thread, before the stock call.
                unsafe { tick_gate::mark_once(env) };
            }
        }
        if run_sim && let Some(rt_lock) = RUNTIME.get() {
            let mut rt = rt_lock.lock().unwrap_or_else(|e| e.into_inner());
            // One KnoxSim tick per server tick, driven by synthetic players (not the game's players).
            let t0 = Instant::now();
            let np = rt.sim.core().players.n.min(64);
            for p in 0..np {
                let pid = rt.sim.core().players.id[p];
                let seq = (n as u32) * 8 + 1;
                let _ = rt.sim.submit_input(PlayerInput {
                    player_id: pid,
                    seq,
                    move_x: if (n / 30) % 2 == 0 { 0.7 } else { -0.7 },
                    move_y: 0.3,
                    aim_rad: 0.5,
                    aim_pitch: 0.0,
                    actions: 0,
                    door_north: false,
                });
            }
            let _ = rt.sim.step();
            let elapsed = t0.elapsed().as_nanos() as u64;
            if n > rt.warmup && rt.step_ns.len() < rt.measure_cap as usize {
                rt.step_ns.push(elapsed);
            }
        }
        let mut out = RawValue::VOID;
        let code = unsafe { (api.call_proceed)(call, &mut out) };
        if code == API_OK {
            if !ret.is_null() {
                unsafe { *ret = out };
            }
            HOOK_OK
        } else {
            HOOK_THROWN
        }
    }))
    .unwrap_or(HOOK_PANICKED)
}

/// `KNOX_FERRIC_SESSION_TICKS` was set: write the results again at shutdown.
static SESSION: AtomicBool = AtomicBool::new(false);
static EXIT_WRITTEN: AtomicBool = AtomicBool::new(false);

/// The stock shutdown hook, `GameServer$1.run` (the thread `System.exit` starts after `quit`, or
/// on SIGTERM; the main loop has ended). Before it saves the world, the results are written again
/// to `<results>.exit`, over the whole session, with the Java fixes' counters as they are now.
unsafe extern "C" fn on_shutdown(_user: *mut c_void, call: *mut RawCall, ret: *mut RawValue) -> i32 {
    catch_unwind(AssertUnwindSafe(|| {
        let Some(api) = (unsafe { API.load(Ordering::Acquire).as_ref() }) else {
            return HOOK_PANICKED;
        };
        if SESSION.load(Ordering::Relaxed) && !EXIT_WRITTEN.swap(true, Ordering::Relaxed) {
            let mut info = CallInfo::empty();
            if unsafe { (api.call_info)(call, &mut info) } == API_OK
                && let Some(env) = jni::Env::from_raw(info.env)
            {
                // SAFETY: this hook's own thread, before the stock call. The main loop has
                // ended (it is in `System.exit`, which started this thread).
                unsafe {
                    if los_hook::REDIRECT.load(Ordering::Relaxed) {
                        los_hook::sample_redirect(env);
                    }
                    entity_hook::read_stats(env);
                    tick_gate::read_stats(env);
                    header_pool::read_stats(env);
                    admission::read_stats(env);
                    chunk_cache::read_stats(env);
                    fast_save::read_stats(env);
                    parallel_packer::read_stats(env);
                    fast_zombie_ingest::read_stats(env);
                    scan_fixes::read_stats(env);
                    save_wake::read_stats(env);
                    door_slot::read_stats(env);
                }
            }
            if let Some(rt_lock) = RUNTIME.get() {
                let mut rt = rt_lock.lock().unwrap_or_else(|e| e.into_inner());
                write_bridge_results(&mut rt, true);
            }
        }
        live_telemetry::shutdown();
        world_horde::shutdown();
        let mut out = RawValue::VOID;
        let code = unsafe { (api.call_proceed)(call, &mut out) };
        if code == API_OK {
            if !ret.is_null() {
                unsafe { *ret = out };
            }
            HOOK_OK
        } else {
            HOOK_THROWN
        }
    }))
    .unwrap_or(HOOK_PANICKED)
}

static LAST_PERIOD_US: AtomicU64 = AtomicU64::new(0);

unsafe extern "C" fn on_postupdate(
    _user: *mut c_void,
    call: *mut RawCall,
    ret: *mut RawValue,
) -> i32 {
    catch_unwind(AssertUnwindSafe(|| {
        let Some(api) = (unsafe { API.load(Ordering::Acquire).as_ref() }) else {
            return HOOK_PANICKED;
        };
        let mut out = RawValue::VOID;
        let code = unsafe { (api.call_proceed)(call, &mut out) };
        let n = POST_TICKS.fetch_add(1, Ordering::Relaxed) + 1;
        let mut live_upd_us = 0u64;
        if let Some(rt_lock) = RUNTIME.get() {
            let mut rt = rt_lock.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(pre) = rt.last_pre {
                let elapsed_ns = pre.elapsed().as_nanos() as u64;
                live_upd_us = elapsed_ns / 1000;
                if n > rt.warmup && rt.update_ns.len() < rt.measure_cap as usize {
                    rt.update_ns.push(elapsed_ns);
                    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
                    rt.update_end_ms.push(now.map_or(0, |d| d.as_millis() as u64));
                    // After the update was timed, so the read is not inside the measured span.
                    let mut info = CallInfo::empty();
                    let mut players = None;
                    if unsafe { (api.call_info)(call, &mut info) } == API_OK
                        && let Some(env) = jni::Env::from_raw(info.env)
                    {
                        // SAFETY: this hook's own thread, after the stock call returned.
                        players = unsafe { count_players(env) };
                    }
                    rt.players.push(players.unwrap_or(u32::MAX));
                }
            }
            if los_hook::GRID_ON.load(Ordering::Relaxed) || !rt.los_grid[0].is_empty() {
                let measuring = n > rt.warmup && rt.los_grid[0].len() < rt.measure_cap as usize;
                let sums = [
                    los_hook::CALLS.swap(0, Ordering::Relaxed),
                    los_hook::KEPT.swap(0, Ordering::Relaxed),
                    los_hook::TOTAL.swap(0, Ordering::Relaxed),
                    los_hook::REBUILDS.swap(0, Ordering::Relaxed),
                    los_hook::PASSTHROUGH.swap(0, Ordering::Relaxed),
                    los_hook::BUILD_NS.swap(0, Ordering::Relaxed) / 1000,
                ];
                if measuring {
                    for (v, s) in rt.los_grid.iter_mut().zip(sums) {
                        v.push(s);
                    }
                }
            }
            if vehicle_hook::ON.load(Ordering::Relaxed) || !rt.veh[0].is_empty() {
                let measuring = n > rt.warmup && rt.veh[0].len() < rt.measure_cap as usize;
                let sums = [
                    vehicle_hook::CALLS.swap(0, Ordering::Relaxed),
                    vehicle_hook::CANDIDATES.swap(0, Ordering::Relaxed),
                    vehicle_hook::VEHICLES.swap(0, Ordering::Relaxed),
                    vehicle_hook::HOOK_NS.swap(0, Ordering::Relaxed) / 1000,
                ];
                if measuring {
                    for (v, s) in rt.veh.iter_mut().zip(sums) {
                        v.push(s);
                    }
                }
            }
            if chunk_measure::ON.load(Ordering::Relaxed) {
                chunk_measure::end_tick(n > rt.warmup, rt.measure_cap as usize);
            }
            if animal_hook::ON.load(Ordering::Relaxed) || !rt.animal[0].is_empty() {
                let measuring = n > rt.warmup && rt.animal[0].len() < rt.measure_cap as usize;
                let sums = [
                    animal_hook::CALLS.swap(0, Ordering::Relaxed),
                    animal_hook::KEPT.swap(0, Ordering::Relaxed),
                    animal_hook::TOTAL.swap(0, Ordering::Relaxed),
                    animal_hook::REBUILDS.swap(0, Ordering::Relaxed),
                    animal_hook::HOOK_NS.swap(0, Ordering::Relaxed) / 1000,
                ];
                if measuring {
                    for (v, s) in rt.animal.iter_mut().zip(sums) {
                        v.push(s);
                    }
                }
            }
            if packer_hook::ON.load(Ordering::Relaxed) || !rt.packer[0].is_empty() {
                let measuring = n > rt.warmup && rt.packer[0].len() < rt.measure_cap as usize;
                let sums = [
                    packer_hook::CALLS.swap(0, Ordering::Relaxed),
                    packer_hook::KEPT.swap(0, Ordering::Relaxed),
                    packer_hook::TOTAL.swap(0, Ordering::Relaxed),
                    packer_hook::REBUILDS.swap(0, Ordering::Relaxed),
                    packer_hook::HOOK_NS.swap(0, Ordering::Relaxed) / 1000,
                ];
                if measuring {
                    for (v, s) in rt.packer.iter_mut().zip(sums) {
                        v.push(s);
                    }
                }
            }
            if auth_hook::ON.load(Ordering::Relaxed) || !rt.auth[0].is_empty() {
                let measuring = n > rt.warmup && rt.auth[0].len() < rt.measure_cap as usize;
                let sums = [
                    auth_hook::CALLS.swap(0, Ordering::Relaxed),
                    auth_hook::ZOMBIES.swap(0, Ordering::Relaxed),
                    auth_hook::FILTERED.swap(0, Ordering::Relaxed),
                    auth_hook::CAND.swap(0, Ordering::Relaxed),
                    auth_hook::STOCK_CONNS.swap(0, Ordering::Relaxed),
                    auth_hook::HOOK_NS.swap(0, Ordering::Relaxed) / 1000,
                ];
                if measuring {
                    for (v, s) in rt.auth.iter_mut().zip(sums) {
                        v.push(s);
                    }
                }
            }
            if PROFILE.load(Ordering::Relaxed) {
                let measuring = n > rt.warmup && rt.prof_ns[0].len() < rt.measure_cap as usize;
                let scanned = LOS_SCANNED.swap(0, Ordering::Relaxed);
                let near = LOS_NEAR.swap(0, Ordering::Relaxed);
                if measuring && COUNT_LOS.load(Ordering::Relaxed) {
                    rt.los_scanned.push(scanned);
                    rt.los_near.push(near);
                }
                for k in 0..NPROF {
                    let ns = PROF_NS[k].swap(0, Ordering::Relaxed);
                    let calls = PROF_CALLS[k].swap(0, Ordering::Relaxed);
                    if measuring {
                        rt.prof_ns[k].push(ns);
                        rt.prof_calls[k].push(calls);
                    }
                }
            }
            if n >= rt.warmup + rt.target_ticks && !RESULTS_WRITTEN.swap(true, Ordering::Relaxed) {
                if los_hook::REDIRECT.load(Ordering::Relaxed)
                    || entity_hook::MODE.load(Ordering::Relaxed) != 0
                    || tick_gate::GATE.load(Ordering::Relaxed)
                    || header_pool::INSTALLED.load(Ordering::Relaxed)
                    || admission::INSTALLED.load(Ordering::Relaxed)
                    || chunk_cache::INSTALLED.load(Ordering::Relaxed)
                    || fast_save::INSTALLED.load(Ordering::Relaxed)
                    || parallel_packer::INSTALLED.load(Ordering::Relaxed)
                    || fast_zombie_ingest::INSTALLED.load(Ordering::Relaxed)
                    || scan_fixes::INSTALLED.load(Ordering::Relaxed)
                    || save_wake::ON.load(Ordering::Relaxed)
                    || door_slot::ON.load(Ordering::Relaxed)
                {
                    let mut info = CallInfo::empty();
                    if unsafe { (api.call_info)(call, &mut info) } == API_OK
                        && let Some(env) = jni::Env::from_raw(info.env)
                    {
                        // SAFETY: this hook's own thread, after the stock call returned.
                        unsafe {
                            if los_hook::REDIRECT.load(Ordering::Relaxed) {
                                los_hook::sample_redirect(env);
                            }
                            entity_hook::read_stats(env);
                            tick_gate::read_stats(env);
                            header_pool::read_stats(env);
                            admission::read_stats(env);
                            chunk_cache::read_stats(env);
                            fast_save::read_stats(env);
                            parallel_packer::read_stats(env);
                            fast_zombie_ingest::read_stats(env);
                            scan_fixes::read_stats(env);
                            save_wake::read_stats(env);
                            door_slot::read_stats(env);
                        }
                    }
                }
                write_bridge_results(&mut rt, false);
            }
        }
        if live_telemetry::ON.load(Ordering::Relaxed) {
            let mut info = CallInfo::empty();
            let env = if unsafe { (api.call_info)(call, &mut info) } == API_OK {
                jni::Env::from_raw(info.env)
            } else {
                None
            };
            // SAFETY: this hook's own thread, after the stock call returned.
            unsafe { live_telemetry::record_tick(live_upd_us, LAST_PERIOD_US.load(Ordering::Relaxed), env) };
            if world_horde::ON.load(Ordering::Relaxed)
                && let Some(env) = env
            {
                // SAFETY: this hook's own thread, after the stock call returned.
                unsafe { world_horde::drain_materialize(env, live_upd_us) };
            }
        } else if world_horde::ON.load(Ordering::Relaxed) {
            let mut info = CallInfo::empty();
            if unsafe { (api.call_info)(call, &mut info) } == API_OK
                && let Some(env) = jni::Env::from_raw(info.env)
            {
                // SAFETY: this hook's own thread, after the stock call returned.
                unsafe { world_horde::drain_materialize(env, live_upd_us) };
            }
        }
        if chunk_cache::ON.load(Ordering::Relaxed) {
            let mut info = CallInfo::empty();
            if unsafe { (api.call_info)(call, &mut info) } == API_OK
                && let Some(env) = jni::Env::from_raw(info.env)
            {
                // SAFETY: this hook's own thread, after the stock call returned.
                unsafe { chunk_cache::clear(env) };
            }
        }
        // B2: Knox's own zombies, after the world update was timed (their cost is in the period).
        if code == API_OK {
            let mut kz = KNOX_ZOMBIES.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(k) = kz.as_mut() {
                let mut info = CallInfo::empty();
                if unsafe { (api.call_info)(call, &mut info) } == API_OK
                    && let Some(env) = jni::Env::from_raw(info.env)
                {
                    // SAFETY: this hook's own thread (the main loop), after the stock call returned.
                    unsafe {
                        if k.reader.is_none() && !k.reader_failed {
                            k.reader = knox_zombies::PlayerReader::resolve(env);
                            k.reader_failed = k.reader.is_none();
                            if k.reader_failed {
                                ferric_log("knox-ferric: knox zombies: GameServer.Players not readable; no Knox zombies");
                            }
                        }
                        if let Some(r) = k.reader.as_ref() {
                            r.read(env, &mut k.players);
                        }
                    }
                    if !k.reader_failed {
                        let players = std::mem::take(&mut k.players);
                        k.zombies.tick(&players);
                        k.players = players;
                    }
                    // What Knox's zombies broke this tick, broken in the game too, so every client
                    // sees the window smash or the door go (and its own zombies use the gap).
                    let breaches = k.zombies.take_breaches();
                    if !breaches.is_empty() && k.zombies.breach_sync && k.edges.is_none() && !k.edges_failed {
                        // SAFETY: as above.
                        k.edges = unsafe { edge_probe::EdgeIds::resolve(env) };
                        k.edges_failed = k.edges.is_none();
                        if k.edges_failed {
                            ferric_log("knox-ferric: knox zombies: door/window members not found; breaches stay Knox-only");
                        }
                    }
                    for b in breaches {
                        let what = if b.door { "door" } else { "window" };
                        let side = if b.north { 'N' } else { 'W' };
                        // Before, what was done, and the game's own edge after (it must now pass).
                        let (got, before, after) = match k.edges.as_ref() {
                            Some(e) if k.zombies.breach_sync => {
                                // SAFETY: as above.
                                let (got, before) = unsafe { e.break_edge(env, b.x, b.y, b.z as i32, b.north) };
                                (Some(got), before, unsafe { e.look(env, b.x, b.y, b.z as i32, b.north) })
                            }
                            _ => (None, None, None),
                        };
                        let i = got.map_or(knox_zombies::BROKE_NAMES.len() - 1, knox_zombies::broke_index);
                        k.zombies.broke[i] += 1;
                        if after.is_some_and(edge_probe::EdgeObj::passable) {
                            k.zombies.after_passable += 1;
                        }
                        let label = |o: Option<edge_probe::EdgeObj>| o.map_or("unread -", edge_probe::EdgeObj::label).replace(' ', "_");
                        ferric_log(&format!(
                            "knox-ferric: knox zombies: breach {what} {side} at {},{},{} unix_ms {}: {} (game before {}, after {})",
                            b.x,
                            b.y,
                            b.z,
                            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis()),
                            knox_zombies::BROKE_NAMES[i],
                            label(before),
                            label(after),
                        ));
                    }
                }
            }
        }
        if code == API_OK {
            if !ret.is_null() {
                unsafe { *ret = out };
            }
            HOOK_OK
        } else {
            HOOK_THROWN
        }
    }))
    .unwrap_or(HOOK_PANICKED)
}

/// knox-frontdoor's C2 ask (`player_db.rs`): the stock read, then `conn.commit()` on the same
/// `ServerPlayerDB`, so the open read transaction does not keep `players.db` locked.
unsafe fn playerdb_hook(call: *mut RawCall, ret: *mut RawValue, site: usize) -> i32 {
    catch_unwind(AssertUnwindSafe(|| {
        let Some(api) = (unsafe { API.load(Ordering::Acquire).as_ref() }) else {
            return HOOK_PANICKED;
        };
        let mut out = RawValue::VOID;
        let code = unsafe { (api.call_proceed)(call, &mut out) };
        if code != API_OK {
            // The stock method threw: its exception goes on, nothing is committed.
            player_db::SKIPPED[site].fetch_add(1, Ordering::Relaxed);
            return HOOK_THROWN;
        }
        let mut info = CallInfo::empty();
        if unsafe { (api.call_info)(call, &mut info) } == API_OK
            && let Some(env) = jni::Env::from_raw(info.env)
        {
            // SAFETY: this hook's own thread, after the stock call returned with no exception;
            // `this` is the `ServerPlayerDB` it ran on.
            let ok = unsafe { player_db::commit(env, info.this, site) };
            let n = if ok { &player_db::COMMITTED[site] } else { &player_db::FAILED[site] };
            if n.load(Ordering::Relaxed) == 1 {
                ferric_log(&format!(
                    "knox-ferric: players.db: {} commit after {}",
                    if ok { "first" } else { "FAILED" },
                    player_db::HOOKS[site].1
                ));
            }
        } else {
            player_db::FAILED[site].fetch_add(1, Ordering::Relaxed);
        }
        if !ret.is_null() {
            unsafe { *ret = out };
        }
        HOOK_OK
    }))
    .unwrap_or(HOOK_PANICKED)
}

unsafe extern "C" fn on_playerdb_create(_user: *mut c_void, call: *mut RawCall, ret: *mut RawValue) -> i32 {
    unsafe { playerdb_hook(call, ret, 0) }
}

unsafe extern "C" fn on_playerdb_load(_user: *mut c_void, call: *mut RawCall, ret: *mut RawValue) -> i32 {
    unsafe { playerdb_hook(call, ret, 1) }
}

unsafe extern "C" fn on_playerdb_save(_user: *mut c_void, call: *mut RawCall, ret: *mut RawValue) -> i32 {
    unsafe { playerdb_hook(call, ret, 2) }
}

unsafe extern "C" fn on_playerdb_steamid(_user: *mut c_void, call: *mut RawCall, ret: *mut RawValue) -> i32 {
    unsafe { playerdb_hook(call, ret, 3) }
}

/// B2 (`KNOX_FERRIC_KNOX_ZOMBIES=N`): Knox's zombies, their player reader and its scratch list.
struct KnoxZombieState {
    zombies: knox_zombies::KnoxZombies,
    reader: Option<knox_zombies::PlayerReader>,
    reader_failed: bool,
    players: Vec<(u32, f32, f32, i8)>,
    edges: Option<edge_probe::EdgeIds>,
    edges_failed: bool,
}
static KNOX_ZOMBIES: Mutex<Option<KnoxZombieState>> = Mutex::new(None);

fn knox_zombies_report() -> String {
    let mut kz = KNOX_ZOMBIES.lock().unwrap_or_else(|e| e.into_inner());
    match kz.as_mut() {
        Some(k) => {
            k.zombies.flush();
            k.zombies.report()
                + &format!("knox_zombies_reader_failed={}\nknox_zombies_edges_failed={}\n", k.reader_failed as u8, k.edges_failed as u8)
        }
        None => "knox_zombies_on=0\n".to_string(),
    }
}

unsafe extern "C" fn on_popman_init(
    _user: *mut c_void,
    call: *mut RawCall,
    ret: *mut RawValue,
) -> i32 {
    catch_unwind(AssertUnwindSafe(|| {
        let Some(api) = (unsafe { API.load(Ordering::Acquire).as_ref() }) else {
            return HOOK_PANICKED;
        };
        POPMAN_INIT.fetch_add(1, Ordering::Relaxed);
        let mut out = RawValue::VOID;
        let code = unsafe { (api.call_proceed)(call, &mut out) };
        if code == API_OK {
            if !ret.is_null() {
                unsafe { *ret = out };
            }
            HOOK_OK
        } else {
            HOOK_THROWN
        }
    }))
    .unwrap_or(HOOK_PANICKED)
}

unsafe extern "C" fn on_popman_update(
    _user: *mut c_void,
    call: *mut RawCall,
    ret: *mut RawValue,
) -> i32 {
    catch_unwind(AssertUnwindSafe(|| {
        let Some(api) = (unsafe { API.load(Ordering::Acquire).as_ref() }) else {
            return HOOK_PANICKED;
        };
        POPMAN_UPDATE.fetch_add(1, Ordering::Relaxed);
        let mut arg0 = RawValue::VOID;
        let mut arg1 = RawValue::VOID;
        let _ = unsafe { (api.call_get_arg)(call, 0, &mut arg0) };
        let _ = unsafe { (api.call_get_arg)(call, 1, &mut arg1) };
        let _sane = arg0.tag == TAG_FLOAT && arg1.tag == TAG_DOUBLE;

        let takeover = RUNTIME
            .get()
            .is_some_and(|m| m.lock().unwrap_or_else(|e| e.into_inner()).takeover);
        if takeover {
            // Suppress vanilla libPZPopMan completely: KnoxSim owns the population!
            POPMAN_SKIPPED.fetch_add(1, Ordering::Relaxed);
            if !ret.is_null() {
                unsafe { *ret = RawValue::VOID };
            }
            return HOOK_OK;
        }
        let mut out = RawValue::VOID;
        let code = unsafe { (api.call_proceed)(call, &mut out) };
        if code == API_OK {
            if !ret.is_null() {
                unsafe { *ret = out };
            }
            HOOK_OK
        } else {
            HOOK_THROWN
        }
    }))
    .unwrap_or(HOOK_PANICKED)
}

unsafe extern "C" fn on_popman_sound(
    _user: *mut c_void,
    call: *mut RawCall,
    ret: *mut RawValue,
) -> i32 {
    catch_unwind(AssertUnwindSafe(|| {
        let Some(api) = (unsafe { API.load(Ordering::Acquire).as_ref() }) else {
            return HOOK_PANICKED;
        };
        WORLD_SOUNDS.fetch_add(1, Ordering::Relaxed);
        let mut x = RawValue::VOID;
        let mut y = RawValue::VOID;
        let mut rad = RawValue::VOID;
        if unsafe { (api.call_get_arg)(call, 0, &mut x) } == API_OK
            && unsafe { (api.call_get_arg)(call, 1, &mut y) } == API_OK
            && unsafe { (api.call_get_arg)(call, 2, &mut rad) } == API_OK
            && x.tag == TAG_INT
            && y.tag == TAG_INT
            && rad.tag == TAG_INT
        {
            let sx = x.bits as i32;
            let sy = y.bits as i32;
            let sr = (rad.bits as i32).max(1);
            live_telemetry::record_sound(sx, sy, sr);
            world_horde::hear_sound(sx, sy, sr);
            if let Some(rt_lock) = RUNTIME.get() {
                let mut rt = rt_lock.lock().unwrap_or_else(|e| e.into_inner());
                let _ = rt.sim.emit_sound(SoundEvent {
                    x: sx as f32,
                    y: sy as f32,
                    z: 0,
                    radius: sr as f32,
                    source_player: 0,
                });
            }
        }
        let takeover = RUNTIME
            .get()
            .is_some_and(|m| m.lock().unwrap_or_else(|e| e.into_inner()).takeover);
        if takeover {
            if !ret.is_null() {
                unsafe { *ret = RawValue::VOID };
            }
            return HOOK_OK;
        }
        let mut out = RawValue::VOID;
        let code = unsafe { (api.call_proceed)(call, &mut out) };
        if code == API_OK {
            if !ret.is_null() {
                unsafe { *ret = out };
            }
            HOOK_OK
        } else {
            HOOK_THROWN
        }
    }))
    .unwrap_or(HOOK_PANICKED)
}

/// Hands the call on unchanged and copies the return value out.
fn proceed(api: &FerricApi, call: *mut RawCall, ret: *mut RawValue) -> i32 {
    let mut out = RawValue::VOID;
    let code = unsafe { (api.call_proceed)(call, &mut out) };
    if code == API_OK {
        if !ret.is_null() {
            unsafe { *ret = out };
        }
        HOOK_OK
    } else {
        HOOK_THROWN
    }
}

unsafe extern "C" fn on_areas_set(_user: *mut c_void, call: *mut RawCall, ret: *mut RawValue) -> i32 {
    catch_unwind(AssertUnwindSafe(|| {
        let Some(api) = (unsafe { API.load(Ordering::Acquire).as_ref() }) else {
            return HOOK_PANICKED;
        };
        let kind = (AREA_SET_CALLS.fetch_add(1, Ordering::Relaxed) % 2) as usize;
        AREA_ADDS_IN_SET.store(0, Ordering::Relaxed);
        let log = if kind == 1 { CELL_LOG.get() } else { None };
        if let Some(l) = log {
            let mut l = l.lock().unwrap_or_else(|e| e.into_inner());
            l.building.clear();
            l.passed.clear();
            l.in_cells_set = true;
        }
        let merge = if kind == 1 && MERGE_CELLS.load(Ordering::Relaxed) { CELL_MERGE.get() } else { None };
        if let Some(m) = merge {
            let mut st = m.lock().unwrap_or_else(|e| e.into_inner());
            st.offered.clear();
            st.cursor = 0;
            st.in_cells_set = true;
            st.emitting = !st.refused && !st.emit.is_empty();
        }
        let code = proceed(api, call, ret);
        if let Some(l) = log {
            let mut guard = l.lock().unwrap_or_else(|e| e.into_inner());
            let l = &mut *guard;
            l.in_cells_set = false;
            l.last_offered.clear();
            l.last_offered.extend_from_slice(&l.building);
            l.last_passed.clear();
            l.last_passed.extend_from_slice(&l.passed);
        }
        if let Some(m) = merge {
            let mut guard = m.lock().unwrap_or_else(|e| e.into_inner());
            let st = &mut *guard;
            st.in_cells_set = false;
            if st.emitting {
                CELL_MERGE_UPDATES.fetch_add(1, Ordering::Relaxed);
                if st.cursor < st.emit.len() {
                    CELL_MERGE_SHORT.fetch_add(1, Ordering::Relaxed);
                }
            }
            st.emitting = false;
            if !st.refused {
                match st.merger.merge(&st.offered) {
                    Some(cover) => {
                        st.emit.clear();
                        st.emit.extend_from_slice(cover);
                        CELL_MERGED_MAX.fetch_max(cover.len() as u64, Ordering::Relaxed);
                        CELL_MERGED_LAST.store(cover.len() as u64, Ordering::Relaxed);
                    }
                    None => st.refused = true,
                }
            }
            if st.refused {
                st.emit.clear();
                CELL_MERGE_REFUSED.store(1, Ordering::Relaxed);
            }
        }
        let offered = AREA_ADDS_IN_SET.load(Ordering::Relaxed);
        AREA_OFFERED_MAX[kind].fetch_max(offered, Ordering::Relaxed);
        AREA_OFFERED_LAST[kind].store(offered, Ordering::Relaxed);
        if offered > STOCK_MAX_AREAS {
            AREA_OVER_CAP_SETS[kind].fetch_add(1, Ordering::Relaxed);
        }
        AREA_LAST_SET_KIND.store(kind as u64, Ordering::Relaxed);
        code
    }))
    .unwrap_or(HOOK_PANICKED)
}

/// `KNOX_FERRIC_TICK_HZ` (wall 5, default 10 = stock). The loop's period is not
/// `setLockFPS(10)`: with only this hook, the 20 Hz runs (part 4, series 3) kept a 100 ms period.
/// It is `new UpdateLimit(100L)` in `GameServer.main`, which `tick_gate.rs` changes. The hook on
/// `setLockFPS` stays: `GameServer.main` seeds its FPS estimate (and so the first ticks'
/// `GameTime.fpsMultiplier`) from `getLockFPS()`, and 29 classes read `getLockFPS` (not audited
/// one by one). It replaces an argument of 10 with the asked rate; other values pass unchanged.
/// It also arms `TickGate` (`tick_gate::arm_once`).
static TICK_HZ: AtomicU64 = AtomicU64::new(10);
static TICK_SET_SEEN: AtomicU64 = AtomicU64::new(0);
static TICK_SET_CHANGED: AtomicU64 = AtomicU64::new(0);
static TICK_SET_LAST_ARG: AtomicU64 = AtomicU64::new(u64::MAX);

/// `KNOX_FERRIC_CONN_CAP` (wall 3, default 255 = stock): connections the server takes
/// (`conn_slots.rs`). 0 slots table until the hooks are registered.
static CONN_CAP: AtomicU64 = AtomicU64::new(255);
static CONN_SLOTS: Mutex<Option<conn_slots::Slots>> = Mutex::new(None);
static CONN_ADDED: AtomicU64 = AtomicU64::new(0);
static CONN_REMOVED: AtomicU64 = AtomicU64::new(0);
/// Connections whose slot differs from the native one-byte index.
static CONN_REMAPPED: AtomicU64 = AtomicU64::new(0);
/// A new connection found the table full (it keeps the native index).
static CONN_REFUSED: AtomicU64 = AtomicU64::new(0);
static CONN_MAX_IN_USE: AtomicU64 = AtomicU64::new(0);
static CONN_MAX_NATIVE: AtomicU64 = AtomicU64::new(0);
static CONN_MAX_SLOT: AtomicU64 = AtomicU64::new(0);
static CONN_VERIFIED: AtomicBool = AtomicBool::new(false);
/// What the first tick read: `SlotToConnection.length`, `connectionArray.length`,
/// `maxConnections`, `vehicleNetworkSound.server.Manager.connections.length`, and
/// `ServerOptions.getMaxPlayers()` (reported only; it limits logins, not slots).
static CONN_SEEN: [AtomicU64; 5] = [AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0)];

/// Reads the sizes the literals set and lets the slot table grow to the smallest of them and
/// the cap (once, on the main thread at the first tick).
///
/// # Safety
/// `env` must be the calling thread's `JNIEnv`, with no exception pending.
unsafe fn conn_verify(env: jni::Env) {
    if CONN_VERIFIED.swap(true, Ordering::Relaxed) {
        return;
    }
    unsafe {
        let gs = env.load_class(c"zombie.network.GameServer");
        let ue = env.load_class(c"zombie.core.raknet.UdpEngine");
        let mut seen = [0i64; 5];
        if !gs.is_null() && !ue.is_null() {
            let f_slots = env.get_static_field_id(gs, c"SlotToConnection", c"[Lzombie/core/raknet/UdpConnection;");
            let f_engine = env.get_static_field_id(gs, c"udpEngine", c"Lzombie/core/raknet/UdpEngine;");
            let f_arr = env.get_field_id(ue, c"connectionArray", c"[Lzombie/core/raknet/UdpConnection;");
            let f_max = env.get_field_id(ue, c"maxConnections", c"I");
            if !env.take_exception() && !f_slots.is_null() && !f_engine.is_null() && !f_arr.is_null() && !f_max.is_null() {
                let slots = env.get_static_object_field(gs, f_slots);
                if !slots.is_null() {
                    seen[0] = env.array_length(slots) as i64;
                    env.delete_local_ref(slots);
                }
                let engine = env.get_static_object_field(gs, f_engine);
                if !engine.is_null() {
                    let arr = env.get_object_field(engine, f_arr);
                    if !arr.is_null() {
                        seen[1] = env.array_length(arr) as i64;
                        env.delete_local_ref(arr);
                    }
                    seen[2] = env.get_int_field(engine, f_max) as i64;
                    env.delete_local_ref(engine);
                }
            }
            env.take_exception();
        }
        // The vehicle sound manager's per-connection array (`Manager.getInstance()` makes it if
        // the game has not yet: the constructor only allocates).
        let vm = env.load_class(c"zombie.vehicleNetworkSound.server.Manager");
        if !vm.is_null() {
            let get = env.get_static_method_id(vm, c"getInstance", c"()Lzombie/vehicleNetworkSound/server/Manager;");
            let f_conns = env.get_field_id(vm, c"connections", c"[Lzombie/vehicleNetworkSound/server/Connection;");
            if !env.take_exception() && !get.is_null() && !f_conns.is_null() {
                let m = env.call_static_object(vm, get, &[]);
                if !env.take_exception() && !m.is_null() {
                    let arr = env.get_object_field(m, f_conns);
                    if !env.take_exception() && !arr.is_null() {
                        seen[3] = env.array_length(arr) as i64;
                        env.delete_local_ref(arr);
                    }
                    env.delete_local_ref(m);
                }
            }
            env.take_exception();
            env.delete_global_ref(vm);
        }
        let so = env.load_class(c"zombie.network.ServerOptions");
        if !so.is_null() {
            let get = env.get_static_method_id(so, c"getInstance", c"()Lzombie/network/ServerOptions;");
            let max = env.get_method_id(so, c"getMaxPlayers", c"()I");
            if !env.take_exception() && !get.is_null() && !max.is_null() {
                let o = env.call_static_object(so, get, &[]);
                if !env.take_exception() && !o.is_null() {
                    let v = env.call_int(o, max, &[]);
                    if !env.take_exception() {
                        seen[4] = v as i64;
                    }
                    env.delete_local_ref(o);
                }
            }
            env.take_exception();
            env.delete_global_ref(so);
        }
        for (k, v) in seen.iter().enumerate() {
            CONN_SEEN[k].store((*v).max(0) as u64, Ordering::Relaxed);
        }
        if !gs.is_null() {
            env.delete_global_ref(gs);
        }
        if !ue.is_null() {
            env.delete_global_ref(ue);
        }
        let cap = CONN_CAP.load(Ordering::Relaxed) as i64;
        // Slots index all four arrays (`maxConnections` bounds `getFreeSlot`), so the table grows
        // only to the smallest; a refused literal leaves that array stock-sized, and the table
        // stays within it.
        let allowed = cap.min(seen[0]).min(seen[1]).min(seen[2]).min(seen[3]).max(0) as usize;
        if let Some(s) = CONN_SLOTS.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
            s.grow(allowed);
        }
    }
}

/// `UdpEngine.addConnection(IJ)`: the native index (arg 0) becomes this connection's slot.
unsafe extern "C" fn on_add_connection(_user: *mut c_void, call: *mut RawCall, ret: *mut RawValue) -> i32 {
    catch_unwind(AssertUnwindSafe(|| {
        let Some(api) = (unsafe { API.load(Ordering::Acquire).as_ref() }) else {
            return HOOK_PANICKED;
        };
        let (mut a, mut g) = (RawValue::VOID, RawValue::VOID);
        if unsafe { (api.call_get_arg)(call, 0, &mut a) } == API_OK
            && a.tag == TAG_INT
            && unsafe { (api.call_get_arg)(call, 1, &mut g) } == API_OK
            && g.tag == TAG_LONG
        {
            let native = a.bits as u32 as i32;
            CONN_ADDED.fetch_add(1, Ordering::Relaxed);
            CONN_MAX_NATIVE.fetch_max(native.max(0) as u64, Ordering::Relaxed);
            let mut lock = CONN_SLOTS.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(slots) = lock.as_mut() {
                match slots.add(g.bits) {
                    Some(slot) => {
                        CONN_MAX_IN_USE.fetch_max(slots.in_use() as u64, Ordering::Relaxed);
                        CONN_MAX_SLOT.fetch_max(slot as u64, Ordering::Relaxed);
                        if slot as i32 != native {
                            let v = RawValue { tag: TAG_INT, bits: slot as u64 };
                            if unsafe { (api.call_set_arg)(call, 0, v) } == API_OK {
                                CONN_REMAPPED.fetch_add(1, Ordering::Relaxed);
                            }
                        }
                    }
                    None => {
                        CONN_REFUSED.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
        }
        proceed(api, call, ret)
    }))
    .unwrap_or(HOOK_PANICKED)
}

/// `UdpEngine.removeConnection(J)`: frees the connection's slot after the stock call.
unsafe extern "C" fn on_remove_connection(_user: *mut c_void, call: *mut RawCall, ret: *mut RawValue) -> i32 {
    catch_unwind(AssertUnwindSafe(|| {
        let Some(api) = (unsafe { API.load(Ordering::Acquire).as_ref() }) else {
            return HOOK_PANICKED;
        };
        let mut g = RawValue::VOID;
        let guid = (unsafe { (api.call_get_arg)(call, 0, &mut g) } == API_OK && g.tag == TAG_LONG).then_some(g.bits);
        let code = proceed(api, call, ret);
        if let Some(guid) = guid {
            let mut lock = CONN_SLOTS.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(slots) = lock.as_mut()
                && slots.remove(guid).is_some()
            {
                CONN_REMOVED.fetch_add(1, Ordering::Relaxed);
            }
        }
        code
    }))
    .unwrap_or(HOOK_PANICKED)
}

/// `PerformanceSettings.setLockFPS(I)V`.
unsafe extern "C" fn on_set_lock_fps(_user: *mut c_void, call: *mut RawCall, ret: *mut RawValue) -> i32 {
    catch_unwind(AssertUnwindSafe(|| {
        let Some(api) = (unsafe { API.load(Ordering::Acquire).as_ref() }) else {
            return HOOK_PANICKED;
        };
        let mut info = CallInfo::empty();
        if tick_gate::GATE.load(Ordering::Relaxed)
            && unsafe { (api.call_info)(call, &mut info) } == API_OK
            && let Some(env) = jni::Env::from_raw(info.env)
        {
            // SAFETY: this hook's own thread (`GameServer.main`, before its loop), before the call.
            unsafe { tick_gate::arm_once(env) };
        }
        let mut a = RawValue::VOID;
        if unsafe { (api.call_get_arg)(call, 0, &mut a) } == API_OK && a.tag == TAG_INT {
            TICK_SET_SEEN.fetch_add(1, Ordering::Relaxed);
            let arg = a.bits as u32 as i32;
            TICK_SET_LAST_ARG.store(arg as u32 as u64, Ordering::Relaxed);
            let hz = TICK_HZ.load(Ordering::Relaxed);
            if arg == 10 && hz != 10 {
                let value = RawValue { tag: TAG_INT, bits: hz as u32 as u64 };
                if unsafe { (api.call_set_arg)(call, 0, value) } == API_OK {
                    TICK_SET_CHANGED.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
        proceed(api, call, ret)
    }))
    .unwrap_or(HOOK_PANICKED)
}

unsafe extern "C" fn on_areas_add(_user: *mut c_void, call: *mut RawCall, ret: *mut RawValue) -> i32 {
    catch_unwind(AssertUnwindSafe(|| {
        let Some(api) = (unsafe { API.load(Ordering::Acquire).as_ref() }) else {
            return HOOK_PANICKED;
        };
        AREA_ADDS_IN_SET.fetch_add(1, Ordering::Relaxed);
        let mut a = [RawValue::VOID; 4];
        let mut ok = true;
        for (k, slot) in a.iter_mut().enumerate() {
            ok &= unsafe { (api.call_get_arg)(call, k as u32, slot) } == API_OK && slot.tag == TAG_INT;
        }
        let v = |r: &RawValue| r.bits as i32;
        let offered = ok.then(|| Rect { x: v(&a[0]), y: v(&a[1]), w: v(&a[2]), h: v(&a[3]) });
        // What this call hands to the stock `add`: the offered cell, a cover rectangle, or nothing.
        let mut passed = offered;
        if MERGE_CELLS.load(Ordering::Relaxed) && let Some(m) = CELL_MERGE.get() {
            let mut st = m.lock().unwrap_or_else(|e| e.into_inner());
            if st.in_cells_set {
                match offered {
                    Some(r) if st.offered.len() < CELL_OFFER_CAP => st.offered.push(r),
                    _ => st.refused = true,
                }
                if st.emitting {
                    if st.cursor >= st.emit.len() {
                        // The cover is already complete: this call's cell is inside it.
                        passed = None;
                    } else {
                        let r = st.emit[st.cursor];
                        st.cursor += 1;
                        for (k, v) in [r.x, r.y, r.w, r.h].into_iter().enumerate() {
                            let value = RawValue { tag: TAG_INT, bits: v as u32 as u64 };
                            if unsafe { (api.call_set_arg)(call, k as u32, value) } != API_OK {
                                st.refused = true;
                            }
                        }
                        passed = Some(r);
                    }
                }
            }
        }
        if let Some(l) = CELL_LOG.get() {
            let mut l = l.lock().unwrap_or_else(|e| e.into_inner());
            if l.in_cells_set {
                if let Some(r) = offered
                    && l.building.len() < CELL_OFFER_CAP
                {
                    l.building.push(r);
                }
                if let Some(r) = passed
                    && l.passed.len() < CELL_OFFER_CAP
                {
                    l.passed.push(r);
                }
            }
        }
        if passed.is_none() && offered.is_some() {
            if !ret.is_null() {
                unsafe { *ret = RawValue::VOID };
            }
            return HOOK_OK;
        }
        proceed(api, call, ret)
    }))
    .unwrap_or(HOOK_PANICKED)
}

unsafe extern "C" fn on_popman_loaded_areas(_user: *mut c_void, call: *mut RawCall, ret: *mut RawValue) -> i32 {
    catch_unwind(AssertUnwindSafe(|| {
        let Some(api) = (unsafe { API.load(Ordering::Acquire).as_ref() }) else {
            return HOOK_PANICKED;
        };
        let mut count = RawValue::VOID;
        let mut cells = RawValue::VOID;
        if unsafe { (api.call_get_arg)(call, 0, &mut count) } == API_OK
            && unsafe { (api.call_get_arg)(call, 2, &mut cells) } == API_OK
            && count.tag == TAG_INT
            && cells.tag == TAG_BOOLEAN
        {
            let kind = (cells.bits & 0xff != 0) as usize;
            AREA_SENT_MAX[kind].fetch_max((count.bits as i32).max(0) as u64, Ordering::Relaxed);
            AREA_SENT_CALLS[kind].fetch_add(1, Ordering::Relaxed);
            if AREA_LAST_SET_KIND.load(Ordering::Relaxed) != kind as u64 {
                AREA_PARITY_MISMATCH.fetch_add(1, Ordering::Relaxed);
            }
        }
        proceed(api, call, ret)
    }))
    .unwrap_or(HOOK_PANICKED)
}

unsafe extern "C" fn on_profiled(user: *mut c_void, call: *mut RawCall, ret: *mut RawValue) -> i32 {
    catch_unwind(AssertUnwindSafe(|| {
        let Some(api) = (unsafe { API.load(Ordering::Acquire).as_ref() }) else {
            return HOOK_PANICKED;
        };
        let slot = user.addr().min(NPROF - 1);
        if PROF_DEPTH[slot].fetch_add(1, Ordering::Relaxed) != 0 {
            let code = proceed(api, call, ret);
            PROF_DEPTH[slot].fetch_sub(1, Ordering::Relaxed);
            return code;
        }
        let t0 = Instant::now();
        let code = proceed(api, call, ret);
        PROF_NS[slot].fetch_add(t0.elapsed().as_nanos() as u64, Ordering::Relaxed);
        PROF_CALLS[slot].fetch_add(1, Ordering::Relaxed);
        PROF_DEPTH[slot].fetch_sub(1, Ordering::Relaxed);
        code
    }))
    .unwrap_or(HOOK_PANICKED)
}

unsafe extern "C" fn on_los_distance(_user: *mut c_void, call: *mut RawCall, ret: *mut RawValue) -> i32 {
    catch_unwind(AssertUnwindSafe(|| {
        let Some(api) = (unsafe { API.load(Ordering::Acquire).as_ref() }) else {
            return HOOK_PANICKED;
        };
        let inside = PROF_DEPTH[LOS_SLOT].load(Ordering::Relaxed) > 0;
        let code = proceed(api, call, ret);
        if inside {
            LOS_SCANNED.fetch_add(1, Ordering::Relaxed);
            if code == HOOK_OK
                && let Some(v) = unsafe { ret.as_ref() }
                && v.tag == TAG_FLOAT
                && f32::from_bits(v.bits as u32) < LOS_RANGE
            {
                LOS_NEAR.fetch_add(1, Ordering::Relaxed);
            }
        }
        code
    }))
    .unwrap_or(HOOK_PANICKED)
}

unsafe extern "C" fn on_zombie_id(_user: *mut c_void, call: *mut RawCall, ret: *mut RawValue) -> i32 {
    catch_unwind(AssertUnwindSafe(|| {
        let Some(api) = (unsafe { API.load(Ordering::Acquire).as_ref() }) else {
            return HOOK_PANICKED;
        };
        unsafe { ids_hook::before_zombie_id(api, call) };
        let live_before = ids_hook::STOCK_LIVE.load(Ordering::Relaxed);
        let code = proceed(api, call, ret);
        ids_hook::after_zombie_id(live_before);
        ZOMBIE_IDS_ALLOCATED.fetch_add(1, Ordering::Relaxed);
        if code == HOOK_OK && let Some(v) = unsafe { ret.as_ref() } {
            ZOMBIE_ID_LAST.store(v.bits & 0xffff, Ordering::Relaxed);
        }
        code
    }))
    .unwrap_or(HOOK_PANICKED)
}

/// The slowest measured ticks by world update (`slow.rs`): their tick index, update time and
/// wall-clock end, and which per-tick series (profiled methods, hook costs) grew in them. Runs
/// once, after the measured ticks, so it may allocate.
fn slow_ticks_report(rt: &BridgeRuntime) -> String {
    let n = rt.update_ns.len();
    if n == 0 {
        return String::new();
    }
    let slow = slow::slowest(&rt.update_ns, slow::slow_count(n));
    let mut series: Vec<(&str, &[u64])> = Vec::new();
    if PROFILE.load(Ordering::Relaxed) {
        for (k, (name, ..)) in PROFILED.iter().enumerate() {
            series.push((*name, rt.prof_ns[k].as_slice()));
        }
    }
    // Hook costs are in microseconds; scaled to ns below so every series has the same unit.
    let hook_us: [(&str, &[u64]); 5] = [
        ("hook_los_build", rt.los_grid[5].as_slice()),
        ("hook_vehicle", rt.veh[3].as_slice()),
        ("hook_animal", rt.animal[4].as_slice()),
        ("hook_packer", rt.packer[4].as_slice()),
        ("hook_auth", rt.auth[5].as_slice()),
    ];
    let scaled: Vec<(&str, Vec<u64>)> =
        hook_us.iter().filter(|(_, v)| !v.is_empty()).map(|&(name, v)| (name, v.iter().map(|us| us * 1000).collect())).collect();
    for (name, v) in &scaled {
        series.push((*name, v.as_slice()));
    }
    let med = slow::median(&rt.update_ns);
    let mut out = format!(
        "slow_ticks_count={}\nslow_update_median_us={:.1}\nslow_window_unix_ms={},{}\n",
        slow.len(),
        med as f64 / 1000.0,
        rt.update_end_ms.first().copied().unwrap_or(0),
        rt.update_end_ms.last().copied().unwrap_or(0),
    );
    for (i, &t) in slow.iter().enumerate() {
        let end = rt.update_end_ms.get(t).copied().unwrap_or(0);
        let top: Vec<String> =
            slow::top_in_tick(&series, t, 6).iter().map(|(name, e)| format!("{name}:{:.1}", *e as f64 / 1000.0)).collect();
        out += &format!(
            "slow_tick_{}=tick {t} update_us {:.1} end_unix_ms {end}\nslow_tick_{}_top_excess_us={}\n",
            i + 1,
            rt.update_ns[t] as f64 / 1000.0,
            i + 1,
            top.join(","),
        );
    }
    for (i, e) in slow::excess(&series, &slow).iter().take(10).enumerate() {
        out += &format!(
            "slow_excess_{}={} excess_us {:.1} median_us {:.1} slow_mean_us {:.1}\n",
            i + 1,
            e.name,
            e.excess as f64 / 1000.0,
            e.median as f64 / 1000.0,
            e.slow_mean as f64 / 1000.0,
        );
    }
    out
}

/// Tick times over the measured ticks that had at least one player in the world, so a play
/// session's results describe the ticks someone played in (the stock server pauses an empty world,
/// `PauseEmpty`). `update_ns[k]` and `players[k]` are the same tick, and so is `period_ns[k + 1]`
/// (`period_ns[0]` is the tick before the first timed update).
fn players_ticks_report(rt: &BridgeRuntime) -> String {
    let mut upd = Vec::new();
    let mut per = Vec::new();
    let mut first = None;
    let mut last = 0;
    let mut most = 0;
    for (k, (&u, &p)) in rt.update_ns.iter().zip(&rt.players).enumerate() {
        if p == u32::MAX || p == 0 {
            continue;
        }
        most = most.max(p);
        upd.push(u);
        if let Some(&x) = rt.period_ns.get(k + 1) {
            per.push(x);
        }
        let end = rt.update_end_ms.get(k).copied().unwrap_or(0);
        first.get_or_insert(end);
        last = end;
    }
    let late = per.iter().filter(|&&p| p > 110_000_000).count();
    upd.sort_unstable();
    per.sort_unstable();
    let q = |v: &[u64], q: usize| v.get(v.len().saturating_sub(1) * q / 100).copied().unwrap_or(0) as f64 / 1000.0;
    format!(
        "with_players_ticks={}\nwith_players_most={most}\nwith_players_window_unix_ms={},{last}\n\
         with_players_update_median_us={:.1}\nwith_players_update_p99_us={:.1}\nwith_players_update_max_us={:.1}\n\
         with_players_period_median_us={:.1}\nwith_players_period_p99_us={:.1}\nwith_players_period_max_us={:.1}\n\
         with_players_late_over_110ms={late}\n",
        upd.len(),
        first.unwrap_or(0),
        q(&upd, 50),
        q(&upd, 99),
        q(&upd, 100),
        q(&per, 50),
        q(&per, 99),
        q(&per, 100),
    )
}

/// Writes the results (`exit`: to `<results>.exit`, at shutdown). The writer below sorts the
/// per-tick series in place, so they are put back afterwards: a play session keeps measuring in
/// tick order after its first results.
fn write_bridge_results(rt: &mut BridgeRuntime, exit: bool) {
    let saved = (
        rt.step_ns.clone(),
        rt.update_ns.clone(),
        rt.period_ns.clone(),
        rt.prof_ns.clone(),
        rt.prof_calls.clone(),
        rt.los_scanned.clone(),
        rt.los_near.clone(),
        rt.los_grid.clone(),
        rt.veh.clone(),
        rt.animal.clone(),
        rt.packer.clone(),
        rt.auth.clone(),
    );
    write_results_sorting(rt, exit);
    (
        rt.step_ns,
        rt.update_ns,
        rt.period_ns,
        rt.prof_ns,
        rt.prof_calls,
        rt.los_scanned,
        rt.los_near,
        rt.los_grid,
        rt.veh,
        rt.animal,
        rt.packer,
        rt.auth,
    ) = saved;
}

fn write_results_sorting(rt: &mut BridgeRuntime, exit: bool) {
    let Some(path) = rt.results_path.clone() else {
        return;
    };
    let path = if exit { format!("{path}.exit") } else { path };
    let now_ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis());
    let kind_report = format!(
        "results_kind={}\nresults_written_unix_ms={now_ms}\nresults_measure_cap={}\n",
        if exit { "exit" } else { "start" },
        rt.measure_cap
    );
    // Before any per-tick series is sorted below.
    let players_report_ticks = players_ticks_report(rt);
    let slow_report = slow_ticks_report(rt);
    rt.step_ns.sort_unstable();
    let med = rt
        .step_ns
        .get(rt.step_ns.len() / 2)
        .copied()
        .unwrap_or(0);
    let p99 = rt
        .step_ns
        .get(rt.step_ns.len().saturating_sub(1) * 99 / 100)
        .copied()
        .unwrap_or(0);
    let pct = |v: &mut Vec<u64>, q: usize| -> f64 {
        v.sort_unstable();
        v.get(v.len().saturating_sub(1) * q / 100).copied().unwrap_or(0) as f64 / 1000.0
    };
    let upd_med = pct(&mut rt.update_ns, 50);
    let upd_p99 = pct(&mut rt.update_ns, 99);
    let upd_max = rt.update_ns.last().copied().unwrap_or(0) as f64 / 1000.0;
    let per_med = pct(&mut rt.period_ns, 50);
    let per_p99 = pct(&mut rt.period_ns, 99);
    let per_max = rt.period_ns.last().copied().unwrap_or(0) as f64 / 1000.0;
    let late = rt.period_ns.iter().filter(|&&p| p > 110_000_000).count();
    // Late against the loop's own target period (the same as the line above at the stock 10 Hz).
    let hz = TICK_HZ.load(Ordering::Relaxed).max(1);
    let late_threshold_ns = 1_100_000_000 / hz;
    let late_rel = rt.period_ns.iter().filter(|&&p| p > late_threshold_ns).count();
    let server_report = format!(
        "server_update_median_us={upd_med:.1}\nserver_update_p99_us={upd_p99:.1}\nserver_update_max_us={upd_max:.1}\n\
         server_period_median_us={per_med:.1}\nserver_period_p99_us={per_p99:.1}\nserver_period_max_us={per_max:.1}\n\
         server_ticks_measured={}\nserver_ticks_late_over_110ms={late}\nknox_sim_stepped={}\n\
         server_tick_hz={hz}\nserver_late_threshold_us={}\nserver_ticks_late={late_rel}\n\
         tick_set_lock_fps_seen={}\ntick_set_lock_fps_changed={}\ntick_set_lock_fps_last_arg={}\n{}",
        rt.update_ns.len(),
        rt.run_sim as u8,
        late_threshold_ns / 1000,
        TICK_SET_SEEN.load(Ordering::Relaxed),
        TICK_SET_CHANGED.load(Ordering::Relaxed),
        match TICK_SET_LAST_ARG.load(Ordering::Relaxed) {
            u64::MAX => "none".to_string(),
            a => (a as u32 as i32).to_string(),
        },
        players_report(),
    );
    let audit_ok = rt.sim.audit().is_ok() as u32;
    let alloc_delta = agent_allocs().saturating_sub(AGENT_ALLOC_AT_WARMUP.load(Ordering::Relaxed));

    let report = format!(
        "pre_ticks={}\npost_ticks={}\npopman_init={}\npopman_update={}\npopman_skipped={}\n\
         world_sounds={}\nknox_audit_ok={}\nknox_state_hash={}\nknox_active_zombies={}\n\
         knox_horde_zombies={}\nknox_step_median_us={:.2}\nknox_step_p99_us={:.2}\n\
         ferric_agent_alloc_delta={}\n",
        PRE_TICKS.load(Ordering::Relaxed),
        POST_TICKS.load(Ordering::Relaxed),
        POPMAN_INIT.load(Ordering::Relaxed),
        POPMAN_UPDATE.load(Ordering::Relaxed),
        POPMAN_SKIPPED.load(Ordering::Relaxed),
        WORLD_SOUNDS.load(Ordering::Relaxed),
        audit_ok,
        rt.sim.state_hash(),
        rt.sim.core().active.n,
        rt.sim.horde.view().zombies(),
        med as f64 / 1000.0,
        p99 as f64 / 1000.0,
        alloc_delta,
    );
    let ld = |a: &AtomicU64| a.load(Ordering::Relaxed);
    let areas_report = format!(
        "popman_max_areas={STOCK_MAX_AREAS}\n\
         popman_player_areas_offered_max={}\npopman_player_areas_offered_last={}\n\
         popman_player_areas_sent_max={}\npopman_player_area_updates_over_cap={}\n\
         popman_cell_areas_offered_max={}\npopman_cell_areas_offered_last={}\n\
         popman_cell_areas_sent_max={}\npopman_cell_area_updates_over_cap={}\n\
         popman_area_set_calls={}\npopman_area_sends={}\npopman_area_parity_mismatch={}\n\
         zombie_ids_allocated={}\nzombie_ids_allocated_measured={}\nzombie_id_last={}\n\
         popman_cell_merge_enabled={}\npopman_cell_areas_merged_max={}\npopman_cell_areas_merged_last={}\n\
         popman_cell_merge_updates={}\npopman_cell_merge_short_updates={}\npopman_cell_merge_refused={}\n",
        ld(&AREA_OFFERED_MAX[0]),
        ld(&AREA_OFFERED_LAST[0]),
        ld(&AREA_SENT_MAX[0]),
        ld(&AREA_OVER_CAP_SETS[0]),
        ld(&AREA_OFFERED_MAX[1]),
        ld(&AREA_OFFERED_LAST[1]),
        ld(&AREA_SENT_MAX[1]),
        ld(&AREA_OVER_CAP_SETS[1]),
        ld(&AREA_SET_CALLS),
        ld(&AREA_SENT_CALLS[0]) + ld(&AREA_SENT_CALLS[1]),
        ld(&AREA_PARITY_MISMATCH),
        ld(&ZOMBIE_IDS_ALLOCATED),
        ld(&ZOMBIE_IDS_ALLOCATED).saturating_sub(ld(&ZOMBIE_IDS_AT_WARMUP)),
        ld(&ZOMBIE_ID_LAST),
        MERGE_CELLS.load(Ordering::Relaxed) as u8,
        ld(&CELL_MERGED_MAX),
        ld(&CELL_MERGED_LAST),
        ld(&CELL_MERGE_UPDATES),
        ld(&CELL_MERGE_SHORT),
        ld(&CELL_MERGE_REFUSED),
    );
    let mut prof_report = format!("profile_enabled={}\n", PROFILE.load(Ordering::Relaxed) as u8);
    if COUNT_LOS.load(Ordering::Relaxed) {
        let v = &mut rt.los_scanned;
        v.sort_unstable();
        let q = |q: usize| v.get(v.len().saturating_sub(1) * q / 100).copied().unwrap_or(0);
        prof_report += &format!("los_objects_scanned_per_tick_p50_p99={},{}\n", q(50), q(99));
        let total_scanned: u64 = rt.los_scanned.iter().sum();
        let total_near: u64 = rt.los_near.iter().sum();
        prof_report += &format!("los_scanned_total={total_scanned}\nlos_within_20_tiles_total={total_near}\n");
    }
    if PROFILE.load(Ordering::Relaxed) {
        for (k, (name, ..)) in PROFILED.iter().enumerate() {
            let p = |v: &mut Vec<u64>, q: usize| -> u64 {
                v.sort_unstable();
                v.get(v.len().saturating_sub(1) * q / 100).copied().unwrap_or(0)
            };
            let ns = &mut rt.prof_ns[k];
            let (a, b) = (p(ns, 50), p(ns, 99));
            let c = ns.last().copied().unwrap_or(0);
            let calls = &mut rt.prof_calls[k];
            let (d, e) = (p(calls, 50), p(calls, 99));
            prof_report += &format!(
                "profile_{name}_us_p50_p99_max={:.1},{:.1},{:.1}\nprofile_{name}_calls_p50_p99={d},{e}\n",
                a as f64 / 1000.0,
                b as f64 / 1000.0,
                c as f64 / 1000.0
            );
        }
    }
    let mut grid_report = format!(
        "handoff_enabled={}\nhandoff_los={}\nhandoff_animal={}\nhandoff_packer={}\nhandoff_fallbacks={}\nhandoff_verify_checked={}\nhandoff_verify_mismatch={}\n\
         redirect_enabled={}\nredirect_failed={}\nredirect_taken={}\nredirect_passed={}\n",
        HANDOFF.load(Ordering::Relaxed) as u8,
        handoff::LOS_ACTIVE.load(Ordering::Relaxed) as u8,
        handoff::ANIMAL_ACTIVE.load(Ordering::Relaxed) as u8,
        handoff::PACKER_ACTIVE.load(Ordering::Relaxed) as u8,
        handoff::FALLBACKS.load(Ordering::Relaxed),
        handoff::VERIFY_CHECKED.load(Ordering::Relaxed),
        handoff::VERIFY_MISMATCH.load(Ordering::Relaxed),
        los_hook::REDIRECT.load(Ordering::Relaxed) as u8,
        los_hook::REDIRECT_FAILED.load(Ordering::Relaxed) as u8,
        los_hook::REDIRECT_TAKEN.load(Ordering::Relaxed),
        los_hook::REDIRECT_PASSED.load(Ordering::Relaxed),
    );
    grid_report += &format!(
        "los_grid_enabled={}\nlos_grid_half_tiles={}\nlos_grid_margin_tiles={}\n",
        (los_hook::GRID_ON.load(Ordering::Relaxed) || !rt.los_grid[0].is_empty()) as u8,
        los_hook::half(),
        los_hook::margin(),
    );
    if !rt.los_grid[0].is_empty() {
        let names = ["calls", "kept", "cell_objects", "rebuilds", "passthrough", "hook_us"];
        for (name, v) in names.iter().zip(rt.los_grid.iter_mut()) {
            let total: u64 = v.iter().sum();
            v.sort_unstable();
            let q = |q: usize| v.get(v.len().saturating_sub(1) * q / 100).copied().unwrap_or(0);
            grid_report += &format!("los_grid_{name}_per_tick_p50_p99={},{}\nlos_grid_{name}_total={total}\n", q(50), q(99));
        }
        let ld = |a: &AtomicU64| a.load(Ordering::Relaxed);
        grid_report += &format!(
            "los_grid_fallbacks={}\nlos_grid_other_thread={}\nlos_grid_nested={}\nlos_grid_no_window={}\n\
             los_verify_enabled={}\nlos_verify_left_out_checked={}\nlos_verify_violations={}\n\
             los_verify_kept_could_see={}\nlos_verify_player_index_nonzero={}\nlos_verify_stale_snapshot={}\n\
             los_grid_relocated={}\n",
            ld(&los_hook::FALLBACKS),
            ld(&los_hook::OTHER_THREAD),
            ld(&los_hook::NESTED),
            ld(&los_hook::NO_WINDOW),
            los_hook::VERIFY.load(Ordering::Relaxed) as u8,
            ld(&los_hook::VERIFY_CHECKED),
            ld(&los_hook::VERIFY_VIOLATIONS),
            ld(&los_hook::VERIFY_KEPT_COULD_SEE),
            ld(&los_hook::VERIFY_PLAYER_INDEX_NONZERO),
            ld(&los_hook::VERIFY_STALE),
            ld(&los_hook::RELOCATED),
        );
    }
    {
        let ld = |a: &AtomicU64| a.load(Ordering::Relaxed);
        grid_report += &format!(
            "id_guard_enabled={}\nid_aim_enabled={}\nid_allocations={}\nid_stock_live_collisions={}\n\
             id_guard_skipped={}\nid_guard_full={}\nid_errors={}\nid_aimed={}\nid_aim_tick={}\n\
             id_aim_target={}\nid_aim_live_ids={}\nid_after_aim_zombie_allocations={}\nid_after_aim_stock_live={}\n",
            ids_hook::GUARD.load(Ordering::Relaxed) as u8,
            ids_hook::AIM.load(Ordering::Relaxed) as u8,
            ld(&ids_hook::ALLOCS),
            ld(&ids_hook::STOCK_LIVE),
            ld(&ids_hook::SKIPPED),
            ld(&ids_hook::FULL),
            ld(&ids_hook::ERRORS),
            ids_hook::AIMED.load(Ordering::Relaxed) as u8,
            ld(&ids_hook::AIM_TICK),
            ld(&ids_hook::AIM_TARGET) as i64,
            ld(&ids_hook::AIM_LIVE_IDS),
            ld(&ids_hook::AFTER_AIM_ALLOCS),
            ld(&ids_hook::AFTER_AIM_STOCK_LIVE),
        );
    }
    grid_report += &format!(
        "veh_filter_enabled={}\nveh_slack_tiles={}\nveh_reach_scale={}\nveh_max_reach_tiles={}\n",
        (vehicle_hook::ON.load(Ordering::Relaxed) || !rt.veh[0].is_empty()) as u8,
        vehicle_hook::slack(),
        vehicle_hook::reach_scale(),
        f32::from_bits(vehicle_hook::MAX_REACH_BITS.load(Ordering::Relaxed)),
    );
    if !rt.veh[0].is_empty() {
        for (name, v) in ["calls", "tested", "cell_vehicles", "hook_us"].iter().zip(rt.veh.iter_mut()) {
            let total: u64 = v.iter().sum();
            v.sort_unstable();
            let q = |q: usize| v.get(v.len().saturating_sub(1) * q / 100).copied().unwrap_or(0);
            grid_report += &format!("veh_{name}_per_tick_p50_p99={},{}\nveh_{name}_total={total}\n", q(50), q(99));
        }
        let ld = |a: &AtomicU64| a.load(Ordering::Relaxed);
        grid_report += &format!(
            "veh_hits={}\nveh_rebuilds={}\nveh_fallbacks={}\nveh_no_script={}\nveh_verify_enabled={}\n\
             veh_verify_calls={}\nveh_verify_stock_true={}\nveh_verify_mismatch={}\n",
            ld(&vehicle_hook::HITS),
            ld(&vehicle_hook::REBUILDS),
            ld(&vehicle_hook::FALLBACKS),
            ld(&vehicle_hook::NO_SCRIPT),
            vehicle_hook::VERIFY.load(Ordering::Relaxed) as u8,
            ld(&vehicle_hook::VERIFY_CALLS),
            ld(&vehicle_hook::VERIFY_STOCK_TRUE),
            ld(&vehicle_hook::VERIFY_MISMATCH),
        );
    }
    grid_report += &format!(
        "animal_filter_enabled={}\nanimal_radius_tiles={}\nanimal_margin_tiles={}\n",
        (animal_hook::ON.load(Ordering::Relaxed) || !rt.animal[0].is_empty()) as u8,
        animal_hook::radius(),
        animal_hook::margin(),
    );
    if !rt.animal[0].is_empty() {
        for (name, v) in ["calls", "kept", "cell_objects", "rebuilds", "hook_us"].iter().zip(rt.animal.iter_mut()) {
            let total: u64 = v.iter().sum();
            v.sort_unstable();
            let q = |q: usize| v.get(v.len().saturating_sub(1) * q / 100).copied().unwrap_or(0);
            grid_report += &format!("animal_{name}_per_tick_p50_p99={},{}\nanimal_{name}_total={total}\n", q(50), q(99));
        }
        let ld = |a: &AtomicU64| a.load(Ordering::Relaxed);
        grid_report += &format!(
            "animal_unsettled={}\nanimal_pre_cleared={}\nanimal_post_cleared={}\nanimal_chr_not_kept={}\n\
             animal_raised_in_loop={}\nanimal_fallbacks={}\nanimal_errors={}\nanimal_other_thread={}\nanimal_nested={}\n\
             animal_verify_enabled={}\nanimal_verify_checked={}\nanimal_verify_violations={}\nanimal_verify_kept_near={}\n\
             animal_verify_stale={}\n",
            ld(&animal_hook::UNSETTLED),
            ld(&animal_hook::PRE_CLEARED),
            ld(&animal_hook::POST_CLEARED),
            ld(&animal_hook::CHR_NOT_KEPT),
            ld(&animal_hook::RAISED_IN_LOOP),
            ld(&animal_hook::FALLBACKS),
            ld(&animal_hook::ERRORS),
            ld(&animal_hook::OTHER_THREAD),
            ld(&animal_hook::NESTED),
            animal_hook::VERIFY.load(Ordering::Relaxed) as u8,
            ld(&animal_hook::VERIFY_CHECKED),
            ld(&animal_hook::VERIFY_VIOLATIONS),
            ld(&animal_hook::VERIFY_KEPT_NEAR),
            ld(&animal_hook::VERIFY_STALE),
        );
        grid_report += &format!(
            "animal_players_enabled={}\nanimal_player_shrink_tiles={}\nanimal_player_splits={}\nanimal_players_kept={}\n\
             animal_players_dropped={}\nanimal_verify_players_checked={}\nanimal_verify_players_violations={}\n\
             animal_verify_players_kept_near={}\n",
            animal_hook::PLAYERS.load(Ordering::Relaxed) as u8,
            animal_hook::player_shrink(),
            ld(&animal_hook::PLAYER_SPLITS),
            ld(&animal_hook::PLAYERS_KEPT),
            ld(&animal_hook::PLAYERS_DROPPED),
            ld(&animal_hook::VERIFY_PLAYERS_CHECKED),
            ld(&animal_hook::VERIFY_PLAYERS_VIOLATIONS),
            ld(&animal_hook::VERIFY_PLAYERS_KEPT_NEAR),
        );
    }
    grid_report += &format!(
        "packer_filter_enabled={}\npacker_shrink_tiles={}\n",
        (packer_hook::ON.load(Ordering::Relaxed) || !rt.packer[0].is_empty()) as u8,
        packer_hook::shrink(),
    );
    if !rt.packer[0].is_empty() {
        for (name, v) in ["calls", "kept", "list_zombies", "rebuilds", "hook_us"].iter().zip(rt.packer.iter_mut()) {
            let total: u64 = v.iter().sum();
            v.sort_unstable();
            let q = |q: usize| v.get(v.len().saturating_sub(1) * q / 100).copied().unwrap_or(0);
            grid_report += &format!("packer_{name}_per_tick_p50_p99={},{}\npacker_{name}_total={total}\n", q(50), q(99));
        }
        let ld = |a: &AtomicU64| a.load(Ordering::Relaxed);
        grid_report += &format!(
            "packer_fallbacks={}\npacker_other_thread={}\npacker_nested={}\npacker_thrown={}\npacker_verify_enabled={}\n\
             packer_verify_checked={}\npacker_verify_violations={}\npacker_verify_kept_relevant={}\n",
            ld(&packer_hook::FALLBACKS),
            ld(&packer_hook::OTHER_THREAD),
            ld(&packer_hook::NESTED),
            ld(&packer_hook::THROWN),
            packer_hook::VERIFY.load(Ordering::Relaxed) as u8,
            ld(&packer_hook::VERIFY_CHECKED),
            ld(&packer_hook::VERIFY_VIOLATIONS),
            ld(&packer_hook::VERIFY_KEPT_RELEVANT),
        );
    }
    grid_report += &entity_hook::report();
    grid_report += &header_pool::report();
    grid_report += &admission::report();
    grid_report += &chunk_cache::report();
    grid_report += &fast_save::report();
    grid_report += &parallel_packer::report();
    grid_report += &fast_zombie_ingest::report();
    grid_report += &world_horde::report();
    grid_report += &scan_fixes::report();
    {
        let ld = |a: &AtomicU64| a.load(Ordering::Relaxed);
        grid_report += &format!(
            "conn_cap={}\nconn_table={}\nconn_seen_slot_array_engine_array_max={},{},{}\nconn_seen_vehicle_sound_array={}\nconn_seen_max_players={}\nconn_added={}\nconn_removed={}\nconn_remapped={}\nconn_refused={}\nconn_max_in_use={}\nconn_max_native_index={}\nconn_max_slot={}\n",
            ld(&CONN_CAP),
            CONN_SLOTS.lock().unwrap_or_else(|e| e.into_inner()).as_ref().map_or(0, |s| s.cap()),
            ld(&CONN_SEEN[0]),
            ld(&CONN_SEEN[1]),
            ld(&CONN_SEEN[2]),
            ld(&CONN_SEEN[3]),
            ld(&CONN_SEEN[4]),
            ld(&CONN_ADDED),
            ld(&CONN_REMOVED),
            ld(&CONN_REMAPPED),
            ld(&CONN_REFUSED),
            ld(&CONN_MAX_IN_USE),
            ld(&CONN_MAX_NATIVE),
            ld(&CONN_MAX_SLOT),
        );
    }
    grid_report += &tick_gate::report();
    grid_report += &format!(
        "auth_filter_enabled={}\nauth_shrink_tiles={}\n",
        (auth_hook::ON.load(Ordering::Relaxed) || !rt.auth[0].is_empty()) as u8,
        auth_hook::shrink(),
    );
    if !rt.auth[0].is_empty() {
        for (name, v) in ["calls", "zombies", "filtered", "candidates", "stock_conns", "hook_us"].iter().zip(rt.auth.iter_mut()) {
            let total: u64 = v.iter().sum();
            v.sort_unstable();
            let q = |q: usize| v.get(v.len().saturating_sub(1) * q / 100).copied().unwrap_or(0);
            grid_report += &format!("auth_{name}_per_tick_p50_p99={},{}\nauth_{name}_total={total}\n", q(50), q(99));
        }
    }
    {
        let ld = |a: &AtomicU64| a.load(Ordering::Relaxed);
        grid_report += &format!(
            "auth_proven={}\nauth_probe_ticks={}\nauth_passed={}\nauth_resynced={}\nauth_switch_ticks={}\nauth_fallbacks={}\n\
             auth_other_thread={}\nauth_nested={}\nauth_thrown={}\nauth_verify_enabled={}\nauth_verify_checked={}\n\
             auth_verify_missed={}\nauth_verify_kept_relevant={}\nauth_verify_bad_order={}\n",
            auth_hook::PROVEN.load(Ordering::Relaxed) as u8,
            ld(&auth_hook::PROBE_TICKS),
            ld(&auth_hook::PASSED),
            ld(&auth_hook::RESYNCED),
            ld(&auth_hook::SWITCH_TICKS),
            ld(&auth_hook::FALLBACKS),
            ld(&auth_hook::OTHER_THREAD),
            ld(&auth_hook::NESTED),
            ld(&auth_hook::THROWN),
            auth_hook::VERIFY.load(Ordering::Relaxed) as u8,
            ld(&auth_hook::VERIFY_CHECKED),
            ld(&auth_hook::VERIFY_MISSED),
            ld(&auth_hook::VERIFY_KEPT),
            ld(&auth_hook::VERIFY_BAD_ORDER),
        );
        let failed = *auth_hook::INIT_FAILED_AT.lock().unwrap_or_else(|e| e.into_inner());
        if !failed.is_empty() {
            grid_report += &format!("auth_init_failed_at={}\n", failed.replace(' ', "_"));
        }
    }
    let packer_failed = *packer_hook::INIT_FAILED_AT.lock().unwrap_or_else(|e| e.into_inner());
    if !packer_failed.is_empty() {
        grid_report += &format!("packer_init_failed_at={}\n", packer_failed.replace(' ', "_"));
    }
    let animal_failed = *animal_hook::INIT_FAILED_AT.lock().unwrap_or_else(|e| e.into_inner());
    if !animal_failed.is_empty() {
        grid_report += &format!("animal_init_failed_at={}\n", animal_failed.replace(' ', "_"));
    }
    let veh_failed = *vehicle_hook::INIT_FAILED_AT.lock().unwrap_or_else(|e| e.into_inner());
    if !veh_failed.is_empty() {
        grid_report += &format!("veh_init_failed_at={}\n", veh_failed.replace(' ', "_"));
    }
    let init_failed = *los_hook::INIT_FAILED_AT.lock().unwrap_or_else(|e| e.into_inner());
    if !init_failed.is_empty() {
        grid_report += &format!("los_grid_init_failed_at={}\n", init_failed.replace(' ', "_"));
    }
    let report = kind_report
        + &report
        + &server_report
        + &players_report_ticks
        + &knox_zombies_report()
        + &player_db::report()
        + &save_wake::report()
        + &door_slot::report()
        + &chunk_measure::report()
        + &areas_report
        + &prof_report
        + &grid_report
        + &slow_report;
    if let Some(l) = CELL_LOG.get() {
        let l = l.lock().unwrap_or_else(|e| e.into_inner());
        let mut text = String::from("# list index x y w h (chunks); 'offered' in stock order, 'passed' = what reached LoadedAreas.add\n");
        for (i, r) in l.last_offered.iter().enumerate() {
            text += &format!("offered {i} {} {} {} {}\n", r.x, r.y, r.w, r.h);
        }
        for (i, r) in l.last_passed.iter().enumerate() {
            text += &format!("passed {i} {} {} {} {}\n", r.x, r.y, r.w, r.h);
        }
        let _ = std::fs::write(format!("{path}.cells"), text);
    }
    let tmp = format!("{path}.tmp");
    if std::fs::write(&tmp, report).is_ok() && std::fs::rename(&tmp, &path).is_ok() {
        ferric_log(&format!("knox-ferric: wrote telemetry to {path}"));
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn ferric_mod_abi_version() -> u32 {
    ABI_VERSION
}

/// # Safety
/// Entry point invoked by `libferric.dylib` during JVM startup.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ferric_mod_init(api: *const FerricApi, handle: *mut c_void) -> i32 {
    catch_unwind(AssertUnwindSafe(|| {
        let Some(table) = (unsafe { api.as_ref() }) else {
            return 1;
        };
        if table.abi_version != ABI_VERSION || (table.size as usize) < core::mem::size_of::<FerricApi>() {
            return 2;
        }
        API.store(api.cast_mut(), Ordering::Release);

        let warmup = env_u64("KNOX_FERRIC_WARMUP", 30);
        let ticks = env_u64("KNOX_FERRIC_TICKS", 150);
        // A play session: keep measuring past the first results, up to this many ticks, and write
        // the results again at shutdown (`<results>.exit`). 0: off.
        let session_ticks = env_u64("KNOX_FERRIC_SESSION_TICKS", 0);
        let measure_cap = ticks.max(session_ticks);
        let hordes_to_seed = env_u64("KNOX_FERRIC_ZOMBIES", 250_000);
        let players_to_seed = env_u64("KNOX_FERRIC_PLAYERS", 32) as u32;
        let (run_sim, takeover) = bench_switches(|k| std::env::var(k).ok());
        let hordes_to_seed = if run_sim { hordes_to_seed } else { 0 };
        let players_to_seed = if run_sim { players_to_seed } else { 0 };
        let results_path = std::env::var("KNOX_FERRIC_RESULTS").ok();
        let results_path_set = results_path.is_some();
        let knox_zombie_count = env_u64("KNOX_FERRIC_KNOX_ZOMBIES", 0) as usize;
        if knox_zombie_count > 0 {
            let port = env_u64("KNOX_FERRIC_KNOX_ZOMBIE_PORT", 27443).min(65535) as u16;
            let log = std::env::var("KNOX_FERRIC_KNOX_ZOMBIE_LOG").ok();
            let map = match (std::env::var("KNOX_FERRIC_KNOX_MAP_DIR"), std::env::var("KNOX_FERRIC_KNOX_TILE_DIR")) {
                (Ok(m), Ok(t)) => Some((std::path::PathBuf::from(m), std::path::PathBuf::from(t))),
                _ => None,
            };
            let with_map = map.is_some();
            let breach_sync = env_u64("KNOX_FERRIC_KNOX_BREACH_SYNC", 1) != 0;
            match knox_zombies::KnoxZombies::open(knox_zombie_count.min(256), port, log.as_deref(), map) {
                Ok(mut z) => {
                    z.breach_sync = breach_sync;
                    *KNOX_ZOMBIES.lock().unwrap_or_else(|e| e.into_inner()) = Some(KnoxZombieState {
                        zombies: z,
                        reader: None,
                        reader_failed: false,
                        players: Vec::with_capacity(64),
                        edges: None,
                        edges_failed: false,
                    });
                    ferric_log(&format!(
                        "knox-ferric: knox zombies: {knox_zombie_count} on UDP port {port}, log {log:?}, real map {with_map}, breach sync {breach_sync}"
                    ));
                }
                Err(e) => ferric_log(&format!("knox-ferric: knox zombies: could not open UDP port {port}: {e}; none")),
            }
        }
        MERGE_CELLS.store(env_u64("KNOX_FERRIC_MERGE_CELLS", 0) != 0, Ordering::Relaxed);
        PROFILE.store(env_u64("KNOX_FERRIC_PROFILE", 0) != 0, Ordering::Relaxed);
        COUNT_LOS.store(PROFILE.load(Ordering::Relaxed) && env_u64("KNOX_FERRIC_COUNT_LOS", 0) != 0, Ordering::Relaxed);
        let env_f32 = |key: &str, default: f32| -> f32 {
            std::env::var(key).ok().and_then(|s| s.parse::<f32>().ok()).filter(|v| v.is_finite() && *v >= 0.0).unwrap_or(default)
        };
        ids_hook::configure(
            env_u64("KNOX_FERRIC_ID_GUARD", 0) != 0,
            env_u64("KNOX_FERRIC_ID_AIM", 0) != 0,
            warmup,
        );
        vehicle_hook::configure(
            env_u64("KNOX_FERRIC_VEH_FILTER", 0) != 0,
            env_u64("KNOX_FERRIC_VEH_VERIFY", 0) != 0,
            env_f32("KNOX_FERRIC_VEH_SLACK", 4.0),
            env_f32("KNOX_FERRIC_VEH_REACH_SCALE", 1.0),
        );
        animal_hook::configure(
            env_u64("KNOX_FERRIC_ANIMAL_FILTER", 0) != 0,
            env_u64("KNOX_FERRIC_ANIMAL_VERIFY", 0) != 0,
            env_f32("KNOX_FERRIC_ANIMAL_RADIUS", animals::ZOMBIE_EFFECT_DIST),
            env_f32("KNOX_FERRIC_ANIMAL_MARGIN", 8.0),
        );
        animal_hook::configure_players(
            env_u64("KNOX_FERRIC_ANIMAL_PLAYERS", 0) != 0,
            env_f32("KNOX_FERRIC_ANIMAL_PLAYER_SHRINK", 0.0),
        );
        TICK_HZ.store(env_u64("KNOX_FERRIC_TICK_HZ", 10).clamp(1, 60), Ordering::Relaxed);
        tick_gate::configure(TICK_HZ.load(Ordering::Relaxed) as u32, env_u64("KNOX_FERRIC_TICK_GATE", 0) != 0);
        CONN_CAP.store(env_u64("KNOX_FERRIC_CONN_CAP", 255).clamp(1, 8191), Ordering::Relaxed);
        packer_hook::configure(
            env_u64("KNOX_FERRIC_PACKER_FILTER", 0) != 0,
            env_u64("KNOX_FERRIC_PACKER_VERIFY", 0) != 0,
            env_f32("KNOX_FERRIC_PACKER_SHRINK", 0.0),
        );
        entity_hook::configure(entity_hook::mode_from(
            env_u64("KNOX_FERRIC_ENTITY_INDEX", 0) != 0,
            env_u64("KNOX_FERRIC_ENTITY_VERIFY", 0) != 0,
            env_u64("KNOX_FERRIC_ENTITY_CONTROL", 0) != 0,
            env_u64("KNOX_FERRIC_ENTITY_TIMED", 0) != 0,
        ));
        header_pool::configure(
            header_pool::pool_asked(std::env::var("KNOX_FERRIC_HEADER_POOL").ok().as_deref()),
            env_u64("KNOX_FERRIC_HEADER_POOL_REDIRECT", 0) != 0,
        );
        admission::configure(
            admission::asked(std::env::var("KNOX_FERRIC_ADMISSION").ok().as_deref()),
            env_u64("KNOX_FERRIC_ADMISSION_REDIRECT", 0) != 0,
        );
        chunk_cache::configure(
            chunk_cache::asked(std::env::var("KNOX_FERRIC_CHUNK_CACHE").ok().as_deref()),
            env_u64("KNOX_FERRIC_CHUNK_CACHE_REDIRECT", 0) != 0,
        );
        fast_save::configure(
            fast_save::asked(std::env::var("KNOX_FERRIC_FAST_SAVE").ok().as_deref()),
            env_u64("KNOX_FERRIC_FAST_SAVE_REDIRECT", 0) != 0,
        );
        parallel_packer::configure(
            parallel_packer::asked(std::env::var("KNOX_FERRIC_PARALLEL_PACKER").ok().as_deref()),
            env_u64("KNOX_FERRIC_PARALLEL_PACKER_REDIRECT", 0) != 0,
        );
        fast_zombie_ingest::configure(
            fast_zombie_ingest::asked(std::env::var("KNOX_FERRIC_FAST_ZOMBIE_INGEST").ok().as_deref()),
            env_u64("KNOX_FERRIC_FAST_ZOMBIE_INGEST_REDIRECT", 0) != 0,
        );
        if let Ok(live_path) = std::env::var("KNOX_FERRIC_LIVE_JSON")
            && !live_path.is_empty()
        {
            let node = std::env::var("KNOX_FERRIC_NODE_NAME").unwrap_or_else(|_| "primary".into());
            let hz = env_u64("KNOX_FERRIC_TICK_HZ", 10).clamp(1, 120) as u32;
            live_telemetry::init(std::path::PathBuf::from(&live_path), node, hz);
            ferric_log(&format!("knox-ferric: live telemetry stream -> {live_path} ({hz} Hz target)"));
        }
        if let Ok(wh_bin) = std::env::var("KNOX_FERRIC_WORLD_HORDE_BIN")
            && !wh_bin.is_empty()
            && std::path::Path::new(&wh_bin).is_file()
        {
            let save_path = std::env::var("KNOX_FERRIC_WORLD_HORDE_SAVE")
                .ok()
                .filter(|s| !s.is_empty())
                .map(std::path::PathBuf::from);
            let total_z = env_u64("KNOX_FERRIC_WORLD_HORDE_ZOMBIES", 1_000_000);
            let mat = env_u64("KNOX_FERRIC_WORLD_HORDE_MATERIALIZE", 1) != 0;
            match world_horde::init(std::path::PathBuf::from(&wh_bin), save_path, total_z, mat) {
                Ok(msg) => ferric_log(&format!("knox-ferric: map-wide world-horde engine active: {msg} (materialize={mat})")),
                Err(e) => ferric_log(&format!("knox-ferric: map-wide world-horde disabled: {e}")),
            }
        }
        scan_fixes::configure(
            scan_fixes::asked(std::env::var("KNOX_FERRIC_ZOMBIE_LIST_INDEX").ok().as_deref()),
            scan_fixes::asked(std::env::var("KNOX_FERRIC_SOUND_FILTER").ok().as_deref()),
            scan_fixes::asked(std::env::var("KNOX_FERRIC_NEAR_VEHICLE").ok().as_deref()),
            scan_fixes::asked(std::env::var("KNOX_FERRIC_NET_ZOMBIE_INDEX").ok().as_deref()),
            scan_fixes::asked(std::env::var("KNOX_FERRIC_LOS_INDEX").ok().as_deref()),
            env_u64("KNOX_FERRIC_SCAN_REDIRECT", 0) != 0,
        );
        save_wake::ON.store(save_wake::asked(std::env::var(save_wake::FLAG).ok().as_deref()), Ordering::Relaxed);
        door_slot::ON.store(
            door_slot::asked(std::env::var(door_slot::FLAG).ok().as_deref(), std::env::var(door_slot::DIR).ok().as_deref()),
            Ordering::Relaxed,
        );
        auth_hook::configure(
            env_u64("KNOX_FERRIC_AUTH_FILTER", 0) != 0,
            env_u64("KNOX_FERRIC_AUTH_VERIFY", 0) != 0,
            env_f32("KNOX_FERRIC_AUTH_SHRINK", 0.0),
        );
        los_hook::configure(
            env_u64("KNOX_FERRIC_LOS_GRID", 0) != 0,
            env_u64("KNOX_FERRIC_LOS_VERIFY", 0) != 0,
            env_f32("KNOX_FERRIC_LOS_HALF", los::DEFAULT_HALF),
            env_f32("KNOX_FERRIC_LOS_MARGIN", 16.0),
        );
        let _ = CELL_LOG.set(Mutex::new(CellLog {
            building: Vec::with_capacity(CELL_OFFER_CAP),
            passed: Vec::with_capacity(CELL_OFFER_CAP),
            last_offered: Vec::with_capacity(CELL_OFFER_CAP),
            last_passed: Vec::with_capacity(CELL_OFFER_CAP),
            in_cells_set: false,
        }));
        let _ = CELL_MERGE.set(Mutex::new(CellMergeState {
            merger: CellMerger::with_capacity(CELL_OFFER_CAP),
            offered: Vec::with_capacity(CELL_OFFER_CAP),
            emit: Vec::with_capacity(CELL_OFFER_CAP),
            cursor: 0,
            in_cells_set: false,
            emitting: false,
            refused: false,
        }));

        let world = if let Ok(wpath) = std::env::var("KNOX_FERRIC_WORLD")
            && Path::new(&wpath).exists()
        {
            HordeWorld::load(Path::new(&wpath)).unwrap_or_else(|_| HordeWorld::open(2048))
        } else {
            HordeWorld::open(2048)
        };

        let cfg = SimConfig {
            horde_stride: 1,
            ..SimConfig::default()
        };
        let mut sim = KnoxSim::new(Arc::new(world), ChunkStore::new(true), 0x4B4E_4F58, 4, cfg);
        sim.seed_hordes(hordes_to_seed, [0.70, 0.20, 0.05, 0.05]);
        let (ew, eh) = sim.core().world.extent();
        for pid in 1..=players_to_seed {
            let px = (ew * 0.25) + ((pid % 8) as f32) * 48.0;
            let py = (eh * 0.25) + ((pid / 8) as f32) * 48.0;
            let _ = sim.upsert_player(pid, px, py, 0);
        }

        let _ = RUNTIME.set(Mutex::new(BridgeRuntime {
            sim,
            run_sim,
            step_ns: Vec::with_capacity(ticks as usize + 16),
            update_ns: Vec::with_capacity(ticks as usize + 16),
            period_ns: Vec::with_capacity(ticks as usize + 16),
            update_end_ms: Vec::with_capacity(ticks as usize + 16),
            players: Vec::with_capacity(ticks as usize + 16),
            last_pre: None,
            prof_ns: (0..NPROF).map(|_| Vec::with_capacity(ticks as usize + 16)).collect(),
            prof_calls: (0..NPROF).map(|_| Vec::with_capacity(ticks as usize + 16)).collect(),
            los_scanned: Vec::with_capacity(ticks as usize + 16),
            los_near: Vec::with_capacity(ticks as usize + 16),
            los_grid: core::array::from_fn(|_| Vec::with_capacity(ticks as usize + 16)),
            veh: core::array::from_fn(|_| Vec::with_capacity(ticks as usize + 16)),
            animal: core::array::from_fn(|_| Vec::with_capacity(ticks as usize + 16)),
            packer: core::array::from_fn(|_| Vec::with_capacity(ticks as usize + 16)),
            auth: core::array::from_fn(|_| Vec::with_capacity(ticks as usize + 16)),
            warmup,
            target_ticks: ticks,
            measure_cap,
            takeover,
            results_path,
        }));

        let reg = |cls: &str, mth: &str, desc: &str, cb: HookCallback| -> Result<(), i32> {
            let rc = unsafe {
                (table.register)(
                    handle,
                    REGISTER_EXACT,
                    FerricStr::from_str(cls),
                    FerricStr::from_str(mth),
                    FerricStr::from_str(desc),
                    cb,
                    core::ptr::null_mut(),
                )
            };
            if rc == API_OK { Ok(()) } else { Err(rc) }
        };

        // knox-frontdoor's C2 ask; with the flag unset nothing is registered (stock path).
        let playerdb = player_db::hooks(std::env::var(player_db::FLAG).ok().as_deref());
        if !playerdb.is_empty() {
            let cbs: [HookCallback; 4] = [on_playerdb_create, on_playerdb_load, on_playerdb_save, on_playerdb_steamid];
            let mut bound = 0;
            for (&(c, m, d), cb) in playerdb.iter().zip(cbs) {
                match reg(c, m, d, cb) {
                    Ok(()) => bound += 1,
                    Err(rc) => ferric_log(&format!("knox-ferric: players.db: {c}.{m}{d} not hooked (rc {rc})")),
                }
            }
            player_db::ON.store(bound == playerdb.len(), Ordering::Relaxed);
            ferric_log(&format!("knox-ferric: players.db: commit after its reads and saves, {bound} of {} hooks ({}=1)", playerdb.len(), player_db::FLAG));
        }
        if std::env::var(chunk_measure::FLAG).ok().as_deref() == Some("1") {
            let (c, m, d) = chunk_measure::HOOK;
            match reg(c, m, d, chunk_measure::on_save_loaded_chunk) {
                Ok(()) => {
                    chunk_measure::ON.store(true, Ordering::Relaxed);
                    ferric_log("knox-ferric: chunk downloads measured (IsoChunk.SaveLoadedChunk; nothing changed)");
                }
                Err(rc) => ferric_log(&format!("knox-ferric: chunk measure: {c}.{m}{d} not hooked (rc {rc})")),
            }
        }
        if session_ticks > 0 && results_path_set {
            // Not fatal: without it the session still has its first results.
            match reg("zombie/network/GameServer$1", "run", "()V", on_shutdown) {
                Ok(()) => {
                    SESSION.store(true, Ordering::Relaxed);
                    ferric_log(&format!("knox-ferric: session mode: measuring up to {measure_cap} ticks, results again at shutdown"));
                }
                Err(rc) => ferric_log(&format!("knox-ferric: session mode refused: GameServer$1.run not hooked (rc {rc}); no results at shutdown")),
            }
        }
        if reg("zombie/network/ServerMap", "preupdate", "()V", on_preupdate).is_err()
            || reg("zombie/network/ServerMap", "postupdate", "()V", on_postupdate).is_err()
            || reg(
                "zombie/popman/ZombiePopulationManager",
                "n_init",
                "(ZZIIII)V",
                on_popman_init,
            )
            .is_err()
            || reg(
                "zombie/popman/ZombiePopulationManager",
                "n_updateMain",
                "(FD)V",
                on_popman_update,
            )
            .is_err()
            || reg(
                "zombie/popman/ZombiePopulationManager",
                "n_worldSound",
                "(IIII)V",
                on_popman_sound,
            )
            .is_err()
            || reg("zombie/popman/LoadedAreas", "set", "()Z", on_areas_set).is_err()
            || reg("zombie/network/ServerMap", "getUniqueZombieId", "()S", on_zombie_id).is_err()
            || reg("zombie/popman/LoadedAreas", "add", "(IIII)V", on_areas_add).is_err()
            || reg(
                "zombie/popman/ZombiePopulationManager",
                "n_loadedAreas",
                "(I[IZ)V",
                on_popman_loaded_areas,
            )
            .is_err()
        {
            return 3;
        }

        if PROFILE.load(Ordering::Relaxed) {
            for (k, (name, cls, mth, desc)) in PROFILED.iter().enumerate() {
                let rc = unsafe {
                    (table.register)(
                        handle,
                        REGISTER_EXACT,
                        FerricStr::from_str(cls),
                        FerricStr::from_str(mth),
                        FerricStr::from_str(desc),
                        on_profiled,
                        core::ptr::without_provenance_mut(k),
                    )
                };
                if rc != API_OK {
                    ferric_log(&format!("knox-ferric: profile hook {name} not registered (rc {rc})"));
                }
            }
        }
        if COUNT_LOS.load(Ordering::Relaxed)
            && reg("zombie/iso/IsoUtils", "DistanceTo", "(FFFF)F", on_los_distance).is_err()
        {
            ferric_log("knox-ferric: IsoUtils.DistanceTo hook not registered");
        }
        if (TICK_HZ.load(Ordering::Relaxed) != 10 || tick_gate::GATE.load(Ordering::Relaxed))
            && reg("zombie/core/PerformanceSettings", "setLockFPS", "(I)V", on_set_lock_fps).is_err()
        {
            TICK_HZ.store(10, Ordering::Relaxed);
            tick_gate::configure(10, false);
            ferric_log("knox-ferric: setLockFPS hook not registered; the server stays at 10 Hz");
        }
        // Wall 3 (`conn_slots.rs`): the slot hooks first, then the six literals. Without both
        // hooks the literals stay stock (more than 256 connections would share native indices).
        let cap = CONN_CAP.load(Ordering::Relaxed) as u32;
        if cap != 255 {
            let hooks = reg("zombie/core/raknet/UdpEngine", "addConnection", "(IJ)Lzombie/core/raknet/UdpConnection;", on_add_connection)
                .and_then(|()| reg("zombie/core/raknet/UdpEngine", "removeConnection", "(J)V", on_remove_connection));
            if hooks.is_ok() {
                // Stock-sized until the first tick has read the patched sizes (`conn_verify`).
                *CONN_SLOTS.lock().unwrap_or_else(|e| e.into_inner()) = Some(conn_slots::Slots::new(255));
                let rcs: Vec<i32> = conn_slots::literals(cap)
                    .iter()
                    .map(|&(cls, mth, desc, from, to, expect)| {
                        let p = RawPatch {
                            kind: PATCH_INT,
                            expect,
                            from,
                            to,
                            call_owner: FerricStr::from_str(""),
                            call_name: FerricStr::from_str(""),
                            call_descriptor: FerricStr::from_str(""),
                            to_owner: FerricStr::from_str(""),
                            to_name: FerricStr::from_str(""),
                            to_descriptor: FerricStr::from_str(""),
                        };
                        unsafe {
                            (table.register_patch)(
                                handle,
                                FerricStr::from_str(cls),
                                FerricStr::from_str(mth),
                                FerricStr::from_str(desc),
                                &p as *const RawPatch as *const c_void,
                            )
                        }
                    })
                    .collect();
                if rcs.iter().any(|&rc| rc != API_OK) {
                    ferric_log(&format!("knox-ferric: connection cap literals not all registered (rc {rcs:?}); slots still remapped"));
                }
            } else {
                CONN_CAP.store(255, Ordering::Relaxed);
                ferric_log("knox-ferric: connection hooks not registered; the cap stays 255");
            }
        }
        if reg("zombie/network/IsoObjectID", "allocateID", "()S", ids_hook::on_allocate_id).is_err() {
            ids_hook::configure(false, false, u64::MAX);
            ferric_log("knox-ferric: IsoObjectID.allocateID hook not registered; ID guard off");
        }
        if vehicle_hook::ON.load(Ordering::Relaxed)
            && reg("zombie/characters/IsoZombie", "isVehicleBetween", "(FFF)Z", vehicle_hook::on_vehicle_between).is_err()
        {
            vehicle_hook::configure(false, false, vehicle_hook::slack(), vehicle_hook::reach_scale());
            ferric_log("knox-ferric: isVehicleBetween hook not registered; vehicle filter off");
        }
        // Both filters hand their set to the loop's own `getObjectList` call: through ferric's
        // `redirect_call` on that one call site (`KNOX_FERRIC_REDIRECT=1`), or else through a hook
        // on `IsoCell.getObjectList` itself, which every other caller then passes through.
        let grid = los_hook::GRID_ON.load(Ordering::Relaxed);
        let animal = animal_hook::ON.load(Ordering::Relaxed);
        // knox-ferric's jar (built next to the mod by `mmo_probe.sh`) holds the redirect target and
        // the hand-off classes (`handoff.rs`); it is put on the class path when either is asked for.
        let redirect = env_u64("KNOX_FERRIC_REDIRECT", 0) != 0 && (grid || animal);
        let want_handoff = env_u64("KNOX_FERRIC_HANDOFF", 0) != 0 && (grid || animal || packer_hook::ON.load(Ordering::Relaxed));
        let auth = auth_hook::ON.load(Ordering::Relaxed);
        let entity = entity_hook::MODE.load(Ordering::Relaxed) != 0;
        let gate = tick_gate::GATE.load(Ordering::Relaxed);
        let header = header_pool::INSTALLED.load(Ordering::Relaxed);
        let admit = admission::INSTALLED.load(Ordering::Relaxed);
        let ccache = chunk_cache::INSTALLED.load(Ordering::Relaxed);
        let fsave = fast_save::INSTALLED.load(Ordering::Relaxed);
        let ppacker = parallel_packer::INSTALLED.load(Ordering::Relaxed);
        let fzingest = fast_zombie_ingest::INSTALLED.load(Ordering::Relaxed);
        let scans = scan_fixes::INSTALLED.load(Ordering::Relaxed);
        let wake = save_wake::ON.load(Ordering::Relaxed);
        let slot = door_slot::ON.load(Ordering::Relaxed);
        let jar = if redirect || want_handoff || auth || entity || gate || header || admit || ccache || fsave || ppacker || fzingest || scans || wake || slot {
            unsafe { (table.add_class_path_jar)(handle, FerricStr::from_str(REDIRECT_JAR)) }
        } else {
            API_OK
        };
        HANDOFF.store(want_handoff && jar == API_OK, Ordering::Relaxed);
        if want_handoff && jar != API_OK {
            ferric_log(&format!("knox-ferric: hand-off off: jar not added (rc {jar})"));
        }
        if redirect {
            let patch = |cls: &str| -> i32 {
                let p = RawPatch {
                    kind: PATCH_REDIRECT,
                    expect: 1,
                    from: 0,
                    to: 0,
                    call_owner: FerricStr::from_str("zombie/iso/IsoCell"),
                    call_name: FerricStr::from_str("getObjectList"),
                    call_descriptor: FerricStr::from_str("()Ljava/util/Set;"),
                    to_owner: FerricStr::from_str("knox/ferric/ObjectListRedirect"),
                    to_name: FerricStr::from_str("objectList"),
                    to_descriptor: FerricStr::from_str("(Lzombie/iso/IsoCell;)Ljava/util/Set;"),
                };
                unsafe {
                    (table.register_patch)(
                        handle,
                        FerricStr::from_str(cls),
                        FerricStr::from_str("updateLOS"),
                        FerricStr::from_str("()V"),
                        &p as *const RawPatch as *const c_void,
                    )
                }
            };
            let p1 = if grid && jar == API_OK { patch("zombie/characters/IsoPlayer") } else { API_OK };
            let p2 = if animal && jar == API_OK { patch("zombie/characters/animals/IsoAnimal") } else { API_OK };
            if jar == API_OK && p1 == API_OK && p2 == API_OK {
                los_hook::REDIRECT.store(true, Ordering::Relaxed);
            } else {
                // A patch that did register still works: its target calls the stock method, which
                // the hook below then serves.
                ferric_log(&format!("knox-ferric: redirect not set up (jar rc {jar}, patches rc {p1}/{p2}); using the getObjectList hook"));
            }
        }
        if (grid || animal)
            && !los_hook::REDIRECT.load(Ordering::Relaxed)
            && reg("zombie/iso/IsoCell", "getObjectList", "()Ljava/util/Set;", los_hook::on_get_object_list).is_err()
        {
            // Without it nothing is filtered: the `updateLOS` hooks would only fill sets nobody reads.
            los_hook::configure(false, false, los_hook::half(), los_hook::margin());
            animal_hook::configure(false, false, animal_hook::radius(), animal_hook::margin());
            ferric_log("knox-ferric: getObjectList hook not registered; LOS grid and animal filter off");
        }
        if los_hook::GRID_ON.load(Ordering::Relaxed)
            && reg("zombie/characters/IsoPlayer", "updateLOS", "()V", los_hook::on_update_los).is_err()
        {
            los_hook::configure(false, false, los_hook::half(), los_hook::margin());
            ferric_log("knox-ferric: IsoPlayer.updateLOS hook not registered; grid off");
        }
        if packer_hook::ON.load(Ordering::Relaxed)
            && reg(
                "zombie/popman/NetworkZombiePacker",
                "getZombieData",
                "(Lzombie/core/raknet/UdpConnection;Lzombie/network/packets/character/ZombieSynchronizationPacket;)I",
                packer_hook::on_get_zombie_data,
            )
            .is_err()
        {
            packer_hook::configure(false, false, packer_hook::shrink());
            ferric_log("knox-ferric: getZombieData hook not registered; packer filter off");
        }
        // The ownership filter (`auth_hook.rs`, `java/knox/ferric/AuthRedirect.java`): four
        // redirects (site counts checked against 42.22.2 with javap), then the hook that arms them.
        // Until one tick shows every redirect in place, nothing is filtered.
        if auth {
            let auth_patch = |mth: (&str, &str, &str), call: (&str, &str, &str), to: (&str, &str), expect: u32| -> i32 {
                let p = RawPatch {
                    kind: PATCH_REDIRECT,
                    expect,
                    from: 0,
                    to: 0,
                    call_owner: FerricStr::from_str(call.0),
                    call_name: FerricStr::from_str(call.1),
                    call_descriptor: FerricStr::from_str(call.2),
                    to_owner: FerricStr::from_str("knox/ferric/AuthRedirect"),
                    to_name: FerricStr::from_str(to.0),
                    to_descriptor: FerricStr::from_str(to.1),
                };
                unsafe {
                    (table.register_patch)(
                        handle,
                        FerricStr::from_str(mth.0),
                        FerricStr::from_str(mth.1),
                        FerricStr::from_str(mth.2),
                        &p as *const RawPatch as *const c_void,
                    )
                }
            };
            const NZM_AUTH: (&str, &str, &str) =
                ("zombie/popman/NetworkZombieManager", "updateAuth", "(Lzombie/characters/IsoZombie;)V");
            let rcs = if jar != API_OK {
                [jar; 4]
            } else {
                [
                    auth_patch(
                        NZM_AUTH,
                        ("zombie/characters/IsoZombie", "isReanimatedPlayer", "()Z"),
                        ("isReanimatedPlayer", "(Lzombie/characters/IsoZombie;)Z"),
                        1,
                    ),
                    auth_patch(NZM_AUTH, ("java/util/List", "size", "()I"), ("size", "(Ljava/util/List;)I"), 5),
                    auth_patch(
                        NZM_AUTH,
                        ("java/util/List", "get", "(I)Ljava/lang/Object;"),
                        ("get", "(Ljava/util/List;I)Ljava/lang/Object;"),
                        4,
                    ),
                    auth_patch(
                        ("zombie/popman/NetworkZombiePacker", "updateAuth", "()V"),
                        NZM_AUTH,
                        ("updateAuth", "(Lzombie/popman/NetworkZombieManager;Lzombie/characters/IsoZombie;)V"),
                        1,
                    ),
                ]
            };
            if rcs.iter().any(|&rc| rc != API_OK)
                || reg("zombie/popman/NetworkZombiePacker", "updateAuth", "()V", auth_hook::on_update_auth).is_err()
            {
                auth_hook::configure(false, false, auth_hook::shrink());
                ferric_log(&format!(
                    "knox-ferric: ownership filter off (jar rc {jar}, patches rc {rcs:?}, or the updateAuth hook not registered)"
                ));
            }
        }
        // The player-save wake (`save_wake.rs`, `java/knox/ferric/SaveWake.java`): three redirects,
        // only with KNOX_FERRIC_SAVE_WAKE=1. `SaveWake` reads the same switch, so a partial set
        // leaves each registered site on its stock behaviour plus a wake.
        if wake {
            let rcs: Vec<i32> = save_wake::SITES
                .iter()
                .map(|site| {
                    if jar != API_OK {
                        return jar;
                    }
                    if !save_wake::fits(site) {
                        return -1;
                    }
                    let (mth, call, to, _, expect) = *site;
                    let p = RawPatch {
                        kind: PATCH_REDIRECT,
                        expect,
                        from: 0,
                        to: 0,
                        call_owner: FerricStr::from_str(call.0),
                        call_name: FerricStr::from_str(call.1),
                        call_descriptor: FerricStr::from_str(call.2),
                        to_owner: FerricStr::from_str(save_wake::TARGET),
                        to_name: FerricStr::from_str(to.0),
                        to_descriptor: FerricStr::from_str(to.1),
                    };
                    unsafe {
                        (table.register_patch)(
                            handle,
                            FerricStr::from_str(mth.0),
                            FerricStr::from_str(mth.1),
                            FerricStr::from_str(mth.2),
                            &p as *const RawPatch as *const c_void,
                        )
                    }
                })
                .collect();
            let ok = rcs.iter().all(|&rc| rc == API_OK);
            save_wake::INSTALLED.store(ok, Ordering::Relaxed);
            if !ok {
                *save_wake::INIT_FAILED_AT.lock().unwrap_or_else(|e| e.into_inner()) = "register the redirects";
            }
            ferric_log(&format!(
                "knox-ferric: player-save wake ({}=1): redirects rc {rcs:?} (jar rc {jar}){}",
                save_wake::FLAG,
                if ok { "" } else { "; not all in place" }
            ));
        }
        // The door's slot (`door_slot.rs`, `java/knox/ferric/DoorSlot.java`): two redirects inside
        // `receiveClientConnect`, only with KNOX_FERRIC_DOOR_SLOT=1 and a folder. A lone `log`
        // redirect only notes the connection; a lone `freeSlot` finds none and gives the stock slot.
        if slot {
            let rcs: Vec<i32> = door_slot::SITES
                .iter()
                .map(|site| {
                    if jar != API_OK {
                        return jar;
                    }
                    if !door_slot::fits(site) {
                        return -1;
                    }
                    let (mth, call, to, _, expect) = *site;
                    let p = RawPatch {
                        kind: PATCH_REDIRECT,
                        expect,
                        from: 0,
                        to: 0,
                        call_owner: FerricStr::from_str(call.0),
                        call_name: FerricStr::from_str(call.1),
                        call_descriptor: FerricStr::from_str(call.2),
                        to_owner: FerricStr::from_str(door_slot::TARGET),
                        to_name: FerricStr::from_str(to.0),
                        to_descriptor: FerricStr::from_str(to.1),
                    };
                    unsafe {
                        (table.register_patch)(
                            handle,
                            FerricStr::from_str(mth.0),
                            FerricStr::from_str(mth.1),
                            FerricStr::from_str(mth.2),
                            &p as *const RawPatch as *const c_void,
                        )
                    }
                })
                .collect();
            let ok = rcs.iter().all(|&rc| rc == API_OK);
            door_slot::INSTALLED.store(ok, Ordering::Relaxed);
            if !ok {
                *door_slot::INIT_FAILED_AT.lock().unwrap_or_else(|e| e.into_inner()) = "register the redirects";
            }
            ferric_log(&format!(
                "knox-ferric: door slot ({}=1, {}={}): redirects rc {rcs:?} (jar rc {jar}){}",
                door_slot::FLAG,
                door_slot::DIR,
                std::env::var(door_slot::DIR).unwrap_or_default(),
                if ok { "" } else { "; not all in place" }
            ));
        }
        // The tick rate (`tick_gate.rs`, `java/knox/ferric/TickGate.java`): two redirects, armed
        // from the `setLockFPS` hook (registered above). `TickGate` changes nothing until both
        // are seen in place.
        if tick_gate::GATE.load(Ordering::Relaxed) {
            let rcs: Vec<i32> = tick_gate::SITES
                .iter()
                .map(|&(mth, call, to, expect)| {
                    if jar != API_OK {
                        return jar;
                    }
                    if !entity_hook::redirect_descriptor_fits(call.0, call.2, to.1) {
                        return -1;
                    }
                    let p = RawPatch {
                        kind: PATCH_REDIRECT,
                        expect,
                        from: 0,
                        to: 0,
                        call_owner: FerricStr::from_str(call.0),
                        call_name: FerricStr::from_str(call.1),
                        call_descriptor: FerricStr::from_str(call.2),
                        to_owner: FerricStr::from_str(tick_gate::TARGET),
                        to_name: FerricStr::from_str(to.0),
                        to_descriptor: FerricStr::from_str(to.1),
                    };
                    unsafe {
                        (table.register_patch)(
                            handle,
                            FerricStr::from_str(mth.0),
                            FerricStr::from_str(mth.1),
                            FerricStr::from_str(mth.2),
                            &p as *const RawPatch as *const c_void,
                        )
                    }
                })
                .collect();
            let hz = tick_gate::hz() as i32;
            let ints: Vec<i32> = tick_gate::INT_SITES
                .iter()
                // Only with both redirects registered: never 20 Hz flight at a 10 Hz tick.
                .filter(|_| hz != 10 && jar == API_OK && rcs.iter().all(|&rc| rc == API_OK))
                .map(|&(cls, mth, desc, from, expect)| {
                    let p = RawPatch {
                        kind: PATCH_INT,
                        expect,
                        from,
                        to: hz,
                        call_owner: FerricStr::from_str(""),
                        call_name: FerricStr::from_str(""),
                        call_descriptor: FerricStr::from_str(""),
                        to_owner: FerricStr::from_str(""),
                        to_name: FerricStr::from_str(""),
                        to_descriptor: FerricStr::from_str(""),
                    };
                    unsafe {
                        (table.register_patch)(
                            handle,
                            FerricStr::from_str(cls),
                            FerricStr::from_str(mth),
                            FerricStr::from_str(desc),
                            &p as *const RawPatch as *const c_void,
                        )
                    }
                })
                .collect();
            if rcs.iter().chain(&ints).any(|&rc| rc != API_OK) {
                tick_gate::configure(10, false);
                TICK_HZ.store(10, Ordering::Relaxed);
                ferric_log(&format!("knox-ferric: tick gate off (jar rc {jar}, patches rc {rcs:?} {ints:?}); the server stays at 10 Hz"));
            }
        }
        // The entity index (`entity_hook.rs`, `java/knox/ferric/EntityIndex.java`): four redirects.
        // `EntityIndex` stays on the stock path until it is armed and has seen every site.
        if entity {
            let rcs: Vec<i32> = entity_hook::SITES
                .iter()
                .map(|site| {
                    if jar != API_OK {
                        return jar;
                    }
                    if !entity_hook::redirect_descriptor_fits(site.call.0, site.call.2, site.to.1) {
                        return -1;
                    }
                    let p = RawPatch {
                        kind: PATCH_REDIRECT,
                        expect: site.expect,
                        from: 0,
                        to: 0,
                        call_owner: FerricStr::from_str(site.call.0),
                        call_name: FerricStr::from_str(site.call.1),
                        call_descriptor: FerricStr::from_str(site.call.2),
                        to_owner: FerricStr::from_str(entity_hook::TARGET),
                        to_name: FerricStr::from_str(site.to.0),
                        to_descriptor: FerricStr::from_str(site.to.1),
                    };
                    unsafe {
                        (table.register_patch)(
                            handle,
                            FerricStr::from_str(site.method.0),
                            FerricStr::from_str(site.method.1),
                            FerricStr::from_str(site.method.2),
                            &p as *const RawPatch as *const c_void,
                        )
                    }
                })
                .collect();
            if rcs.iter().any(|&rc| rc != API_OK) {
                entity_hook::configure(0);
                ferric_log(&format!("knox-ferric: entity index off (jar rc {jar}, patches rc {rcs:?})"));
            }
        }
        // The bit-header pools (`header_pool.rs`, `java/knox/ferric/HeaderPool.java`): five
        // redirects. A site that does not register leaves its call stock; each redirect alone is
        // exact (a header given back through either path is reset and interchangeable).
        if header {
            let rcs: Vec<i32> = header_pool::SITES
                .iter()
                .map(|site| {
                    if jar != API_OK {
                        return jar;
                    }
                    if !entity_hook::redirect_descriptor_fits(site.call.0, site.call.2, site.to.1) {
                        return -1;
                    }
                    let p = RawPatch {
                        kind: PATCH_REDIRECT,
                        expect: site.expect,
                        from: 0,
                        to: 0,
                        call_owner: FerricStr::from_str(site.call.0),
                        call_name: FerricStr::from_str(site.call.1),
                        call_descriptor: FerricStr::from_str(site.call.2),
                        to_owner: FerricStr::from_str(header_pool::TARGET),
                        to_name: FerricStr::from_str(site.to.0),
                        to_descriptor: FerricStr::from_str(site.to.1),
                    };
                    unsafe {
                        (table.register_patch)(
                            handle,
                            FerricStr::from_str(site.method.0),
                            FerricStr::from_str(site.method.1),
                            FerricStr::from_str(site.method.2),
                            &p as *const RawPatch as *const c_void,
                        )
                    }
                })
                .collect();
            if rcs.iter().any(|&rc| rc != API_OK) {
                ferric_log(&format!("knox-ferric: header pool: not every redirect registered (jar rc {jar}, patches rc {rcs:?})"));
                *header_pool::INIT_FAILED_AT.lock().unwrap_or_else(|e| e.into_inner()) = "register";
            }
            if jar != API_OK {
                header_pool::configure(false, false);
            }
        }
        // The admission queue (`admission.rs`, `java/knox/ferric/Admission.java`): six redirects,
        // every call into the stock `LoginQueue`. They belong together: the queue's state lives in
        // `Admission`, so a mix of stock and redirected calls would split it. `Admission` reads
        // its switch from the environment, so a site that fails to register cannot turn it off
        // from here: the results say `admission_init_failed_at=register`, and such a run is not
        // judged.
        if admit {
            let rcs: Vec<i32> = admission::SITES
                .iter()
                .map(|site| {
                    if jar != API_OK {
                        return jar;
                    }
                    if site.call.2 != site.to.1 {
                        return -1;
                    }
                    let p = RawPatch {
                        kind: PATCH_REDIRECT,
                        expect: site.expect,
                        from: 0,
                        to: 0,
                        call_owner: FerricStr::from_str(site.call.0),
                        call_name: FerricStr::from_str(site.call.1),
                        call_descriptor: FerricStr::from_str(site.call.2),
                        to_owner: FerricStr::from_str(admission::TARGET),
                        to_name: FerricStr::from_str(site.to.0),
                        to_descriptor: FerricStr::from_str(site.to.1),
                    };
                    unsafe {
                        (table.register_patch)(
                            handle,
                            FerricStr::from_str(site.method.0),
                            FerricStr::from_str(site.method.1),
                            FerricStr::from_str(site.method.2),
                            &p as *const RawPatch as *const c_void,
                        )
                    }
                })
                .collect();
            if rcs.iter().any(|&rc| rc != API_OK) {
                ferric_log(&format!("knox-ferric: admission queue: not every redirect registered (jar rc {jar}, patches rc {rcs:?})"));
                *admission::INIT_FAILED_AT.lock().unwrap_or_else(|e| e.into_inner()) = "register";
            }
            if jar != API_OK {
                admission::configure(false, false);
            }
        }
        // Wall 0n (`chunk_cache.rs`, `java/knox/ferric/ChunkCache.java`): same-tick serialized chunk
        // download cache for `PlayerDownloadServer.update`.
        if ccache {
            let rcs: Vec<i32> = chunk_cache::SITES
                .iter()
                .map(|site| {
                    if jar != API_OK {
                        return jar;
                    }
                    if !entity_hook::redirect_descriptor_fits(site.call.0, site.call.2, site.to.1) {
                        return -1;
                    }
                    let p = RawPatch {
                        kind: PATCH_REDIRECT,
                        expect: site.expect,
                        from: 0,
                        to: 0,
                        call_owner: FerricStr::from_str(site.call.0),
                        call_name: FerricStr::from_str(site.call.1),
                        call_descriptor: FerricStr::from_str(site.call.2),
                        to_owner: FerricStr::from_str(chunk_cache::TARGET),
                        to_name: FerricStr::from_str(site.to.0),
                        to_descriptor: FerricStr::from_str(site.to.1),
                    };
                    unsafe {
                        (table.register_patch)(
                            handle,
                            FerricStr::from_str(site.method.0),
                            FerricStr::from_str(site.method.1),
                            FerricStr::from_str(site.method.2),
                            &p as *const RawPatch as *const c_void,
                        )
                    }
                })
                .collect();
            if rcs.iter().any(|&rc| rc != API_OK) {
                ferric_log(&format!("knox-ferric: chunk cache: redirect not registered (jar rc {jar}, patches rc {rcs:?})"));
                *chunk_cache::INIT_FAILED_AT.lock().unwrap_or_else(|e| e.into_inner()) = "register";
                chunk_cache::configure(false, false);
            }
        }
        // Wall 0o (`fast_save.rs`, `java/knox/ferric/FastSave.java`): warm work-stealing parallel
        // `ServerMap.SaveAll()` inside `ServerMap.QueuedSaveAll(Z)V`.
        if fsave {
            let rcs: Vec<i32> = fast_save::SITES
                .iter()
                .map(|site| {
                    if jar != API_OK {
                        return jar;
                    }
                    if !entity_hook::redirect_descriptor_fits(site.call.0, site.call.2, site.to.1) {
                        return -1;
                    }
                    let p = RawPatch {
                        kind: PATCH_REDIRECT,
                        expect: site.expect,
                        from: 0,
                        to: 0,
                        call_owner: FerricStr::from_str(site.call.0),
                        call_name: FerricStr::from_str(site.call.1),
                        call_descriptor: FerricStr::from_str(site.call.2),
                        to_owner: FerricStr::from_str(fast_save::TARGET),
                        to_name: FerricStr::from_str(site.to.0),
                        to_descriptor: FerricStr::from_str(site.to.1),
                    };
                    unsafe {
                        (table.register_patch)(
                            handle,
                            FerricStr::from_str(site.method.0),
                            FerricStr::from_str(site.method.1),
                            FerricStr::from_str(site.method.2),
                            &p as *const RawPatch as *const c_void,
                        )
                    }
                })
                .collect();
            if rcs.iter().any(|&rc| rc != API_OK) {
                ferric_log(&format!("knox-ferric: fast save: redirect not registered (jar rc {jar}, patches rc {rcs:?})"));
                *fast_save::INIT_FAILED_AT.lock().unwrap_or_else(|e| e.into_inner()) = "register";
                fast_save::configure(false, false);
            }
        }
        // Wall 0p (`parallel_packer.rs`, `java/knox/ferric/ParallelPacker.java`): multi-core
        // work-stealing `NetworkZombiePacker.postupdate` + same-tick `ZombiePacket` Wire Arena.
        if ppacker {
            let rcs: Vec<i32> = parallel_packer::SITES
                .iter()
                .map(|site| {
                    if jar != API_OK {
                        return jar;
                    }
                    if !entity_hook::redirect_descriptor_fits(site.call.0, site.call.2, site.to.1) {
                        return -1;
                    }
                    let p = RawPatch {
                        kind: PATCH_REDIRECT,
                        expect: site.expect,
                        from: 0,
                        to: 0,
                        call_owner: FerricStr::from_str(site.call.0),
                        call_name: FerricStr::from_str(site.call.1),
                        call_descriptor: FerricStr::from_str(site.call.2),
                        to_owner: FerricStr::from_str(parallel_packer::TARGET),
                        to_name: FerricStr::from_str(site.to.0),
                        to_descriptor: FerricStr::from_str(site.to.1),
                    };
                    unsafe {
                        (table.register_patch)(
                            handle,
                            FerricStr::from_str(site.method.0),
                            FerricStr::from_str(site.method.1),
                            FerricStr::from_str(site.method.2),
                            &p as *const RawPatch as *const c_void,
                        )
                    }
                })
                .collect();
            if rcs.iter().any(|&rc| rc != API_OK) {
                ferric_log(&format!("knox-ferric: parallel packer: redirect not registered (jar rc {jar}, patches rc {rcs:?})"));
                *parallel_packer::INIT_FAILED_AT.lock().unwrap_or_else(|e| e.into_inner()) = "register";
                parallel_packer::configure(false, false);
            }
        }
        // Wall 0q (`fast_zombie_ingest.rs`, `java/knox/ferric/FastZombieIngest.java`): zero-alloc
        // `NetworkZombieVariables.setBooleanVariables` + identity-cached `setSpeedTypeFromWalkType`.
        if fzingest {
            let rcs: Vec<i32> = fast_zombie_ingest::SITES
                .iter()
                .map(|site| {
                    if jar != API_OK {
                        return jar;
                    }
                    if !fast_zombie_ingest::descriptor_fits(site) {
                        return -1;
                    }
                    let p = RawPatch {
                        kind: PATCH_REDIRECT,
                        expect: site.expect,
                        from: 0,
                        to: 0,
                        call_owner: FerricStr::from_str(site.call.0),
                        call_name: FerricStr::from_str(site.call.1),
                        call_descriptor: FerricStr::from_str(site.call.2),
                        to_owner: FerricStr::from_str(fast_zombie_ingest::TARGET),
                        to_name: FerricStr::from_str(site.to.0),
                        to_descriptor: FerricStr::from_str(site.to.1),
                    };
                    unsafe {
                        (table.register_patch)(
                            handle,
                            FerricStr::from_str(site.method.0),
                            FerricStr::from_str(site.method.1),
                            FerricStr::from_str(site.method.2),
                            &p as *const RawPatch as *const c_void,
                        )
                    }
                })
                .collect();
            if rcs.iter().any(|&rc| rc != API_OK) {
                ferric_log(&format!("knox-ferric: fast zombie ingest: redirect not registered (jar rc {jar}, patches rc {rcs:?})"));
                *fast_zombie_ingest::INIT_FAILED_AT.lock().unwrap_or_else(|e| e.into_inner()) = "register";
                fast_zombie_ingest::configure(false, false);
            }
        }
        // Walls 0i and 0j (`scan_fixes.rs`): one redirect each; one that does not register leaves
        // its call stock.
        if scans {
            let rcs: Vec<i32> = scan_fixes::SITES
                .iter()
                .map(|site| {
                    if jar != API_OK {
                        return jar;
                    }
                    if !scan_fixes::fits(site) {
                        return -1;
                    }
                    let p = RawPatch {
                        kind: PATCH_REDIRECT,
                        expect: site.expect,
                        from: 0,
                        to: 0,
                        call_owner: FerricStr::from_str(site.call.0),
                        call_name: FerricStr::from_str(site.call.1),
                        call_descriptor: FerricStr::from_str(site.call.2),
                        to_owner: FerricStr::from_str(site.to.0),
                        to_name: FerricStr::from_str(site.to.1),
                        to_descriptor: FerricStr::from_str(site.to.2),
                    };
                    unsafe {
                        (table.register_patch)(
                            handle,
                            FerricStr::from_str(site.method.0),
                            FerricStr::from_str(site.method.1),
                            FerricStr::from_str(site.method.2),
                            &p as *const RawPatch as *const c_void,
                        )
                    }
                })
                .collect();
            if rcs.iter().any(|&rc| rc != API_OK) {
                ferric_log(&format!("knox-ferric: scan fixes: not every redirect registered (jar rc {jar}, patches rc {rcs:?})"));
                *scan_fixes::INIT_FAILED_AT.lock().unwrap_or_else(|e| e.into_inner()) = "register";
            }
            if jar != API_OK {
                scan_fixes::configure(false, false, false, false, false, false);
            }
        }
        if animal_hook::ON.load(Ordering::Relaxed)
            && reg("zombie/characters/animals/IsoAnimal", "updateLOS", "()V", animal_hook::on_update_los).is_err()
        {
            animal_hook::configure(false, false, animal_hook::radius(), animal_hook::margin());
            ferric_log("knox-ferric: IsoAnimal.updateLOS hook not registered; animal filter off");
        }
        ferric_log(&format!(
            "knox-ferric initialized: zombies={hordes_to_seed}, players={players_to_seed}, takeover={takeover}, sim={run_sim}, merge_cells={}, los_grid={} (verify={}, half={}, margin={})",
            MERGE_CELLS.load(Ordering::Relaxed),
            los_hook::GRID_ON.load(Ordering::Relaxed),
            los_hook::VERIFY.load(Ordering::Relaxed),
            los_hook::half(),
            los_hook::margin(),
        ));
        0
    }))
    .unwrap_or(4)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bench_switches_are_off_unless_set() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |k: &str| pairs.iter().find(|(n, _)| *n == k).map(|(_, v)| v.to_string())
        };
        // No KNOX_FERRIC_* set: stock population, no sim (the release default).
        assert_eq!(bench_switches(env(&[])), (false, false));
        assert_eq!(bench_switches(env(&[("KNOX_FERRIC_SIM", "1")])), (true, false));
        assert_eq!(bench_switches(env(&[("KNOX_FERRIC_TAKEOVER", "1")])), (false, true));
        assert_eq!(bench_switches(env(&[("KNOX_FERRIC_SIM", "1"), ("KNOX_FERRIC_TAKEOVER", "2")])), (true, true));
        // What every launcher sets, and what is not a number, are off.
        assert_eq!(bench_switches(env(&[("KNOX_FERRIC_SIM", "0"), ("KNOX_FERRIC_TAKEOVER", "0")])), (false, false));
        assert_eq!(bench_switches(env(&[("KNOX_FERRIC_SIM", "yes"), ("KNOX_FERRIC_TAKEOVER", "")])), (false, false));
        // Control: the rule before 2026-11-29 (unset means 1) turns both on with nothing set.
        let old = |k: &str| env(&[])(k).and_then(|s| s.parse::<u64>().ok()).unwrap_or(1) != 0;
        assert!(old("KNOX_FERRIC_SIM") && old("KNOX_FERRIC_TAKEOVER"));
        // The init path reads the switches only through bench_switches.
        let src = include_str!("lib.rs");
        assert!(!src.contains(concat!("env_u64(\"KNOX_FERRIC_", "SIM\"")));
        assert!(!src.contains(concat!("env_u64(\"KNOX_FERRIC_", "TAKEOVER\"")));
    }

    #[test]
    fn profiled_slots_are_unique_and_the_los_slot_is_update_los() {
        assert_eq!(PROFILED[LOS_SLOT].0, "player_los");
        assert_eq!(PROFILED[LOS_SLOT].2, "updateLOS");
        for (i, a) in PROFILED.iter().enumerate() {
            for b in &PROFILED[i + 1..] {
                assert_ne!(a.0, b.0, "duplicate profile name");
                assert_ne!((a.1, a.2, a.3), (b.1, b.2, b.3), "method profiled twice");
            }
        }
    }
}
