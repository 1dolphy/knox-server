//! Versioned C ABI (`include/knox_server.h`) with full panic containment and null-pointer guards.

use std::ffi::CStr;
use std::os::raw::c_char;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;
use std::sync::Arc;

use knox_horde::World as HordeWorld;
use knox_sim::{KnoxSim, PlayerInput, SimConfig, SoundEvent};
use knox_world::ChunkStore;

pub const KNOX_FFI_ABI_VERSION: u32 = 1;

pub struct KnoxServer {
    pub sim: KnoxSim,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct KnoxInputC {
    pub player_id: u32,
    pub seq: u32,
    pub move_x: f32,
    pub move_y: f32,
    pub aim_rad: f32,
    pub aim_pitch: f32,
    pub actions: u16,
    pub door_north: u8,
    pub _pad: u8,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct KnoxTickMetricsC {
    pub tick: u64,
    pub players: u32,
    pub active_zombies: u32,
    pub hordes: u32,
    pub horde_zombies: u64,
    pub vehicles_awake: u32,
    pub shots_fired: u32,
    pub headshots: u32,
    pub zombies_killed: u32,
    pub promoted: u32,
    pub demoted: u32,
}

#[unsafe(no_mangle)]
pub extern "C" fn knox_ffi_abi_version() -> u32 {
    KNOX_FFI_ABI_VERSION
}

#[unsafe(no_mangle)]
pub extern "C" fn knox_server_new_open(
    tiles_side: u32,
    seed: u64,
    threads: u32,
) -> *mut KnoxServer {
    catch_unwind(AssertUnwindSafe(|| {
        if !(64..=65_536).contains(&tiles_side) {
            return core::ptr::null_mut();
        }
        let world = Arc::new(HordeWorld::open(tiles_side as usize));
        let sim = KnoxSim::new(
            world,
            ChunkStore::new(true),
            seed,
            (threads as usize).max(1),
            SimConfig::default(),
        );
        Box::into_raw(Box::new(KnoxServer { sim }))
    }))
    .unwrap_or(core::ptr::null_mut())
}

/// # Safety
/// `path_utf8` must be null or point to a valid NUL-terminated UTF-8 string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn knox_server_from_world_file(
    path_utf8: *const c_char,
    seed: u64,
    threads: u32,
) -> *mut KnoxServer {
    catch_unwind(AssertUnwindSafe(|| {
        if path_utf8.is_null() {
            return core::ptr::null_mut();
        }
        let Ok(path_str) = unsafe { CStr::from_ptr(path_utf8) }.to_str() else {
            return core::ptr::null_mut();
        };
        let Ok(world) = HordeWorld::load(Path::new(path_str)) else {
            return core::ptr::null_mut();
        };
        let sim = KnoxSim::new(
            Arc::new(world),
            ChunkStore::new(true),
            seed,
            (threads as usize).max(1),
            SimConfig::extreme_mmo(),
        );
        Box::into_raw(Box::new(KnoxServer { sim }))
    }))
    .unwrap_or(core::ptr::null_mut())
}

/// # Safety
/// `srv` must be null or a pointer returned by `knox_server_*` not yet freed.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn knox_server_free(srv: *mut KnoxServer) {
    if srv.is_null() {
        return;
    }
    let _ = catch_unwind(AssertUnwindSafe(|| {
        drop(unsafe { Box::from_raw(srv) });
    }));
}

/// # Safety
/// `srv` must be null or a valid `KnoxServer` pointer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn knox_server_seed_hordes(srv: *mut KnoxServer, total: u64) -> u64 {
    catch_unwind(AssertUnwindSafe(|| {
        let Some(s) = (unsafe { srv.as_mut() }) else {
            return 0;
        };
        s.sim.seed_hordes(total, [0.70, 0.20, 0.05, 0.05])
    }))
    .unwrap_or(0)
}

/// # Safety
/// `srv` must be null or a valid `KnoxServer` pointer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn knox_server_upsert_player(
    srv: *mut KnoxServer,
    player_id: u32,
    x: f32,
    y: f32,
    z: i8,
) -> i32 {
    catch_unwind(AssertUnwindSafe(|| {
        let Some(s) = (unsafe { srv.as_mut() }) else {
            return -1;
        };
        if s.sim.upsert_player(player_id, x, y, z).is_some() {
            0
        } else {
            -2
        }
    }))
    .unwrap_or(-99)
}

/// # Safety
/// `srv` must be null or a valid `KnoxServer` pointer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn knox_server_remove_player(srv: *mut KnoxServer, player_id: u32) -> i32 {
    catch_unwind(AssertUnwindSafe(|| {
        let Some(s) = (unsafe { srv.as_mut() }) else {
            return -1;
        };
        if s.sim.remove_player(player_id) { 0 } else { -2 }
    }))
    .unwrap_or(-99)
}

/// # Safety
/// `srv` and `input` must be null or valid pointers.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn knox_server_submit_input(
    srv: *mut KnoxServer,
    input: *const KnoxInputC,
) -> i32 {
    catch_unwind(AssertUnwindSafe(|| {
        let (Some(s), Some(inp)) = (unsafe { srv.as_mut() }, unsafe { input.as_ref() }) else {
            return -1;
        };
        let ok = s.sim.submit_input(PlayerInput {
            player_id: inp.player_id,
            seq: inp.seq,
            move_x: inp.move_x,
            move_y: inp.move_y,
            aim_rad: inp.aim_rad,
            aim_pitch: inp.aim_pitch,
            actions: inp.actions,
            door_north: inp.door_north != 0,
        });
        if ok { 0 } else { -2 }
    }))
    .unwrap_or(-99)
}

/// # Safety
/// `srv` must be null or a valid `KnoxServer` pointer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn knox_server_emit_sound(
    srv: *mut KnoxServer,
    x: f32,
    y: f32,
    z: i8,
    radius: f32,
) -> i32 {
    catch_unwind(AssertUnwindSafe(|| {
        let Some(s) = (unsafe { srv.as_mut() }) else {
            return -1;
        };
        let ok = s.sim.emit_sound(SoundEvent {
            x,
            y,
            z,
            radius,
            source_player: 0,
        });
        if ok { 0 } else { -2 }
    }))
    .unwrap_or(-99)
}

/// # Safety
/// `srv` and `out_metrics` (if non-null) must be valid pointers.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn knox_server_step(
    srv: *mut KnoxServer,
    out_metrics: *mut KnoxTickMetricsC,
) -> i32 {
    catch_unwind(AssertUnwindSafe(|| {
        let Some(s) = (unsafe { srv.as_mut() }) else {
            return -1;
        };
        let m = s.sim.step();
        if let Some(out) = unsafe { out_metrics.as_mut() } {
            *out = KnoxTickMetricsC {
                tick: m.tick,
                players: m.players,
                active_zombies: m.active_zombies,
                hordes: m.hordes,
                horde_zombies: m.horde_zombies,
                vehicles_awake: m.vehicles_awake,
                shots_fired: m.shots_fired,
                headshots: m.headshots,
                zombies_killed: m.zombies_killed,
                promoted: m.promoted,
                demoted: m.demoted,
            };
        }
        0
    }))
    .unwrap_or(-99)
}

/// # Safety
/// `srv` must be null or a valid `KnoxServer` pointer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn knox_server_state_hash(srv: *const KnoxServer) -> u64 {
    catch_unwind(AssertUnwindSafe(|| {
        let Some(s) = (unsafe { srv.as_ref() }) else {
            return 0;
        };
        s.sim.state_hash()
    }))
    .unwrap_or(0)
}

/// # Safety
/// `srv` must be null or a valid `KnoxServer` pointer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn knox_server_audit(srv: *const KnoxServer) -> i32 {
    catch_unwind(AssertUnwindSafe(|| {
        let Some(s) = (unsafe { srv.as_ref() }) else {
            return -1;
        };
        if s.sim.audit().is_ok() { 0 } else { -2 }
    }))
    .unwrap_or(-99)
}
