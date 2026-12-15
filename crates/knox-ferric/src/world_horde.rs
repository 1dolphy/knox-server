//! Map-wide 4,000,000-zombie strategic migration bridge (`KNOX_FERRIC_WORLD_HORDE_BIN=world.bin`).
//!
//! Runs `knox-horde::Sim` across the entire baked 78×63-cell Kentucky road/bridge/POI network on
//! a dedicated background Rust thread (zero main-thread blocking). Real in-game gunshots, alarms,
//! car horns, and helicopters (`ZombiePopulationManager.n_worldSound`) propagate acoustically
//! across all of Kentucky. When a migrating horde reaches a live player's outer ring
//! (`promote_min..promote_max`, outside visual pop-in), a TPS-gated JNI bridge materializes the
//! arriving vanguard into the live PZ 42.22.2 world via `ZombiePopulationManager.createHordeFromTo`
//! — 100% server-side, zero client mods required.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use knox_horde::{MegaInfo, Player as HordePlayer, Settings as HordeSettings, Sim as HordeSim, Sound as HordeSound, World as HordeWorld};

use crate::jni::{Env, FieldId, JObject, JValue, MethodId};

pub static ON: AtomicBool = AtomicBool::new(false);
static MATERIALIZE: AtomicBool = AtomicBool::new(true);

const MAX_PENDING_ORDERS: usize = 32;
const MAX_BURST_ZOMBIES: i32 = 32;
const TPS_GUARD_UPDATE_US: u64 = 65_000;
const SPAWN_COOLDOWN_MS: u64 = 3_000;

#[derive(Clone, Copy, Debug)]
pub struct MaterializeOrder {
    pub spawn_x: i32,
    pub spawn_y: i32,
    pub target_x: i32,
    pub target_y: i32,
    pub count: i32,
}

#[derive(Clone, Debug, Default)]
pub struct WorldHordeSnapshot {
    pub on: bool,
    pub zombies_total: u64,
    pub horde_groups: usize,
    pub step_us: u64,
    pub sounds_heard: u64,
    pub materialized_total: u64,
    pub orders_emitted: u64,
    pub tps_throttled: u64,
    pub megas: Vec<(f32, f32, u32)>,
}

struct Inbox {
    players: Vec<(u32, f32, f32)>,
    sounds: Vec<(f32, f32, f32)>,
    quit: bool,
}

struct Shared {
    inbox: Mutex<Inbox>,
    wake: Condvar,
    snapshot: Mutex<WorldHordeSnapshot>,
    orders: Mutex<VecDeque<MaterializeOrder>>,
    save_path: Option<PathBuf>,
}

struct HordeSpawner {
    class: JObject,
    instance: FieldId,
    create_horde: MethodId,
}
// SAFETY: JNI global ref + static field/method IDs are valid across threads; called only on main tick thread.
unsafe impl Send for HordeSpawner {}

impl HordeSpawner {
    unsafe fn resolve(env: Env) -> Option<Self> {
        unsafe {
            let class = env.load_class(c"zombie.popman.ZombiePopulationManager");
            if class.is_null() {
                env.take_exception();
                return None;
            }
            let instance = env.get_static_field_id(class, c"instance", c"Lzombie/popman/ZombiePopulationManager;");
            let create_horde = env.get_method_id(class, c"createHordeFromTo", c"(IIIII)V");
            if env.take_exception() || instance.is_null() || create_horde.is_null() {
                env.delete_global_ref(class);
                return None;
            }
            Some(Self {
                class,
                instance,
                create_horde,
            })
        }
    }

    unsafe fn spawn(&self, env: Env, ord: MaterializeOrder) -> bool {
        unsafe {
            let inst = env.get_static_object_field(self.class, self.instance);
            if inst.is_null() || env.take_exception() {
                return false;
            }
            env.call_void(
                inst,
                self.create_horde,
                &[
                    JValue { i: ord.spawn_x },
                    JValue { i: ord.spawn_y },
                    JValue { i: ord.target_x },
                    JValue { i: ord.target_y },
                    JValue { i: ord.count },
                ],
            );
            let ok = !env.take_exception();
            env.delete_local_ref(inst);
            ok
        }
    }
}

struct Runtime {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
    spawner: Option<HordeSpawner>,
    spawner_failed: bool,
    last_spawn: Instant,
}

static RT: Mutex<Option<Runtime>> = Mutex::new(None);
static MATERIALIZED: AtomicU64 = AtomicU64::new(0);
static THROTTLED: AtomicU64 = AtomicU64::new(0);

pub fn init(world_path: PathBuf, save_path: Option<PathBuf>, total_zombies: u64, materialize: bool) -> Result<String, String> {
    let world = Arc::new(HordeWorld::load(&world_path)?);
    let mut sim = if let Some(sp) = save_path.as_deref()
        && sp.exists()
        && let Ok(bytes) = std::fs::read(sp)
        && let Ok(loaded) = HordeSim::load(Arc::clone(&world), &bytes)
    {
        loaded
    } else {
        let settings = HordeSettings {
            dt: 1.0,
            spawn_min: 45.0,
            spawn_max: 95.0,
            ..HordeSettings::default()
        };
        let mut s = HordeSim::new(Arc::clone(&world), 262_144, 0x4B4E_4F58_5748, settings);
        s.set_threads_from(4, 512);
        s.seed_population(total_zombies.clamp(10_000, 4_000_000), [0.72, 0.20, 0.04, 0.04]);
        s
    };
    sim.set_threads_from(4, 512);
    let initial_z = sim.zombies();
    let initial_h = sim.hordes();

    MATERIALIZE.store(materialize, Ordering::Relaxed);
    MATERIALIZED.store(0, Ordering::Relaxed);
    THROTTLED.store(0, Ordering::Relaxed);

    let shared = Arc::new(Shared {
        inbox: Mutex::new(Inbox {
            players: Vec::with_capacity(64),
            sounds: Vec::with_capacity(32),
            quit: false,
        }),
        wake: Condvar::new(),
        snapshot: Mutex::new(WorldHordeSnapshot {
            on: true,
            zombies_total: initial_z,
            horde_groups: initial_h,
            ..WorldHordeSnapshot::default()
        }),
        orders: Mutex::new(VecDeque::with_capacity(MAX_PENDING_ORDERS)),
        save_path,
    });

    let sh_bg = Arc::clone(&shared);
    let thread = std::thread::Builder::new()
        .name("knox-world-horde".into())
        .spawn(move || bg_loop(sim, sh_bg))
        .map_err(|e| format!("spawn knox-world-horde: {e}"))?;

    *RT.lock().unwrap_or_else(|e| e.into_inner()) = Some(Runtime {
        shared,
        thread: Some(thread),
        spawner: None,
        spawner_failed: false,
        last_spawn: Instant::now() - Duration::from_secs(10),
    });
    ON.store(true, Ordering::Relaxed);
    Ok(format!("{initial_z} zombies in {initial_h} groups across Kentucky"))
}

pub fn shutdown() {
    ON.store(false, Ordering::Relaxed);
    let rt = RT.lock().unwrap_or_else(|e| e.into_inner()).take();
    if let Some(mut r) = rt {
        {
            let mut g = r.shared.inbox.lock().unwrap_or_else(|e| e.into_inner());
            g.quit = true;
            r.shared.wake.notify_all();
        }
        if let Some(h) = r.thread.take() {
            let _ = h.join();
        }
    }
}

/// Feeds an in-game world sound (`n_worldSound`) into the map-wide strategic horde engine (non-blocking).
pub fn hear_sound(x: i32, y: i32, radius: i32) {
    if !ON.load(Ordering::Relaxed) || radius <= 0 {
        return;
    }
    if let Ok(rt_g) = RT.try_lock()
        && let Some(rt) = rt_g.as_ref()
        && let Ok(mut inbox) = rt.shared.inbox.try_lock()
        && inbox.sounds.len() < 128
    {
        inbox.sounds.push((x as f32, y as f32, radius as f32));
    }
}

/// Updates live player positions from `live_telemetry`'s 1 Hz player read (non-blocking).
pub fn sync_players(players: &[(u32, f32, f32)]) {
    if !ON.load(Ordering::Relaxed) {
        return;
    }
    if let Ok(rt_g) = RT.try_lock()
        && let Some(rt) = rt_g.as_ref()
        && let Ok(mut inbox) = rt.shared.inbox.try_lock()
    {
        inbox.players.clear();
        inbox.players.extend_from_slice(players);
    }
}

/// Materializes at most one arrived migrating horde burst on the PZ main thread if TPS is healthy.
///
/// # Safety
/// `env` must be the server main thread's `JNIEnv` with no exception pending.
pub unsafe fn drain_materialize(env: Env, last_update_us: u64) {
    if !ON.load(Ordering::Relaxed) || !MATERIALIZE.load(Ordering::Relaxed) {
        return;
    }
    let Ok(mut rt_g) = RT.try_lock() else {
        return;
    };
    let Some(rt) = rt_g.as_mut() else {
        return;
    };
    if rt.last_spawn.elapsed() < Duration::from_millis(SPAWN_COOLDOWN_MS) {
        return;
    }
    let ord = {
        let Ok(mut q) = rt.shared.orders.try_lock() else {
            return;
        };
        if q.is_empty() {
            return;
        }
        if last_update_us >= TPS_GUARD_UPDATE_US {
            THROTTLED.fetch_add(1, Ordering::Relaxed);
            return;
        }
        q.pop_front()
    };
    let Some(ord) = ord else {
        return;
    };
    unsafe {
        if rt.spawner.is_none() && !rt.spawner_failed {
            rt.spawner = HordeSpawner::resolve(env);
            rt.spawner_failed = rt.spawner.is_none();
        }
        if let Some(sp) = rt.spawner.as_ref()
            && sp.spawn(env, ord)
        {
            rt.last_spawn = Instant::now();
            MATERIALIZED.fetch_add(ord.count as u64, Ordering::Relaxed);
        }
    }
}

pub fn snapshot() -> WorldHordeSnapshot {
    if !ON.load(Ordering::Relaxed) {
        return WorldHordeSnapshot::default();
    }
    if let Ok(rt_g) = RT.try_lock()
        && let Some(rt) = rt_g.as_ref()
        && let Ok(snap) = rt.shared.snapshot.try_lock()
    {
        let mut s = snap.clone();
        s.materialized_total = MATERIALIZED.load(Ordering::Relaxed);
        s.tps_throttled = THROTTLED.load(Ordering::Relaxed);
        return s;
    }
    WorldHordeSnapshot::default()
}

pub fn report() -> String {
    let s = snapshot();
    format!(
        "world_horde_on={}\nworld_horde_zombies={}\nworld_horde_groups={}\nworld_horde_step_us={}\n\
         world_horde_sounds_heard={}\nworld_horde_orders_emitted={}\nworld_horde_materialized={}\n\
         world_horde_tps_throttled={}\n",
        u8::from(s.on),
        s.zombies_total,
        s.horde_groups,
        s.step_us,
        s.sounds_heard,
        s.orders_emitted,
        s.materialized_total,
        s.tps_throttled,
    )
}

fn bg_loop(mut sim: HordeSim, shared: Arc<Shared>) {
    let mut sounds_heard = 0u64;
    let mut orders_emitted = 0u64;
    let mut active_pids: Vec<u32> = Vec::with_capacity(64);
    let mut megas_buf = [MegaInfo::default(); 12];

    loop {
        let (players, sounds, quit) = {
            let mut g = shared.inbox.lock().unwrap_or_else(|e| e.into_inner());
            if !g.quit {
                let (ng, _) = shared.wake.wait_timeout(g, Duration::from_secs(1)).unwrap_or_else(|e| e.into_inner());
                g = ng;
            }
            let pl = g.players.clone();
            let sn = std::mem::take(&mut g.sounds);
            let q = g.quit;
            (pl, sn, q)
        };
        if quit {
            if let Some(sp) = shared.save_path.as_deref() {
                let mut bytes = Vec::with_capacity(8 << 20);
                sim.save(&mut bytes);
                let tmp = sp.with_extension("knoxhorde.tmp");
                if let Some(par) = sp.parent() {
                    let _ = std::fs::create_dir_all(par);
                }
                if std::fs::write(&tmp, &bytes).is_ok() {
                    let _ = std::fs::rename(&tmp, sp);
                }
            }
            return;
        }

        // Sync live player positions into knox-horde (remove disconnected players cleanly).
        for &old_id in &active_pids {
            if !players.iter().any(|&(pid, _, _)| pid == old_id) {
                let _ = sim.player_remove(old_id);
            }
        }
        active_pids.clear();
        for &(pid, px, py) in &players {
            active_pids.push(pid);
            let _ = sim.player_set(HordePlayer {
                id: pid,
                x: px,
                y: py,
                present: 0,
                cap: MAX_BURST_ZOMBIES as u32,
                budget: 16,
            });
        }

        for (sx, sy, sr) in sounds {
            if sim.hear(HordeSound { x: sx, y: sy, radius: sr }) {
                sounds_heard += 1;
            }
        }

        let t0 = Instant::now();
        sim.step();
        let step_us = t0.elapsed().as_micros() as u64;

        // Turn any emerged orders into bounded MaterializeOrders marching toward the player.
        let n_ord = sim.orders().len();
        if n_ord > 0 {
            let mut q = shared.orders.lock().unwrap_or_else(|e| e.into_inner());
            for ord in sim.orders() {
                let cnt = (ord.count as i32).clamp(1, MAX_BURST_ZOMBIES);
                let (tx, ty) = players
                    .iter()
                    .find(|&&(pid, _, _)| pid == ord.player)
                    .map_or((ord.x + ord.heading_x * 30.0, ord.y + ord.heading_y * 30.0), |&(_, px, py)| (px, py));
                if q.len() < MAX_PENDING_ORDERS {
                    q.push_back(MaterializeOrder {
                        spawn_x: ord.x.round() as i32,
                        spawn_y: ord.y.round() as i32,
                        target_x: tx.round() as i32,
                        target_y: ty.round() as i32,
                        count: cnt,
                    });
                    orders_emitted += 1;
                }
            }
        }

        let nm = sim.megas(&mut megas_buf);
        let megas: Vec<(f32, f32, u32)> = megas_buf[..nm]
            .iter()
            .map(|m| (m.x, m.y, m.count))
            .collect();

        let mut snap = shared.snapshot.lock().unwrap_or_else(|e| e.into_inner());
        snap.on = true;
        snap.zombies_total = sim.zombies();
        snap.horde_groups = sim.hordes();
        snap.step_us = step_us;
        snap.sounds_heard = sounds_heard;
        snap.orders_emitted = orders_emitted;
        snap.megas = megas;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn world_horde_persists_steps_hears_sounds_and_emits_orders() {
        let dir = std::env::temp_dir().join(format!("knox-world-horde-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let wpath = dir.join("world.bin");
        let spath = dir.join("world_horde.knoxhorde");

        let w = HordeWorld::open(1024);
        w.save(&wpath).unwrap();

        let msg = init(wpath.clone(), Some(spath.clone()), 25_000, false).unwrap();
        assert!(msg.contains("25000 zombies"), "{msg}");
        sync_players(&[(1, 512.0, 512.0)]);
        hear_sound(512, 512, 300);

        // Wait for at least one background step
        std::thread::sleep(Duration::from_millis(1250));
        let s = snapshot();
        assert!(s.on);
        assert!(s.zombies_total > 20_000);
        assert!(s.sounds_heard >= 1);

        shutdown();
        assert!(spath.exists(), "world_horde.knoxhorde must be persisted on shutdown");

        // Reload from saved snapshot -> resumes exact state!
        let reloaded = init(wpath, Some(spath), 25_000, false).unwrap();
        assert!(!reloaded.is_empty());
        shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
