//! `knox-client`: the Knox client mod (ferric ABI 4), B2 of THE PROGRAM.
//!
//! It shows Knox-authoritative zombies in a Project Zomboid 42.22.2 multiplayer client. knox-ferric
//! on the server (`KNOX_FERRIC_KNOX_ZOMBIES=N`) steps a small knox-sim herd around the first player
//! and sends a UDP snapshot every server tick (`crates/knox-ferric/src/zombie_wire.rs`, included
//! here by path). This mod:
//!
//! - receives them on a thread of its own, saying hello every second
//!   (`KNOX_CLIENT_ZOMBIE_SERVER`, default `127.0.0.1:27443`);
//! - **drives** (`KNOX_CLIENT_ZOMBIE_DRIVE`, default 1): after each `IngameState.update`, it
//!   creates a client `IsoZombie` for each Knox zombie (`VirtualZombieManager.createRealZombieAlways`,
//!   then `NetworkZombieSimulator.becomeRemote`, so the client runs no AI of its own for it). It
//!   then puts each one at Knox's latest position, and removes zombies Knox no longer sends;
//! - **observes** (always, when `KNOX_CLIENT_ZOMBIE_LOG` names a file): before each
//!   `IngameState.update` following a newly applied snapshot, it logs every zombie in the client's
//!   zombie list within 80 tiles of the player, with the snapshot's seq. That is what the
//!   previous frame rendered.
//!
//! The judge (`tools/b2_judge.py`) matches the observed zombies against the server's log of
//! Knox's positions. With the driver off, the observer still runs, and the judge must fail.
//!
//! Log lines: `snap <seq> <client unix ms> <zombies in it>` when a snapshot is first applied (or,
//! with the driver off, first received); `obs <seq> <client unix ms> <online id> <x> <y> <z> <ours>`;
//! `me <seq> <client unix ms> <x> <y> <z>`, the local player, once per observed snapshot.
//!
//! Edges (with the driver on and a log): what the client's own world shows on a door or window
//! edge a Knox zombie uses. `edge <seq> <client unix ms> <knox id> <x> <y> <z> <N|W> <tag> <kind>
//! <state>`: tag `cross` when a shown zombie's square changes across that edge (`diagA`/`diagB`
//! for the two ways round a diagonal step), `thump` for each door or window on the square edges
//! of a zombie Knox says is thumping (again only when its state changes, or after a second).
//! Kind and state: `window intact|smashed|open|destroyed`, `door closed|open|destroyed`, `none -`
//! (a destroyed door is removed), `thumpable -`, `unread -`. The breach judge
//! (`tools/breach_judge.py`) needs every crossing of a door or window edge to read passable.
//!
//! Knockdowns (`KNOX_CLIENT_KNOCKDOWN`, default 1; physics step 2): when Knox's state for a shown
//! zombie turns 7 (down: its ragdoll is falling, lying or getting up), the mod calls the game's
//! own `IsoZombie.knockDown(false)`; when it leaves 7, `setKnockedDown(false)`. Lines: `rldown
//! <seq> <client ms> <knox id> <on 1|0>` and `rlup ...` at those moments, then `rl <seq> <client
//! ms> <knox id> <knox state> <client action state> <knocked down 0|1> <on floor 0|1>` every
//! applied snapshot while it is down and for 6 s after. The judge (`tools/b2_down_judge.py`)
//! needs the client's own zombie on the floor while Knox has it down and off it after.

#[allow(dead_code)]
#[path = "../../knox-ferric/src/jni.rs"]
mod jni;
#[allow(dead_code)]
#[path = "../../knox-ferric/src/zombie_wire.rs"]
mod zombie_wire;
#[allow(dead_code)]
#[path = "../../knox-ferric/src/edge_probe.rs"]
mod edge_probe;

use core::ffi::c_void;
use std::collections::HashMap;
use std::io::Write;
use std::net::UdpSocket;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use jni::{Env, JObject, JValue, MethodId};
use zombie_wire::{MAGIC_HELLO, VERSION, Zombie, decode};

const ABI_VERSION: u32 = 4;
const API_OK: i32 = 0;
const HOOK_OK: i32 = 0;
const HOOK_THROWN: i32 = 1;
const HOOK_PANICKED: i32 = 2;
const REGISTER_EXACT: u32 = 0;
const LOG_INFO: u32 = 2;
const TAG_VOID: u8 = b'V';
/// Zombies observed farther than this from the player are not logged.
const OBSERVE_RADIUS: f32 = 80.0;
/// Client zombies created per frame at most.
const CREATE_PER_FRAME: usize = 4;
/// Knox's zombie state for thumping a door, window or wall (`knox_sim::ZSTATE_THUMPING`).
const THUMPING: u8 = 4;
/// Knox's zombie state for knocked down, its ragdoll falling, lying or getting up
/// (`knox_sim::ZSTATE_RAGDOLL_DOWN`).
const DOWN: u8 = 7;
/// After a zombie gets up, its `rl` lines go on this long (client ms).
const DOWN_TAIL_MS: u64 = 6_000;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct FerricStr {
    pub ptr: *const u8,
    pub len: usize,
}

impl FerricStr {
    fn from_str(s: &str) -> Self {
        Self { ptr: s.as_ptr(), len: s.len() }
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct RawValue {
    pub tag: u8,
    pub bits: u64,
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
        let none = FerricStr { ptr: core::ptr::null(), len: 0 };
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

type HookCallback = unsafe extern "C" fn(user: *mut c_void, call: *mut RawCall, ret: *mut RawValue) -> i32;
type ShutdownCallback = unsafe extern "C" fn(user: *mut c_void);
type ObserverSlowCallback = unsafe extern "C" fn(user: *mut c_void, values: *const RawValue, count: u32);

/// ferric's ABI 4 table, the same layout knox-ferric declares.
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
    pub call_get_arg: unsafe extern "C" fn(call: *mut RawCall, index: u32, out: *mut RawValue) -> i32,
    pub call_set_arg: unsafe extern "C" fn(call: *mut RawCall, index: u32, value: RawValue) -> i32,
    pub call_proceed: unsafe extern "C" fn(call: *mut RawCall, out: *mut RawValue) -> i32,
    pub add_class_path_jar: unsafe extern "C" fn(mod_handle: *mut c_void, file_name: FerricStr) -> i32,
    pub on_vm_death: unsafe extern "C" fn(mod_handle: *mut c_void, callback: ShutdownCallback, user: *mut c_void) -> i32,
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
    pub register_patch: unsafe extern "C" fn(
        mod_handle: *mut c_void,
        class: FerricStr,
        method: FerricStr,
        descriptor: FerricStr,
        patch: *const c_void,
    ) -> i32,
}

static API: AtomicPtr<FerricApi> = AtomicPtr::new(core::ptr::null_mut());
static DRIVE: AtomicBool = AtomicBool::new(true);
/// Knockdowns (`KNOX_CLIENT_KNOCKDOWN`, default 1): a Knox zombie whose state turns 7 is knocked
/// down with the game's own `IsoZombie.knockDown`, and let up when Knox's state leaves 7. 0 is
/// the control: the `rl` lines are still written, and the judge must fail.
static KNOCKDOWN: AtomicBool = AtomicBool::new(true);
static RECEIVED: AtomicU64 = AtomicU64::new(0);
static FRAMES: AtomicU64 = AtomicU64::new(0);

fn log(msg: &str) {
    if let Some(api) = unsafe { API.load(Ordering::Acquire).as_ref() } {
        unsafe { (api.log)(LOG_INFO, FerricStr::from_str(msg)) };
    }
}

fn unix_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

/// The newest snapshot the receiver thread has.
#[derive(Default)]
struct Latest {
    seq: u32,
    zombies: Vec<Zombie>,
}

/// Game members the mod uses, resolved once on the game thread.
struct Ids {
    player_class: JObject,
    player_get_instance: MethodId,
    get_x: MethodId,
    get_y: MethodId,
    get_z: MethodId,
    world_class: JObject,
    world_instance: jni::FieldId,
    world_current_cell: jni::FieldId,
    cell_get_zombie_list: MethodId,
    cell_get_grid_square: MethodId,
    list_size: MethodId,
    list_get: MethodId,
    list_clear: MethodId,
    list_add: MethodId,
    vzm_class: JObject,
    vzm_instance: jni::FieldId,
    vzm_choices: jni::FieldId,
    vzm_create: MethodId,
    vzm_remove: MethodId,
    dir_n: JObject,
    sim_class: JObject,
    sim_get_instance: MethodId,
    sim_become_remote: MethodId,
    set_x: MethodId,
    set_y: MethodId,
    set_z: MethodId,
    set_next_x: MethodId,
    set_next_y: MethodId,
    set_last_x: MethodId,
    set_last_y: MethodId,
    set_last_z: MethodId,
    set_current: MethodId,
    set_direction_angle: MethodId,
    zombie_online_id: MethodId,
    zombie_get_ai: MethodId,
    /// Knockdowns (may be null: then no knockdown is shown and the `rl` lines say `unread`).
    zombie_knock_down: MethodId,
    set_knocked_down: MethodId,
    is_knocked_down: MethodId,
    is_on_floor: MethodId,
    action_state_name: MethodId,
    /// `IsoZombie.lastRemoteUpdate`: milliseconds since the server last spoke about a remote
    /// zombie; the client removes it past 5,000 (and past 800 in its death animation).
    zombie_last_remote_update: jni::FieldId,
    ai_target_x: jni::FieldId,
    ai_target_y: jni::FieldId,
    ai_target_z: jni::FieldId,
}

/// One Knox zombie shown in the client: its `IsoZombie` (a global reference) and its square.
struct Shown {
    zombie: JObject,
    square: (i32, i32, i32),
    /// Knox's state for it in the last snapshot applied.
    knox_state: u8,
    /// Client ms it last went down (0: never).
    down_ms: u64,
}

struct State {
    ids: Option<Ids>,
    ids_failed: bool,
    shown: HashMap<u32, Shown>,
    applied_seq: u32,
    observed_seq: u32,
    log: Option<std::io::BufWriter<std::fs::File>>,
    created: u64,
    removed: u64,
    create_failed: u64,
    zombies: Vec<Zombie>,
    edges: Option<edge_probe::EdgeIds>,
    edges_failed: bool,
    /// Last thump line per edge: (label, client ms).
    thump_seen: HashMap<(i32, i32, i32, bool), (&'static str, u64)>,
    crossings: u64,
    crossings_closed: u64,
}

// SAFETY: the global references and IDs are only used on the game thread that holds the lock.
unsafe impl Send for State {}

static STATE: Mutex<Option<State>> = Mutex::new(None);
static LATEST: Mutex<Option<Arc<Mutex<Latest>>>> = Mutex::new(None);

/// # Safety
/// `env` must be the calling thread's `JNIEnv`, with no exception pending.
unsafe fn resolve(env: Env) -> Option<Ids> {
    unsafe {
        let player = env.load_class(c"zombie.characters.IsoPlayer");
        let world = env.load_class(c"zombie.iso.IsoWorld");
        let cell = env.load_class(c"zombie.iso.IsoCell");
        let list = env.load_class(c"java.util.ArrayList");
        let vzm = env.load_class(c"zombie.VirtualZombieManager");
        let dirs = env.load_class(c"zombie.iso.IsoDirections");
        let sim = env.load_class(c"zombie.popman.NetworkZombieSimulator");
        let zombie = env.load_class(c"zombie.characters.IsoZombie");
        let ai = env.load_class(c"zombie.characters.NetworkZombieAI");
        if [player, world, cell, list, vzm, dirs, sim, zombie, ai].iter().any(|c| c.is_null()) {
            env.take_exception();
            return None;
        }
        let dir_n_field = env.get_static_field_id(dirs, c"N", c"Lzombie/iso/IsoDirections;");
        let dir_n_local = if dir_n_field.is_null() { core::ptr::null_mut() } else { env.get_static_object_field(dirs, dir_n_field) };
        let dir_n = if dir_n_local.is_null() { core::ptr::null_mut() } else { env.new_global_ref(dir_n_local) };
        let ids = Ids {
            player_class: player,
            player_get_instance: env.get_static_method_id(player, c"getInstance", c"()Lzombie/characters/IsoPlayer;"),
            get_x: env.get_method_id(player, c"getX", c"()F"),
            get_y: env.get_method_id(player, c"getY", c"()F"),
            get_z: env.get_method_id(player, c"getZ", c"()F"),
            world_class: world,
            world_instance: env.get_static_field_id(world, c"instance", c"Lzombie/iso/IsoWorld;"),
            world_current_cell: env.get_field_id(world, c"currentCell", c"Lzombie/iso/IsoCell;"),
            cell_get_zombie_list: env.get_method_id(cell, c"getZombieList", c"()Ljava/util/ArrayList;"),
            cell_get_grid_square: env.get_method_id(cell, c"getGridSquare", c"(III)Lzombie/iso/IsoGridSquare;"),
            list_size: env.get_method_id(list, c"size", c"()I"),
            list_get: env.get_method_id(list, c"get", c"(I)Ljava/lang/Object;"),
            list_clear: env.get_method_id(list, c"clear", c"()V"),
            list_add: env.get_method_id(list, c"add", c"(Ljava/lang/Object;)Z"),
            vzm_class: vzm,
            vzm_instance: env.get_static_field_id(vzm, c"instance", c"Lzombie/VirtualZombieManager;"),
            vzm_choices: env.get_field_id(vzm, c"choices", c"Ljava/util/ArrayList;"),
            vzm_create: env.get_method_id(
                vzm,
                c"createRealZombieAlways",
                c"(Lzombie/iso/IsoDirections;Z)Lzombie/characters/IsoZombie;",
            ),
            vzm_remove: env.get_method_id(vzm, c"removeZombieFromWorld", c"(Lzombie/characters/IsoZombie;)Z"),
            dir_n,
            sim_class: sim,
            sim_get_instance: env.get_static_method_id(sim, c"getInstance", c"()Lzombie/popman/NetworkZombieSimulator;"),
            sim_become_remote: env.get_method_id(sim, c"becomeRemote", c"(Lzombie/characters/IsoZombie;)V"),
            set_x: env.get_method_id(zombie, c"setX", c"(F)F"),
            set_y: env.get_method_id(zombie, c"setY", c"(F)F"),
            set_z: env.get_method_id(zombie, c"setZ", c"(F)F"),
            set_next_x: env.get_method_id(zombie, c"setNextX", c"(F)F"),
            set_next_y: env.get_method_id(zombie, c"setNextY", c"(F)F"),
            set_last_x: env.get_method_id(zombie, c"setLastX", c"(F)F"),
            set_last_y: env.get_method_id(zombie, c"setLastY", c"(F)F"),
            set_last_z: env.get_method_id(zombie, c"setLastZ", c"(F)F"),
            set_current: env.get_method_id(zombie, c"setCurrent", c"(Lzombie/iso/IsoGridSquare;)V"),
            set_direction_angle: env.get_method_id(zombie, c"setDirectionAngle", c"(F)V"),
            zombie_online_id: env.get_method_id(zombie, c"getOnlineID", c"()S"),
            zombie_get_ai: env.get_method_id(zombie, c"getNetworkCharacterAI", c"()Lzombie/characters/NetworkZombieAI;"),
            zombie_knock_down: env.get_method_id(zombie, c"knockDown", c"(Z)V"),
            set_knocked_down: env.get_method_id(zombie, c"setKnockedDown", c"(Z)V"),
            is_knocked_down: env.get_method_id(zombie, c"isKnockedDown", c"()Z"),
            is_on_floor: env.get_method_id(zombie, c"isOnFloor", c"()Z"),
            action_state_name: env.get_method_id(zombie, c"getCurrentActionContextStateName", c"()Ljava/lang/String;"),
            zombie_last_remote_update: env.get_field_id(zombie, c"lastRemoteUpdate", c"S"),
            ai_target_x: env.get_field_id(ai, c"targetX", c"F"),
            ai_target_y: env.get_field_id(ai, c"targetY", c"F"),
            ai_target_z: env.get_field_id(ai, c"targetZ", c"I"),
        };
        for c in [cell, list, dirs, zombie, ai] {
            env.delete_global_ref(c);
        }
        if [ids.zombie_knock_down, ids.set_knocked_down, ids.is_knocked_down, ids.is_on_floor, ids.action_state_name].iter().any(|m| m.is_null()) {
            env.take_exception();
            log("knox-client: a knockdown method was not found; knockdowns are not shown");
        }
        let any_null = [
            ids.player_get_instance,
            ids.get_x,
            ids.get_y,
            ids.get_z,
            ids.cell_get_zombie_list,
            ids.cell_get_grid_square,
            ids.list_size,
            ids.list_get,
            ids.list_clear,
            ids.list_add,
            ids.vzm_create,
            ids.vzm_remove,
            ids.sim_get_instance,
            ids.sim_become_remote,
            ids.set_x,
            ids.set_y,
            ids.set_z,
            ids.set_next_x,
            ids.set_next_y,
            ids.set_last_x,
            ids.set_last_y,
            ids.set_last_z,
            ids.set_current,
            ids.set_direction_angle,
            ids.zombie_online_id,
            ids.zombie_get_ai,
        ]
        .iter()
        .any(|m| m.is_null())
            || [
                ids.world_instance,
                ids.world_current_cell,
                ids.vzm_instance,
                ids.vzm_choices,
                ids.ai_target_x,
                ids.ai_target_y,
                ids.ai_target_z,
                ids.zombie_last_remote_update,
            ]
                .iter()
                .any(|f| f.is_null())
            || ids.dir_n.is_null();
        if env.take_exception() || any_null {
            return None;
        }
        Some(ids)
    }
}

/// The client's cell, or null (a local reference).
unsafe fn current_cell(env: Env, ids: &Ids) -> JObject {
    unsafe {
        let w = env.get_static_object_field(ids.world_class, ids.world_instance);
        if w.is_null() || env.take_exception() {
            return core::ptr::null_mut();
        }
        let c = env.get_object_field(w, ids.world_current_cell);
        env.delete_local_ref(w);
        if env.take_exception() { core::ptr::null_mut() } else { c }
    }
}

/// The local player's position, if there is one.
unsafe fn player_pos(env: Env, ids: &Ids) -> Option<(f32, f32, f32)> {
    unsafe {
        let p = env.call_static_object(ids.player_class, ids.player_get_instance, &[]);
        if p.is_null() || env.take_exception() {
            return None;
        }
        let r = (env.call_float(p, ids.get_x, &[]), env.call_float(p, ids.get_y, &[]), env.call_float(p, ids.get_z, &[]));
        env.delete_local_ref(p);
        if env.take_exception() { None } else { Some(r) }
    }
}

/// Logs what the client shows: every zombie within `OBSERVE_RADIUS` of the player.
unsafe fn observe(env: Env, st: &mut State, seq: u32) {
    let Some(ids) = st.ids.as_ref() else {
        return;
    };
    unsafe {
        let Some((px, py, pz)) = player_pos(env, ids) else {
            return;
        };
        if let Some(l) = st.log.as_mut() {
            let _ = writeln!(l, "me {seq} {} {px:.4} {py:.4} {pz:.2}", unix_ms());
        }
        let cell = current_cell(env, ids);
        if cell.is_null() {
            return;
        }
        let list = env.call_object(cell, ids.cell_get_zombie_list, &[]);
        env.delete_local_ref(cell);
        if list.is_null() || env.take_exception() {
            return;
        }
        let ms = unix_ms();
        let n = env.call_int(list, ids.list_size, &[]);
        for i in 0..n.max(0) {
            let z = env.call_object(list, ids.list_get, &[JValue { i }]);
            if z.is_null() || env.take_exception() {
                continue;
            }
            let (x, y, zz) = (env.call_float(z, ids.get_x, &[]), env.call_float(z, ids.get_y, &[]), env.call_float(z, ids.get_z, &[]));
            let oid = env.call_short(z, ids.zombie_online_id, &[]);
            let ours = st.shown.values().any(|s| env.is_same_object(s.zombie, z));
            env.delete_local_ref(z);
            if env.take_exception() {
                continue;
            }
            if (x - px).hypot(y - py) <= OBSERVE_RADIUS
                && let Some(l) = st.log.as_mut()
            {
                let _ = writeln!(l, "obs {seq} {ms} {oid} {x:.4} {y:.4} {zz:.2} {}", ours as u8);
            }
        }
        env.delete_local_ref(list);
    }
}

/// Puts a shown zombie at Knox's position.
unsafe fn place(env: Env, ids: &Ids, cell: JObject, s: &mut Shown, k: &Zombie) {
    unsafe {
        let z = s.zombie;
        let (x, y, zf) = (k.x, k.y, k.z as f32);
        for (m, v) in [
            (ids.set_x, x),
            (ids.set_y, y),
            (ids.set_z, zf),
            (ids.set_next_x, x),
            (ids.set_next_y, y),
            (ids.set_last_x, x),
            (ids.set_last_y, y),
            (ids.set_last_z, zf),
        ] {
            env.call_float(z, m, &[JValue { f: v }]);
        }
        if k.state != DOWN {
            env.call_void(z, ids.set_direction_angle, &[JValue { f: k.heading.to_degrees() }]);
        }
        // Knox's snapshot is this zombie's remote update, as a server ZombiePacket would be.
        env.set_short_field(z, ids.zombie_last_remote_update, 0);
        let ai = env.call_object(z, ids.zombie_get_ai, &[]);
        if !ai.is_null() && !env.take_exception() {
            env.set_float_field(ai, ids.ai_target_x, x);
            env.set_float_field(ai, ids.ai_target_y, y);
            env.set_int_field(ai, ids.ai_target_z, k.z as i32);
            env.delete_local_ref(ai);
        }
        let sq = (x.floor() as i32, y.floor() as i32, k.z as i32);
        if sq != s.square {
            let g = env.call_object(cell, ids.cell_get_grid_square, &[JValue { i: sq.0 }, JValue { i: sq.1 }, JValue { i: sq.2 }]);
            if !g.is_null() && !env.take_exception() {
                env.call_void(z, ids.set_current, &[JValue { l: g }]);
                env.delete_local_ref(g);
                s.square = sq;
            }
        }
        env.take_exception();
    }
}

/// What the client's own zombie shows about being down: `<action state> <knocked down 0|1> <on
/// floor 0|1>` (the game's `getCurrentActionContextStateName`, `isKnockedDown`, `isOnFloor`), or
/// `unread - -` when a method is missing.
unsafe fn read_down(env: Env, ids: &Ids, z: JObject) -> String {
    unsafe {
        if [ids.action_state_name, ids.is_knocked_down, ids.is_on_floor].iter().any(|m| m.is_null()) {
            return "unread - -".into();
        }
        let js = env.call_object(z, ids.action_state_name, &[]);
        let name = if env.take_exception() { None } else { env.string_utf(js) };
        if !js.is_null() {
            env.delete_local_ref(js);
        }
        let kd = env.call_boolean(z, ids.is_knocked_down, &[]);
        let fl = env.call_boolean(z, ids.is_on_floor, &[]);
        env.take_exception();
        let name = name.unwrap_or_else(|| "none".into()).replace(char::is_whitespace, "_");
        format!("{name} {} {}", kd as u8, fl as u8)
    }
}

/// Creates a client zombie for Knox zombie `k`, if its square is loaded.
unsafe fn create(env: Env, ids: &Ids, cell: JObject, k: &Zombie) -> Option<Shown> {
    unsafe {
        let sq = (k.x.floor() as i32, k.y.floor() as i32, k.z as i32);
        let g = env.call_object(cell, ids.cell_get_grid_square, &[JValue { i: sq.0 }, JValue { i: sq.1 }, JValue { i: sq.2 }]);
        if g.is_null() || env.take_exception() {
            return None;
        }
        let vzm = env.get_static_object_field(ids.vzm_class, ids.vzm_instance);
        if vzm.is_null() || env.take_exception() {
            env.delete_local_ref(g);
            return None;
        }
        let choices = env.get_object_field(vzm, ids.vzm_choices);
        let mut out = None;
        if !choices.is_null() && !env.take_exception() {
            env.call_void(choices, ids.list_clear, &[]);
            env.call_boolean(choices, ids.list_add, &[JValue { l: g }]);
            let z = env.call_object(vzm, ids.vzm_create, &[JValue { l: ids.dir_n }, JValue { z: 0 }]);
            if !z.is_null() && !env.take_exception() {
                let sim = env.call_static_object(ids.sim_class, ids.sim_get_instance, &[]);
                if !sim.is_null() && !env.take_exception() {
                    env.call_void(sim, ids.sim_become_remote, &[JValue { l: z }]);
                    env.take_exception();
                    env.delete_local_ref(sim);
                }
                let gz = env.new_global_ref(z);
                env.delete_local_ref(z);
                let mut s = Shown { zombie: gz, square: (i32::MIN, 0, 0), knox_state: k.state, down_ms: 0 };
                place(env, ids, cell, &mut s, k);
                out = Some(s);
            }
            env.delete_local_ref(choices);
        }
        env.take_exception();
        env.delete_local_ref(vzm);
        env.delete_local_ref(g);
        out
    }
}

/// Where a shown zombie's square changed: the door or window edges between, as the client shows
/// them. One line per edge with a door or window object (crossing an empty edge says nothing).
struct EdgeLog<'a> {
    edges: &'a edge_probe::EdgeIds,
    log: &'a mut std::io::BufWriter<std::fs::File>,
    seq: u32,
    ms: u64,
}

impl EdgeLog<'_> {
    /// The edge a cardinal step from `a` to `b` crosses: (x, y, north).
    fn between(a: (i32, i32), b: (i32, i32)) -> (i32, i32, bool) {
        if a.1 == b.1 { (a.0.max(b.0), a.1, false) } else { (a.0, a.1.max(b.1), true) }
    }

    /// Logs the edge and says whether it was closed (a door or window a walker cannot pass).
    unsafe fn line(&mut self, env: Env, id: u32, e: (i32, i32, bool), z: i32, tag: &str) -> Option<edge_probe::EdgeObj> {
        let got = unsafe { self.edges.look(env, e.0, e.1, z, e.2) };
        let label = got.map_or("unread -", edge_probe::EdgeObj::label);
        let side = if e.2 { 'N' } else { 'W' };
        let _ = writeln!(self.log, "edge {} {} {id} {} {} {z} {side} {tag} {label}", self.seq, self.ms, e.0, e.1);
        got
    }

    /// The edges crossed going from square `from` to `to` (same floor, at most one tile each way).
    /// Returns (crossings logged, crossings through a closed door or window).
    unsafe fn crossing(&mut self, env: Env, id: u32, from: (i32, i32, i32), to: (i32, i32, i32)) -> (u64, u64) {
        let (dx, dy) = (to.0 - from.0, to.1 - from.1);
        if from.0 == i32::MIN || from.2 != to.2 || dx.abs() > 1 || dy.abs() > 1 || (dx == 0 && dy == 0) {
            return (0, 0);
        }
        let (a, b, z) = ((from.0, from.1), (to.0, to.1), to.2);
        let closed = |o: Option<edge_probe::EdgeObj>| o.is_some_and(|o| !o.passable());
        unsafe {
            if dx == 0 || dy == 0 {
                let c = closed(self.line(env, id, Self::between(a, b), z, "cross"));
                return (1, c as u64);
            }
            // Diagonal: round by x first (A) or by y first (B); closed only if both ways are.
            let (ax, by) = ((b.0, a.1), (a.0, b.1));
            let way_a = closed(self.line(env, id, Self::between(a, ax), z, "diagA")) | closed(self.line(env, id, Self::between(ax, b), z, "diagA"));
            let way_b = closed(self.line(env, id, Self::between(a, by), z, "diagB")) | closed(self.line(env, id, Self::between(by, b), z, "diagB"));
            (1, (way_a && way_b) as u64)
        }
    }
}

/// Makes the shown zombies match Knox's latest snapshot.
unsafe fn drive(env: Env, st: &mut State, seq: u32) {
    let Some(ids) = st.ids.as_ref() else {
        return;
    };
    let ms = unix_ms();
    let mut edge_log = match (st.edges.as_ref(), st.log.as_mut()) {
        (Some(edges), Some(log)) => Some(EdgeLog { edges, log, seq, ms }),
        _ => None,
    };
    unsafe {
        let cell = current_cell(env, ids);
        if cell.is_null() {
            return;
        }
        let mut budget = CREATE_PER_FRAME;
        let mut rl_lines: Vec<String> = Vec::new();
        let knockdown = KNOCKDOWN.load(Ordering::Relaxed);
        for k in &st.zombies {
            match st.shown.get_mut(&k.id) {
                Some(s) => {
                    let from = s.square;
                    place(env, ids, cell, s, k);
                    if k.state != s.knox_state {
                        let usable = !ids.zombie_knock_down.is_null() && !ids.set_knocked_down.is_null();
                        if k.state == DOWN {
                            s.down_ms = ms;
                            if knockdown && usable {
                                env.call_void(s.zombie, ids.zombie_knock_down, &[JValue { z: 0 }]);
                                env.take_exception();
                            }
                            rl_lines.push(format!("rldown {seq} {ms} {} {knockdown}", k.id));
                        } else if s.knox_state == DOWN {
                            if knockdown && usable {
                                env.call_void(s.zombie, ids.set_knocked_down, &[JValue { z: 0 }]);
                                env.take_exception();
                            }
                            rl_lines.push(format!("rlup {seq} {ms} {} {knockdown}", k.id));
                        }
                        s.knox_state = k.state;
                    }
                    if s.down_ms > 0 && (k.state == DOWN || ms.saturating_sub(s.down_ms) < DOWN_TAIL_MS) {
                        rl_lines.push(format!("rl {seq} {ms} {} {} {}", k.id, k.state, read_down(env, ids, s.zombie)));
                    }
                    if let Some(el) = edge_log.as_mut() {
                        if s.square != from {
                            let (n, closed) = el.crossing(env, k.id, from, s.square);
                            st.crossings += n;
                            st.crossings_closed += closed;
                        }
                        if k.state == THUMPING {
                            let (x, y, z) = s.square;
                            for e in [(x, y, true), (x, y, false), (x + 1, y, false), (x, y + 1, true)] {
                                let got = el.edges.look(env, e.0, e.1, z, e.2);
                                let Some(obj) = got.filter(|o| *o != edge_probe::EdgeObj::Nothing) else {
                                    continue;
                                };
                                let label = obj.label();
                                let key = (e.0, e.1, z, e.2);
                                let due = st.thump_seen.get(&key).is_none_or(|(l, t)| *l != label || ms.saturating_sub(*t) >= 1_000);
                                if due {
                                    st.thump_seen.insert(key, (label, ms));
                                    let side = if e.2 { 'N' } else { 'W' };
                                    let _ = writeln!(el.log, "edge {seq} {ms} {} {} {} {z} {side} thump {label}", k.id, e.0, e.1);
                                }
                            }
                        }
                    }
                }
                None if budget > 0 => {
                    budget -= 1;
                    match create(env, ids, cell, k) {
                        Some(s) => {
                            st.created += 1;
                            st.shown.insert(k.id, s);
                        }
                        None => st.create_failed += 1,
                    }
                }
                None => {}
            }
        }
        if let Some(l) = st.log.as_mut() {
            for line in &rl_lines {
                let _ = writeln!(l, "{line}");
            }
        }
        let gone: Vec<u32> = st.shown.keys().copied().filter(|id| !st.zombies.iter().any(|k| k.id == *id)).collect();
        if !gone.is_empty() {
            let vzm = env.get_static_object_field(ids.vzm_class, ids.vzm_instance);
            for id in gone {
                if let Some(s) = st.shown.remove(&id) {
                    if !vzm.is_null() {
                        env.call_boolean(vzm, ids.vzm_remove, &[JValue { l: s.zombie }]);
                        env.take_exception();
                    }
                    env.delete_global_ref(s.zombie);
                    st.removed += 1;
                }
            }
            if !vzm.is_null() {
                env.delete_local_ref(vzm);
            }
        }
        env.delete_local_ref(cell);
    }
}

unsafe extern "C" fn on_update(_user: *mut c_void, call: *mut RawCall, ret: *mut RawValue) -> i32 {
    catch_unwind(AssertUnwindSafe(|| {
        let Some(api) = (unsafe { API.load(Ordering::Acquire).as_ref() }) else {
            return HOOK_PANICKED;
        };
        let mut info = CallInfo::empty();
        let env = if unsafe { (api.call_info)(call, &mut info) } == API_OK { Env::from_raw(info.env) } else { None };
        FRAMES.fetch_add(1, Ordering::Relaxed);
        // Before the update: what the last frame rendered, once per applied snapshot.
        if let Some(env) = env {
            let mut g = STATE.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(st) = g.as_mut() {
                if st.ids.is_none() && !st.ids_failed {
                    // SAFETY: the game thread, inside its own hook, no exception pending.
                    st.ids = unsafe { resolve(env) };
                    st.ids_failed = st.ids.is_none();
                    log(if st.ids_failed { "knox-client: game members not found; zombies off" } else { "knox-client: game members resolved" });
                }
                if st.edges.is_none() && !st.edges_failed && st.log.is_some() && DRIVE.load(Ordering::Relaxed) {
                    // SAFETY: as above.
                    st.edges = unsafe { edge_probe::EdgeIds::resolve(env) };
                    st.edges_failed = st.edges.is_none();
                    log(if st.edges_failed { "knox-client: door/window members not found; no edge lines" } else { "knox-client: edge lines on" });
                }
                if st.applied_seq != st.observed_seq && st.log.is_some() {
                    let seq = st.applied_seq;
                    // SAFETY: as above.
                    unsafe { observe(env, st, seq) };
                    st.observed_seq = seq;
                }
            }
        }
        let mut out = RawValue { tag: TAG_VOID, bits: 0 };
        let code = unsafe { (api.call_proceed)(call, &mut out) };
        // After the update: Knox's latest positions.
        if code == API_OK
            && let Some(env) = env
        {
            let latest = LATEST.lock().unwrap_or_else(|e| e.into_inner()).clone();
            let mut g = STATE.lock().unwrap_or_else(|e| e.into_inner());
            if let (Some(st), Some(latest)) = (g.as_mut(), latest) {
                let fresh = {
                    let l = latest.lock().unwrap_or_else(|e| e.into_inner());
                    if l.seq != st.applied_seq {
                        st.zombies.clear();
                        st.zombies.extend_from_slice(&l.zombies);
                        Some(l.seq)
                    } else {
                        None
                    }
                };
                if !st.ids_failed && st.ids.is_some() {
                    if DRIVE.load(Ordering::Relaxed) {
                        let seq = fresh.unwrap_or(st.applied_seq);
                        // SAFETY: the game thread, after the stock update returned.
                        unsafe { drive(env, st, seq) };
                    }
                    if let Some(seq) = fresh {
                        st.applied_seq = seq;
                        let n = st.zombies.len();
                        if let Some(l) = st.log.as_mut() {
                            let _ = writeln!(l, "snap {seq} {} {n}", unix_ms());
                            if seq % 20 == 0 {
                                let _ = l.flush();
                            }
                        }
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

/// Receives snapshots and says hello, on its own thread.
fn receiver(server: String, latest: Arc<Mutex<Latest>>) {
    let sock = match UdpSocket::bind(("0.0.0.0", 0)).and_then(|s| s.connect(&server).map(|_| s)) {
        Ok(s) => s,
        Err(e) => {
            log(&format!("knox-client: cannot reach {server}: {e}; no Knox zombies"));
            return;
        }
    };
    let _ = sock.set_read_timeout(Some(Duration::from_millis(200)));
    let mut hello = [0u8; 6];
    hello[..4].copy_from_slice(MAGIC_HELLO);
    hello[4..].copy_from_slice(&VERSION.to_le_bytes());
    let mut last_hello: Option<Instant> = None;
    let mut buf = vec![0u8; 65536];
    let mut zs = Vec::new();
    loop {
        if last_hello.is_none_or(|t| t.elapsed() >= Duration::from_secs(1)) {
            let _ = sock.send(&hello);
            last_hello = Some(Instant::now());
        }
        if let Ok(n) = sock.recv(&mut buf)
            && let Some((seq, _ms)) = decode(&buf[..n], &mut zs)
        {
            RECEIVED.fetch_add(1, Ordering::Relaxed);
            let mut l = latest.lock().unwrap_or_else(|e| e.into_inner());
            l.seq = seq;
            l.zombies.clear();
            l.zombies.extend_from_slice(&zs);
        }
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn ferric_mod_abi_version() -> u32 {
    ABI_VERSION
}

/// # Safety
/// Called by ferric once, with its API table and this mod's handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ferric_mod_init(api: *const FerricApi, handle: *mut c_void) -> i32 {
    catch_unwind(|| {
        let Some(table) = (unsafe { api.as_ref() }) else {
            return 1;
        };
        if table.abi_version != ABI_VERSION || (table.size as usize) < core::mem::size_of::<FerricApi>() {
            return 2;
        }
        API.store(api.cast_mut(), Ordering::Release);
        if std::env::var("KNOX_CLIENT_ZOMBIES").ok().as_deref() == Some("0") {
            log("knox-client: KNOX_CLIENT_ZOMBIES=0; nothing hooked");
            return 0;
        }
        DRIVE.store(std::env::var("KNOX_CLIENT_ZOMBIE_DRIVE").ok().as_deref() != Some("0"), Ordering::Relaxed);
        KNOCKDOWN.store(std::env::var("KNOX_CLIENT_KNOCKDOWN").ok().as_deref() != Some("0"), Ordering::Relaxed);
        let server = std::env::var("KNOX_CLIENT_ZOMBIE_SERVER").unwrap_or_else(|_| "127.0.0.1:27443".to_string());
        let log_file = std::env::var("KNOX_CLIENT_ZOMBIE_LOG").ok().filter(|p| std::path::Path::new(p).is_absolute());
        let file = log_file.as_ref().and_then(|p| std::fs::File::create(p).ok()).map(std::io::BufWriter::new);
        *STATE.lock().unwrap_or_else(|e| e.into_inner()) = Some(State {
            ids: None,
            ids_failed: false,
            shown: HashMap::new(),
            applied_seq: 0,
            observed_seq: 0,
            log: file,
            created: 0,
            removed: 0,
            create_failed: 0,
            zombies: Vec::new(),
            edges: None,
            edges_failed: false,
            thump_seen: HashMap::new(),
            crossings: 0,
            crossings_closed: 0,
        });
        let latest = Arc::new(Mutex::new(Latest::default()));
        *LATEST.lock().unwrap_or_else(|e| e.into_inner()) = Some(latest.clone());
        let rc = unsafe {
            (table.register)(
                handle,
                REGISTER_EXACT,
                FerricStr::from_str("zombie/gameStates/IngameState"),
                FerricStr::from_str("update"),
                FerricStr::from_str("()Lzombie/gameStates/GameStateMachine$StateAction;"),
                on_update,
                core::ptr::null_mut(),
            )
        };
        if rc != API_OK {
            log(&format!("knox-client: IngameState.update not hooked (rc {rc}); no Knox zombies"));
            return 0;
        }
        let s = server.clone();
        let _ = std::thread::Builder::new().name("knox-client-udp".into()).spawn(move || receiver(s, latest));
        let rc = unsafe { (table.on_vm_death)(handle, on_death, core::ptr::null_mut()) };
        log(&format!(
            "knox-client: Knox zombies from {server}, drive {}, log {:?}, exit summary {}",
            DRIVE.load(Ordering::Relaxed) as u8,
            log_file,
            if rc == API_OK { "on" } else { "off" }
        ));
        0
    })
    .unwrap_or(3)
}

/// At exit: a summary line in the log, and the file flushed.
unsafe extern "C" fn on_death(_user: *mut c_void) {
    let _ = catch_unwind(|| {
        let mut g = STATE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(st) = g.as_mut() {
            let line = format!(
                "knox-client: frames {}, snapshots received {}, applied seq {}, zombies created {}, removed {}, create failed {}, shown {}, \
                 crossings {}, through a closed door or window {}",
                FRAMES.load(Ordering::Relaxed),
                RECEIVED.load(Ordering::Relaxed),
                st.applied_seq,
                st.created,
                st.removed,
                st.create_failed,
                st.shown.len(),
                st.crossings,
                st.crossings_closed
            );
            if let Some(l) = st.log.as_mut() {
                let _ = writeln!(l, "# {line}");
                let _ = l.flush();
            }
            log(&line);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::EdgeLog;

    /// A step east or west crosses the west edge of the eastern tile; north or south, the north
    /// edge of the southern tile (Knox's `EdgeKey`, the game's `getDoorOrWindow(north)` square).
    /// Control: the edge is not the one of the tile stepped from when that is the eastern or
    /// southern one.
    #[test]
    fn steps_cross_the_edge_knox_and_the_game_name() {
        assert_eq!(EdgeLog::between((10, 20), (11, 20)), (11, 20, false));
        assert_eq!(EdgeLog::between((11, 20), (10, 20)), (11, 20, false));
        assert_eq!(EdgeLog::between((10, 20), (10, 21)), (10, 21, true));
        assert_eq!(EdgeLog::between((10, 21), (10, 20)), (10, 21, true));
        assert_ne!(EdgeLog::between((11, 20), (10, 20)), (10, 20, false));
    }
}
