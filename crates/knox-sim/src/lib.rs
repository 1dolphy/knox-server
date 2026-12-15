//! `knox-sim`: Server-authoritative 60 Hz simulation engine for extreme player & zombie populations.
//!
//! Unites four subsystems in flat memory with zero per-tick heap allocations:
//! 1. **Players (`PlayerSoA`)**: 2,000–4,096+ concurrent players with server-side movement,
//!    anti-cheat speed/no-clip validation, stairs, doors, melee, shoves/kicks, and gunfire.
//! 2. **Rigid Bodies & Vehicles (`knox-box3d`)**: Deterministic vehicle driving, momentum-exchanging
//!    vehicle-zombie collisions, and storey terrain contacts.
//! 3. **Tier-1 Active Zombies (`ActiveSoA`)**: 100,000+ individual near-player simulated zombies
//!    with 32-bit network IDs, DDA line-of-sight aggro, building-occluded hearing, flow-field
//!    routing, and door/window thumping.
//! 4. **Tier-2 Map-Wide Hordes (`knox-horde::Sim`)**: 4,000,000+ virtual zombies on the real map
//!    with road/bridge nibble routing, POIs, mega-hordes, base zones, and exact conservation.

#![forbid(unsafe_code)]

pub mod active;
pub mod config;
pub mod entities;
pub mod flow;
pub mod horde_tier;
mod pool;
pub mod record;

use std::sync::Arc;

use knox_horde::{
    Player as HordePlayer, Settings as HordeSettings, Sim as HordeSim, Sound as HordeSound,
    World as HordeWorld, ZONE_BESIEGE, ZONE_NO_ENTRY, ZONE_NO_SPAWN,
};
use knox_world::math::{length2, mix64, sin_cos_det, unit_f32};
use knox_world::{ChunkStore, EdgeKey, RayMode, TILE_DOOR_N, TILE_DOOR_W, TILE_STAIRS, TILE_WIN_N, TILE_WIN_W, ray_crossings};

pub use config::SimConfig;
pub use record::{Call, Record, Recorder};
pub use entities::{
    ACT_CROUCH, ACT_FIRE, ACT_KICK, ACT_MELEE, ACT_SHOUT, ACT_SHOVE, ACT_SPRINT, ACT_TOGGLE_DOOR,
    ACT_USE_STAIRS_DOWN, ACT_USE_STAIRS_UP, ActiveSoA, EMPTY_SLOT, KIND_CRAWLER,
    KIND_FAST_SHAMBLER, KIND_SPRINTER, KIND_WALKER, KINDS, MAX_TICK_SOUNDS, PFLAG_ALIVE,
    PFLAG_CROUCHING, PFLAG_FIRED_THIS_TICK, PFLAG_SPRINTING, PFLAG_SWUNG_THIS_TICK, PlayerInput,
    PlayerSoA, PopulationLedger, SoundEvent, TickMetrics, ZSTATE_CHASING, ZSTATE_CRAWLING,
    ZSTATE_IDLE, ZSTATE_INVESTIGATING, ZSTATE_RAGDOLL_DOWN, ZSTATE_SHAMBLING, ZSTATE_STAGGERED,
    ZSTATE_THUMPING, hash_cell2d, kind_max_hp, kind_speed,
};

use active::{compute_active_zombie, world_walkable_at};
use entities::ActiveStepOut;
use pool::WorkerPool;

/// Inner active-tier state shared read-only across `WorkerPool` threads during parallel steps.
pub struct SimCore {
    pub world: Arc<HordeWorld>,
    pub chunks: ChunkStore,
    pub cfg: SimConfig,
    pub seed: u64,
    pub tick: u64,
    pub time_s: f64,
    pub rain: f32,
    pub fog: f32,
    pub players: PlayerSoA,
    pub active: ActiveSoA,
    pub ledger: PopulationLedger,
    pub sounds: [SoundEvent; MAX_TICK_SOUNDS],
    pub nsounds: usize,
    pub pending_inputs: Vec<PlayerInput>,
    pub pending_edge_hits: Vec<EdgeKey>,
    /// Edges (doors, windows, and walls unless `cfg.walls_hold`) breached in the last tick, in the
    /// order they broke. Not state: cleared at the start of every tick, for a host that mirrors
    /// breaches into its own world.
    pub breached_edges: Vec<EdgeKey>,
    pub last_metrics: TickMetrics,
    /// Per-player flow fields (contents rebuilt from walls; goals saved in the snapshot).
    pub flow: flow::FlowFields,
}

/// True when the edge holds a door or a window (`walls_hold` leaves everything else unbroken).
#[inline]
pub fn edge_is_opening(chunks: &ChunkStore, e: EdgeKey) -> bool {
    let f = chunks.tile_flags(e.tx, e.ty, e.z as i32);
    let bits = if e.north { TILE_DOOR_N | TILE_WIN_N } else { TILE_DOOR_W | TILE_WIN_W };
    f & bits != 0
}

impl SimCore {
    pub fn new(world: Arc<HordeWorld>, chunks: ChunkStore, seed: u64, cfg: SimConfig) -> Self {
        let max_p = cfg.max_players.max(16);
        let max_a = cfg.max_active_zombies.max(64);
        Self {
            players: PlayerSoA::new(max_p),
            active: ActiveSoA::new(max_a),
            world,
            chunks,
            cfg,
            seed,
            tick: 0,
            time_s: 12.0 * 3600.0,
            rain: 0.0,
            fog: 0.0,
            ledger: PopulationLedger::default(),
            sounds: [SoundEvent::default(); MAX_TICK_SOUNDS],
            nsounds: 0,
            pending_inputs: Vec::with_capacity(max_p * 2),
            pending_edge_hits: Vec::with_capacity(2_048),
            breached_edges: Vec::new(),
            last_metrics: TickMetrics::default(),
            flow: {
                let mut f = flow::FlowFields::new(cfg.flow_max_fields, max_p);
                f.enabled = cfg.flow_fields;
                f.max_builds_per_tick = cfg.flow_max_builds_per_tick;
                f
            },
        }
    }

    #[inline]
    pub fn tick_key(&self) -> u64 {
        mix64(self.seed ^ self.tick.wrapping_mul(0x9E37_79B9_7F4A_7C15))
    }

    #[inline]
    pub fn night_factor(&self) -> f32 {
        let hour = ((self.time_s % 86_400.0) / 3600.0) as f32;
        let t = (hour - 21.0).rem_euclid(24.0);
        if t < 8.0 {
            t.min(8.0 - t).min(1.0)
        } else {
            0.0
        }
    }

    #[inline]
    pub(crate) fn compute_active_one(&self, i: usize) -> ActiveStepOut {
        compute_active_zombie(
            i,
            &self.active,
            &self.players,
            &self.chunks,
            &self.world,
            &self.sounds[..self.nsounds],
            &self.flow,
            &self.cfg,
            self.tick_key(),
            self.night_factor(),
            self.rain,
            self.fog,
        )
    }

    #[inline]
    pub(crate) fn apply_active_one(&mut self, i: usize, out: &ActiveStepOut) {
        self.active.x[i] = out.x;
        self.active.y[i] = out.y;
        self.active.vx[i] = out.vx;
        self.active.vy[i] = out.vy;
        self.active.goal_x[i] = out.goal_x;
        self.active.goal_y[i] = out.goal_y;
        self.active.z[i] = out.z;
        self.active.state[i] = out.state;
        self.active.timer[i] = out.timer;
        self.active.target_player[i] = out.target_player;
        if out.player_damage > 0 && (out.target_player as usize) < self.players.n {
            let p = out.target_player as usize;
            self.players.hp[p] = self.players.hp[p].saturating_sub(out.player_damage as u16);
            if self.players.hp[p] == 0 {
                self.players.flags[p] &= !PFLAG_ALIVE;
            }
        }
        if out.has_edge_hit && self.pending_edge_hits.len() < self.pending_edge_hits.capacity() {
            self.pending_edge_hits.push(out.edge_hit);
        }
    }

    pub fn push_sound(&mut self, snd: SoundEvent) -> bool {
        if self.nsounds >= MAX_TICK_SOUNDS
            || !(snd.x.is_finite() && snd.y.is_finite() && snd.radius > 0.0)
        {
            return false;
        }
        self.sounds[self.nsounds] = snd;
        self.nsounds += 1;
        true
    }

    pub fn spawn_active_direct(
        &mut self,
        x: f32,
        y: f32,
        z: i8,
        kind: u8,
        origin: u8,
    ) -> Option<u32> {
        let k = (kind as usize) & (KINDS - 1);
        let idx = self
            .active
            .spawn(x, y, z, k as u8, origin, ZSTATE_IDLE, x, y)?;
        self.ledger.spawned_direct[k] += 1;
        Some(self.active.id[idx])
    }
}

/// How many ticks a knocked-down zombie stays on the ground before getting back up.
pub const RAGDOLL_DOWN_HOLD: u16 = 150;

#[derive(Clone, Copy, PartialEq, Eq)]
enum AttackKind {
    Shot,
    Melee,
    Kick,
    Shove,
}

/// Complete server simulation engine uniting `SimCore` + `knox_horde::Sim` + `knox_box3d::Box3dWorld`.
pub struct KnoxSim {
    core: Arc<SimCore>,
    pool: Option<WorkerPool>,
    scratch_outs: Vec<ActiveStepOut>,
    pub horde: horde_tier::HordeTier,
    /// Rigid bodies and vehicles (`knox-box3d`), stepped once per tick.
    pub physics: knox_box3d::Box3dWorld,
    /// When false, vehicles still drive but never touch zombies (the control for impact tests).
    pub vehicle_impacts: bool,
    /// Every state-changing call, when recording (`start_recording`).
    recorder: Recorder,
}

/// Mass and capsule of an active zombie as the vehicle physics sees it.
pub const ZOMBIE_MASS_KG: f32 = 70.0;
pub const ZOMBIE_RADIUS_M: f32 = 0.3;
pub const ZOMBIE_HEIGHT_M: f32 = 1.75;
const VEHICLE_RESTITUTION: f32 = 0.15;

impl KnoxSim {
    pub fn new(
        world: Arc<HordeWorld>,
        chunks: ChunkStore,
        seed: u64,
        threads: usize,
        cfg: SimConfig,
    ) -> Self {
        let max_a = cfg.max_active_zombies.max(64);
        let max_h = cfg.max_hordes.max(64);
        let stride = cfg.horde_stride.max(1);
        let h_settings = HordeSettings {
            dt: (cfg.dt * stride as f32).clamp(0.01, 60.0),
            spawn_min: cfg.promote_min_radius,
            spawn_max: cfg.promote_max_radius,
            ..HordeSettings::default()
        };

        let mut horde = HordeSim::new(Arc::clone(&world), max_h, seed, h_settings);
        if threads > 1 {
            horde.set_threads_from(threads, 512);
        }
        let pool = if threads > 1 {
            Some(WorkerPool::new(threads, max_a))
        } else {
            None
        };
        let scratch_outs = if threads <= 1 {
            Vec::with_capacity(max_a)
        } else {
            Vec::new()
        };
        Self {
            core: Arc::new(SimCore::new(world, chunks, seed, cfg)),
            pool,
            scratch_outs,
            horde: horde_tier::HordeTier::new(horde, threads > 1),
            physics: knox_box3d::Box3dWorld::with_capacity(cfg.max_vehicles * 2 + 32, cfg.max_vehicles.max(1)),
            vehicle_impacts: true,
            recorder: Recorder::default(),
        }
    }

    /// Records every state-changing call from now on, into a buffer of `capacity` calls reserved
    /// here (a full buffer drops calls and says so: `recording().exact()`).
    pub fn start_recording(&mut self, capacity: usize) {
        self.recorder.start(capacity);
    }

    pub fn stop_recording(&mut self) {
        self.recorder.stop();
    }

    pub fn recording(&self) -> &Recorder {
        &self.recorder
    }

    fn record(&mut self, call: Call) {
        if self.recorder.is_on() {
            let tick = self.core().tick;
            self.recorder.push(tick, call);
        }
    }

    /// Makes one recorded call again (replay: apply a recording's calls in order).
    pub fn apply(&mut self, call: Call) {
        match call {
            Call::Input(i) => {
                self.submit_input(i);
            }
            Call::UpsertPlayer { player_id, x, y, z } => {
                self.upsert_player(player_id, x, y, z);
            }
            Call::RemovePlayer { player_id } => {
                self.remove_player(player_id);
            }
            Call::Sound(s) => {
                self.emit_sound(s);
            }
            Call::SpawnVehicle { x, y, storey, yaw_rad } => {
                self.spawn_vehicle(x, y, storey, yaw_rad);
            }
            Call::DriveVehicle { slot, throttle, steer_rad, brake } => {
                self.drive_vehicle(slot, throttle, steer_rad, brake);
            }
            Call::BaseZone { id, x0, y0, x1, y1, no_entry, no_spawn, besiege } => {
                let _ = self.register_base_zone(id, x0, y0, x1, y1, no_entry, no_spawn, besiege);
            }
            Call::SeedHordes { total, kind_weights } => {
                self.seed_hordes(total, kind_weights);
            }
            Call::SpawnActive { x, y, z, kind, origin } => {
                self.spawn_active_direct(x, y, z, kind, origin);
            }
            Call::NearPlayerHint { active_slot, player_slot } => {
                self.set_near_player_hint(active_slot, player_slot);
            }
            Call::RestorePlayers { hp } => self.restore_players(hp),
            Call::Step => {
                self.step();
            }
        }
    }

    /// Spawns an active zombie directly (tests, benches, the net demo), recorded.
    pub fn spawn_active_direct(&mut self, x: f32, y: f32, z: i8, kind: u8, origin: u8) -> Option<u32> {
        self.record(Call::SpawnActive { x, y, z, kind, origin });
        self.core_mut().spawn_active_direct(x, y, z, kind, origin)
    }

    /// Sets which player slot an active zombie starts near (the bench's spawner), recorded.
    pub fn set_near_player_hint(&mut self, active_slot: usize, player_slot: u16) {
        self.record(Call::NearPlayerHint { active_slot, player_slot });
        let c = self.core_mut();
        if active_slot < c.active.n {
            c.active.near_player_hint[active_slot] = player_slot;
        }
    }

    /// Every player back to `hp` and alive (the bench's immortal bots), recorded.
    pub fn restore_players(&mut self, hp: u16) {
        self.record(Call::RestorePlayers { hp });
        let c = self.core_mut();
        for slot in 0..c.players.n {
            c.players.hp[slot] = hp;
            c.players.flags[slot] |= PFLAG_ALIVE;
        }
    }

    /// Spawns a sedan on storey `storey` at tile coordinates `(x, y)`, heading `yaw_rad`.
    pub fn spawn_vehicle(&mut self, x: f32, y: f32, storey: i8, yaw_rad: f32) -> Option<usize> {
        self.record(Call::SpawnVehicle { x, y, storey, yaw_rad });
        let z = self.physics.terrain.floor_height(storey.max(0) as i32);
        self.physics.spawn_sedan(x, y, z, yaw_rad)
    }

    /// Driver input for vehicle `slot`: throttle -1..1, steer (rad), brake 0..1.
    pub fn drive_vehicle(&mut self, slot: usize, throttle: f32, steer_rad: f32, brake: f32) -> bool {
        self.record(Call::DriveVehicle { slot, throttle, steer_rad, brake });
        match self.physics.vehicles.get_mut(slot) {
            Some(v) => {
                v.control(throttle, steer_rad, brake);
                true
            }
            None => false,
        }
    }

    /// World position and velocity of vehicle `slot`'s chassis.
    pub fn vehicle_state(&self, slot: usize) -> Option<(knox_box3d::Vec3, knox_box3d::Vec3)> {
        let v = self.physics.vehicles.get(slot)?;
        let b = v.body_idx as usize;
        Some((self.physics.pos[b], self.physics.lin_vel[b]))
    }

    #[inline]
    pub fn threads(&self) -> usize {
        self.pool.as_ref().map_or(1, WorkerPool::workers)
    }

    #[inline]
    pub fn core(&self) -> &SimCore {
        &self.core
    }

    #[inline]
    pub fn core_arc(&self) -> &Arc<SimCore> {
        &self.core
    }

    #[inline]
    pub(crate) fn core_mut(&mut self) -> &mut SimCore {
        Arc::get_mut(&mut self.core).expect("SimCore is uniquely owned outside parallel step")
    }

    /// Direct state access past the recorder, for law tests that break state on purpose. A
    /// recording running while it is used is no longer exact (`recording().exact()`).
    #[doc(hidden)]
    pub fn core_mut_unrecorded(&mut self) -> &mut SimCore {
        self.recorder.taint();
        self.core_mut()
    }

    /// Seeds `total` map-wide horde zombies via `knox_horde::Sim::seed_population` and records exact kinds.
    pub fn seed_hordes(&mut self, total: u64, kind_weights: [f32; KINDS]) -> u64 {
        self.record(Call::SeedHordes { total, kind_weights });
        let (before, placed, after) = {
            let mut h = self.horde.get_mut();
            let before = h.zombies_by_kind();
            let placed = h.seed_population(total, kind_weights);
            (before, placed, h.zombies_by_kind())
        };
        let c = self.core_mut();
        for k in 0..KINDS {
            c.ledger.seeded[k] += after[k].saturating_sub(before[k]);
        }
        placed
    }

    // Nine arguments on purpose: the zone record's fields, as the FFI passes them (and as `Call::BaseZone` records them).
    #[allow(clippy::too_many_arguments)]
    pub fn register_base_zone(
        &mut self,
        id: u32,
        x0: f32,
        y0: f32,
        x1: f32,
        y1: f32,
        no_entry: bool,
        no_spawn: bool,
        besiege: bool,
    ) -> Result<(), String> {
        self.record(Call::BaseZone { id, x0, y0, x1, y1, no_entry, no_spawn, besiege });
        let mut mode = 0u8;
        if no_entry {
            mode |= ZONE_NO_ENTRY;
        }
        if no_spawn {
            mode |= ZONE_NO_SPAWN;
        }
        if besiege {
            mode |= ZONE_BESIEGE;
        }
        self.horde
            .get_mut()
            .zone_set(id, x0, y0, x1, y1, mode)
            .map_err(|e| format!("{e:?}"))
    }

    #[inline]
    pub fn submit_input(&mut self, input: PlayerInput) -> bool {
        self.record(Call::Input(input));
        let c = self.core_mut();
        if c.pending_inputs.len() >= c.pending_inputs.capacity() {
            return false;
        }
        c.pending_inputs.push(input);
        true
    }

    pub fn upsert_player(&mut self, player_id: u32, x: f32, y: f32, z: i8) -> Option<usize> {
        self.record(Call::UpsertPlayer { player_id, x, y, z });
        self.core_mut().players.upsert(player_id, x, y, z)
    }

    pub fn remove_player(&mut self, player_id: u32) -> bool {
        self.record(Call::RemovePlayer { player_id });
        let _ = self.horde.get_mut().player_remove(player_id);
        self.core_mut().players.remove(player_id)
    }

    pub fn emit_sound(&mut self, sound: SoundEvent) -> bool {
        self.record(Call::Sound(sound));
        self.horde.hear(HordeSound {
            x: sound.x,
            y: sound.y,
            radius: sound.radius,
        });
        self.core_mut().push_sound(sound)
    }

    /// Advances players, 100k+ active zombies, vehicles, and 4M+ hordes (`0` allocs!).
    pub fn step(&mut self) -> TickMetrics {
        self.record(Call::Step);
        let mut m = self.begin_tick_inputs_and_combat();
        let t_active = std::time::Instant::now();

        // Jacobi parallel/serial compute of Tier-1 Active Zombies (`ActiveSoA` — identical across 1..N threads!)
        if let Some(pool) = &self.pool {
            pool.compute_active(&self.core);
            let core = Arc::get_mut(&mut self.core).expect("workers released SimCore");
            pool.apply_active(core);
        } else {
            let na = self.core.active.n;
            self.scratch_outs.clear();
            for i in 0..na {
                self.scratch_outs.push(self.core.compute_active_one(i));
            }
            let core = Arc::get_mut(&mut self.core).expect("unique SimCore");
            for (i, out) in self.scratch_outs.iter().enumerate() {
                core.apply_active_one(i, out);
            }
        }

        m.phase_us[2] = t_active.elapsed().as_micros() as u32;
        self.finish_tick(&mut m);
        m
    }

    fn begin_tick_inputs_and_combat(&mut self) -> TickMetrics {
        let t_begin = std::time::Instant::now();
        let cur_tick = self.core().tick;
        let mut m = TickMetrics {
            tick: cur_tick,
            ..TickMetrics::default()
        };

        {
            let c = self.core_mut();
            c.pending_edge_hits.clear();
            c.breached_edges.clear();
            for p in 0..c.players.n {
                c.players.flags[p] &= !(PFLAG_FIRED_THIS_TICK | PFLAG_SWUNG_THIS_TICK);
                c.players.cooldown[p] = c.players.cooldown[p].saturating_sub(1);
                if c.players.flags[p] & PFLAG_SPRINTING == 0 {
                    c.players.stamina[p] = (c.players.stamina[p] + 2).min(1_000);
                }
            }
            if c.active.grid_dirty {
                c.active.rebuild_grid();
            }
        }

        let n_in = self.core().pending_inputs.len();
        for idx in 0..n_in {
            let inp = self.core().pending_inputs[idx];
            let Some(p) = self.core().players.slot_of(inp.player_id) else {
                continue;
            };
            if self.core().players.flags[p] & PFLAG_ALIVE == 0 {
                continue;
            }
            if inp.seq <= self.core().players.last_seq[p] && self.core().players.last_seq[p] != 0 {
                continue;
            }

            let mut fired_gun = false;
            let mut swung_melee = false;
            let mut shoved_or_kicked: Option<AttackKind> = None;

            {
                let c = Arc::get_mut(&mut self.core).expect("unique SimCore");
                c.players.last_seq[p] = inp.seq;
                m.inputs_applied += 1;

                let mut mx = if inp.move_x.is_finite() { inp.move_x } else { 0.0 };
                let mut my = if inp.move_y.is_finite() { inp.move_y } else { 0.0 };
                let mlen = length2(mx, my);
                if mlen > 1.05 {
                    mx /= mlen;
                    my /= mlen;
                    c.players.violations[p] = c.players.violations[p].saturating_add(1);
                    m.anti_cheat_clamps += 1;
                }
                if inp.aim_rad.is_finite() {
                    c.players.aim_rad[p] = inp.aim_rad;
                }

                let sprinting = (inp.actions & ACT_SPRINT != 0) && c.players.stamina[p] >= 10;
                if sprinting {
                    c.players.flags[p] |= PFLAG_SPRINTING;
                    c.players.stamina[p] = c.players.stamina[p].saturating_sub(4);
                } else {
                    c.players.flags[p] &= !PFLAG_SPRINTING;
                }
                if inp.actions & ACT_CROUCH != 0 {
                    c.players.flags[p] |= PFLAG_CROUCHING;
                } else {
                    c.players.flags[p] &= !PFLAG_CROUCHING;
                }

                let spd = if sprinting {
                    c.cfg.player_sprint_speed
                } else if inp.actions & ACT_CROUCH != 0 {
                    c.cfg.player_walk_speed * 0.55
                } else {
                    c.cfg.player_walk_speed
                };

                let ox = c.players.x[p];
                let oy = c.players.y[p];
                let pz = c.players.z[p];
                let vx = mx * spd;
                let vy = my * spd;
                let try_x = ox + vx * c.cfg.dt;
                let try_y = oy + vy * c.cfg.dt;
                let tx0 = ox.floor() as i32;
                let ty0 = oy.floor() as i32;

                let can_go = |wx: f32, wy: f32| -> bool {
                    let tx1 = wx.floor() as i32;
                    let ty1 = wy.floor() as i32;
                    if tx0 == tx1 && ty0 == ty1 {
                        return true;
                    }
                    let ok_ground = pz != 0 || world_walkable_at(&c.world, wx, wy);
                    ok_ground && c.chunks.can_step_tile(tx0, ty0, tx1, ty1, pz as i32)
                };

                if can_go(try_x, try_y) {
                    c.players.x[p] = try_x;
                    c.players.y[p] = try_y;
                    c.players.vx[p] = vx;
                    c.players.vy[p] = vy;
                } else if can_go(try_x, oy) {
                    c.players.x[p] = try_x;
                    c.players.vx[p] = vx;
                    c.players.vy[p] = 0.0;
                } else if can_go(ox, try_y) {
                    c.players.y[p] = try_y;
                    c.players.vx[p] = 0.0;
                    c.players.vy[p] = vy;
                } else {
                    c.players.vx[p] = 0.0;
                    c.players.vy[p] = 0.0;
                }

                let px = c.players.x[p];
                let py = c.players.y[p];

                if inp.actions & (ACT_USE_STAIRS_UP | ACT_USE_STAIRS_DOWN) != 0 {
                    let f = c
                        .chunks
                        .tile_flags(px.floor() as i32, py.floor() as i32, pz as i32);
                    if f & TILE_STAIRS != 0 {
                        let nz = if inp.actions & ACT_USE_STAIRS_UP != 0 {
                            pz.saturating_add(1)
                        } else {
                            pz.saturating_sub(1)
                        };
                        if nz == 0
                            || c.chunks
                                .tile_flags(px.floor() as i32, py.floor() as i32, nz as i32)
                                != 0
                        {
                            c.players.z[p] = nz;
                        }
                    }
                }

                if inp.actions & ACT_TOGGLE_DOOR != 0 {
                    let _ = c.chunks.toggle_door(
                        px.floor() as i32,
                        py.floor() as i32,
                        c.players.z[p] as i32,
                        inp.door_north,
                    );
                }

                if inp.actions & ACT_SHOUT != 0 {
                    let snd = SoundEvent {
                        x: px,
                        y: py,
                        z: c.players.z[p],
                        radius: 42.0,
                        source_player: inp.player_id,
                    };
                    let _ = c.push_sound(snd);
                    self.horde.hear(HordeSound {
                        x: px,
                        y: py,
                        radius: 42.0,
                    });
                }

                if c.players.cooldown[p] == 0 {
                    if inp.actions & ACT_FIRE != 0 {
                        c.players.cooldown[p] = 10;
                        c.players.flags[p] |= PFLAG_FIRED_THIS_TICK;
                        fired_gun = true;
                    } else if inp.actions & ACT_MELEE != 0 {
                        c.players.cooldown[p] = 16;
                        c.players.flags[p] |= PFLAG_SWUNG_THIS_TICK;
                        swung_melee = true;
                    } else if inp.actions & ACT_KICK != 0 {
                        c.players.cooldown[p] = 20;
                        shoved_or_kicked = Some(AttackKind::Kick);
                    } else if inp.actions & ACT_SHOVE != 0 {
                        c.players.cooldown[p] = 14;
                        shoved_or_kicked = Some(AttackKind::Shove);
                    }
                }
            }

            let px = self.core().players.x[p];
            let py = self.core().players.y[p];
            let pz = self.core().players.z[p];
            let aim_yaw = self.core().players.aim_rad[p];
            let aim_pitch = if inp.aim_pitch.is_finite() {
                inp.aim_pitch.clamp(-1.2, 1.2)
            } else {
                0.0
            };

            if fired_gun {
                m.shots_fired += 1;
                let snd = SoundEvent {
                    x: px,
                    y: py,
                    z: pz,
                    radius: 140.0,
                    source_player: inp.player_id,
                };
                let _ = self.core_mut().push_sound(snd);
                self.horde.hear(HordeSound {
                    x: px,
                    y: py,
                    radius: 140.0,
                });
                self.resolve_attack(
                    p,
                    (px, py, pz),
                    aim_yaw,
                    aim_pitch,
                    30.0,
                    AttackKind::Shot,
                    60.0,
                    &mut m,
                );
            } else if swung_melee {
                m.melee_swings += 1;
                self.resolve_attack(
                    p,
                    (px, py, pz),
                    aim_yaw,
                    aim_pitch,
                    1.80,
                    AttackKind::Melee,
                    48.0,
                    &mut m,
                );
            } else if let Some(hk) = shoved_or_kicked {
                self.resolve_attack(
                    p,
                    (px, py, pz),
                    aim_yaw,
                    0.0,
                    1.45,
                    hk,
                    if hk == AttackKind::Kick { 12.0 } else { 0.0 },
                    &mut m,
                );
            }
        }
        self.core_mut().pending_inputs.clear();

        // Reap any active zombies killed by combat this tick.
        if m.zombies_killed > 0 {
            self.reap_dead();
        }

        {
            let c = self.core_mut();
            c.players.rebuild_grids();
            m.sounds_processed = c.nsounds as u32;
            m.phase_us[0] = t_begin.elapsed().as_micros() as u32;
            // Flow fields for every player some zombie is after (chasing it, or investigating a
            // sound within 3 tiles of it). Built from this tick's player positions and walls.
            if c.flow.enabled {
                for i in 0..c.active.n {
                    let st = c.active.state[i];
                    if !matches!(st, ZSTATE_CHASING | ZSTATE_CRAWLING | ZSTATE_INVESTIGATING | ZSTATE_THUMPING) {
                        continue;
                    }
                    let tp = c.active.target_player[i] as usize;
                    if tp < c.players.n {
                        c.flow.request(tp);
                        continue;
                    }
                    let hp = c.active.near_player_hint[i] as usize;
                    if hp < c.players.n {
                        let dx = c.active.goal_x[i] - c.players.x[hp];
                        let dy = c.active.goal_y[i] - c.players.y[hp];
                        if dx * dx + dy * dy <= 9.0 {
                            c.flow.request(hp);
                        }
                    }
                }
            }
            c.flow.plan(&c.players, &c.chunks, c.tick);
        }
        if self.core().flow.pending_len() > 0 {
            let t0 = std::time::Instant::now();
            if let Some(pool) = &self.pool {
                pool.build_flow(&self.core);
            } else {
                let c = self.core_mut();
                c.flow.build_serial(&c.chunks, &c.world);
            }
            self.core_mut().flow.build_ns_last_tick = t0.elapsed().as_nanos() as u64;
        }
        {
            let c = self.core();
            m.flow_builds = c.flow.builds_last_tick;
            m.flow_fields = c.flow.fields_in_use;
            m.flow_fields_denied = c.flow.fields_denied;
            m.flow_builds_deferred = c.flow.builds_deferred;
            m.flow_build_us = (c.flow.build_ns_last_tick / 1_000) as u32;
        }
        m.phase_us[1] = (t_begin.elapsed().as_micros() as u32).saturating_sub(m.phase_us[0]);
        m
    }

    /// Removes active zombies at 0 HP and books them as killed in the ledger.
    fn reap_dead(&mut self) {
        let c = self.core_mut();
        let mut i = 0;
        while i < c.active.n {
            if c.active.hp[i] == 0 {
                let k = (c.active.kind[i] as usize) & (KINDS - 1);
                c.ledger.killed[k] += 1;
                c.active.swap_remove(i);
            } else {
                i += 1;
            }
        }
        c.active.rebuild_grid();
    }

    /// Steps `knox-box3d` (vehicles and loose bodies) and resolves every vehicle-zombie contact:
    /// a momentum-exchanging impulse (the car slows by exactly what the zombie gains), the zombie
    /// pushed out of the chassis, and, above `vehicle_hit_min_speed`, damage from the zombie's
    /// velocity change plus a knockdown. Kills are booked in the ledger.
    fn step_vehicles(&mut self, m: &mut TickMetrics) {
        if self.physics.n == 0 {
            return;
        }
        let dt = self.core.cfg.dt;
        self.physics.step(dt, &self.core.chunks);
        if !self.vehicle_impacts || self.physics.vehicles.is_empty() {
            m.vehicles_awake = self.physics.vehicles.iter().filter(|v| self.physics.awake[v.body_idx as usize]).count() as u32;
            return;
        }
        let mut any_dead = false;
        let core = Arc::get_mut(&mut self.core).expect("unique SimCore");
        let min_speed = core.cfg.vehicle_hit_min_speed;
        let dmg_k = core.cfg.vehicle_damage_per_dv2;
        for vi in 0..self.physics.vehicles.len() {
            let b = self.physics.vehicles[vi].body_idx as usize;
            if self.physics.awake[b] {
                m.vehicles_awake += 1;
            }
            let aabb = self.physics.shape[b].world_aabb(self.physics.pos[b], self.physics.rot[b]);
            let storey = self.physics.terrain.storey_of(self.physics.pos[b].z - 0.5);
            let floor_z = self.physics.terrain.floor_height(storey);
            let (cx0, cx1) = (((aabb.min.x - 0.5).floor() as i32) >> 3, ((aabb.max.x + 0.5).floor() as i32) >> 3);
            let (cy0, cy1) = (((aabb.min.y - 0.5).floor() as i32) >> 3, ((aabb.max.y + 0.5).floor() as i32) >> 3);
            for gcy in cy0..=cy1 {
                for gcx in cx0..=cx1 {
                    let mut cur = core.active.grid.head[hash_cell2d(gcx, gcy)];
                    while cur != EMPTY_SLOT {
                        let zs = cur as usize;
                        cur = core.active.grid.next[zs];
                        if core.active.grid.cell_x[zs] != gcx
                            || core.active.grid.cell_y[zs] != gcy
                            || core.active.z[zs] as i32 != storey
                            || core.active.hp[zs] == 0
                        {
                            continue;
                        }
                        let (zx, zy) = (core.active.x[zs], core.active.y[zs]);
                        let feet = knox_box3d::Vec3::new(zx, zy, floor_z);
                        let vel = knox_box3d::Vec3::new(core.active.vx[zs], core.active.vy[zs], 0.0);
                        let car_speed = self.physics.lin_vel[b].len();
                        let Some(hit) = self.physics.impact_agent(
                            b,
                            feet,
                            ZOMBIE_RADIUS_M,
                            ZOMBIE_HEIGHT_M,
                            ZOMBIE_MASS_KG,
                            vel,
                            VEHICLE_RESTITUTION,
                        ) else {
                            continue;
                        };
                        m.vehicle_contacts += 1;
                        // Push the zombie out of the chassis (if the tile it lands on is walkable).
                        let push = hit.penetration + 0.01;
                        let nx = zx + hit.normal.x * push;
                        let ny = zy + hit.normal.y * push;
                        if core.chunks.can_step_tile(zx.floor() as i32, zy.floor() as i32, nx.floor() as i32, ny.floor() as i32, storey) {
                            core.active.x[zs] = nx;
                            core.active.y[zs] = ny;
                        }
                        core.active.vx[zs] = hit.agent_vel_after.x;
                        core.active.vy[zs] = hit.agent_vel_after.y;
                        let recently_hit = core.active.state[zs] == ZSTATE_RAGDOLL_DOWN && core.active.timer[zs] > 140;
                        if car_speed < min_speed || recently_hit {
                            continue;
                        }
                        let dv = (hit.agent_vel_after - vel).len();
                        let dmg = (dmg_k * dv * dv).min(u16::MAX as f32) as u16;
                        if dmg == 0 {
                            continue;
                        }
                        m.vehicle_hits += 1;
                        core.active.hp[zs] = core.active.hp[zs].saturating_sub(dmg);
                        if core.active.hp[zs] == 0 {
                            m.vehicle_kills += 1;
                            any_dead = true;
                        } else {
                            core.active.state[zs] = ZSTATE_RAGDOLL_DOWN;
                            core.active.timer[zs] = RAGDOLL_DOWN_HOLD;
                        }
                    }
                }
            }
        }
        if any_dead {
            self.reap_dead();
        } else if m.vehicle_contacts > 0 {
            self.core_mut().active.grid_dirty = true;
        }
    }

    /// Traces a wall-occluded weapon ray/arc against nearby active zombies.
    #[allow(clippy::too_many_arguments)]
    fn resolve_attack(
        &mut self,
        attacker_slot: usize,
        origin_tile: (f32, f32, i8),
        yaw: f32,
        pitch: f32,
        range: f32,
        kind: AttackKind,
        base_damage: f32,
        m: &mut TickMetrics,
    ) {
        let (px, py, pz) = origin_tile;
        let (sy, cy) = sin_cos_det(yaw);

        let cx0 = ((px - range).floor() as i32) >> 3;
        let cx1 = ((px + range).floor() as i32) >> 3;
        let cy0 = ((py - range).floor() as i32) >> 3;
        let cy1 = ((py + range).floor() as i32) >> 3;
        let r2 = range * range;

        let mut best: Option<(f32, usize)> = None;

        for gcy in cy0..=cy1 {
            for gcx in cx0..=cx1 {
                let b = hash_cell2d(gcx, gcy);
                let mut cur = self.core().active.grid.head[b];
                while cur != EMPTY_SLOT {
                    let zs = cur as usize;
                    cur = self.core().active.grid.next[zs];
                    let zx = self.core().active.x[zs];
                    let zy = self.core().active.y[zs];
                    let zz = self.core().active.z[zs];
                    if self.core().active.grid.cell_x[zs] != gcx
                        || self.core().active.grid.cell_y[zs] != gcy
                        || zz != pz
                        || self.core().active.hp[zs] == 0
                    {
                        continue;
                    }
                    let dx = zx - px;
                    let dy = zy - py;
                    let d2 = dx * dx + dy * dy;
                    if d2 > r2 || d2 < 1e-6 {
                        continue;
                    }
                    let along = dx * cy + dy * sy;
                    if along <= 0.0 {
                        continue;
                    }
                    let perp = dx * sy - dy * cy;
                    let cyl_r = if kind == AttackKind::Shot { 0.78 } else { 1.15 };
                    if perp * perp > cyl_r * cyl_r {
                        continue;
                    }
                    let d = d2.sqrt();
                    if along / d < 0.35 {
                        continue;
                    }
                    if ray_crossings(
                        &self.core().chunks,
                        (px, py),
                        (zx, zy),
                        pz as i32,
                        RayMode::Physical,
                        1,
                    ) != 0
                    {
                        continue;
                    }

                    if best.is_none_or(|(bd, _)| d < bd) {
                        best = Some((d, zs));
                    }
                }
            }
        }

        let Some((_, zs)) = best else {
            return;
        };
        let is_headshot = pitch > 0.12 && matches!(kind, AttackKind::Shot | AttackKind::Melee);
        let mult = if is_headshot { 2.2 } else { 1.0 };
        let dmg = (base_damage * mult).round() as u16;

        let c = self.core_mut();
        if is_headshot && dmg > 0 {
            m.headshots += 1;
            c.ledger.headshots_total += 1;
        }
        c.active.hp[zs] = c.active.hp[zs].saturating_sub(dmg);
        if c.active.hp[zs] == 0 {
            c.players.kills[attacker_slot] = c.players.kills[attacker_slot].wrapping_add(1);
            m.zombies_killed += 1;
        } else if kind == AttackKind::Kick {
            c.active.state[zs] = ZSTATE_RAGDOLL_DOWN;
            c.active.timer[zs] = RAGDOLL_DOWN_HOLD;
        } else {
            c.active.state[zs] = ZSTATE_STAGGERED;
            c.active.timer[zs] = 24;
        }
    }

    fn finish_tick(&mut self, m: &mut TickMetrics) {
        let dt = self.core().cfg.dt;
        let stride = self.core().cfg.horde_stride.max(1);

        let mut t = std::time::Instant::now();
        let mut lap = |m: &mut TickMetrics, k: usize| {
            m.phase_us[k] = t.elapsed().as_micros() as u32;
            t = std::time::Instant::now();
        };

        // 1. Vehicles and rigid bodies (`knox-box3d`), and vehicle-zombie impacts.
        self.step_vehicles(m);
        lap(m, 3);

        // 2. Apply structural door/window/wall thump damage
        {
            let c = self.core_mut();
            c.nsounds = 0;
            for i in 0..c.pending_edge_hits.len() {
                let e = c.pending_edge_hits[i];
                if c.cfg.walls_hold && !edge_is_opening(&c.chunks, e) {
                    m.edges_held += 1;
                    continue;
                }
                m.edges_damaged += 1;
                if c.chunks.damage_edge(e.tx, e.ty, e.z as i32, e.north, 8) {
                    m.edges_breached += 1;
                    c.breached_edges.push(e);
                }
            }
            c.pending_edge_hits.clear();
        }
        lap(m, 4);

        // 3. Step map-wide hordes (`knox-horde::Sim`) and execute two-tier handover on `stride`!
        let cur_tick = self.core().tick;
        if cur_tick % stride == 0 {
            let (demoted, promoted, h_stats, h_us) = self.sync_and_step_hordes();
            m.phase_us[7..11].copy_from_slice(&h_us);
            m.demoted = demoted;
            m.promoted = promoted;
            m.horde_merges = h_stats.merges;
            m.horde_splits = h_stats.splits;
            m.mega_welds = h_stats.welded;
            m.replenished = h_stats.replenished;
        }
        lap(m, 5);

        // 4. Rebuild active spatial grid & advance clock
        let c = Arc::get_mut(&mut self.core).expect("unique SimCore");
        c.active.rebuild_grid();
        lap(m, 6);
        c.tick = c.tick.wrapping_add(1);
        c.time_s += dt as f64;

        m.players = c.players.n as u32;
        m.active_zombies = c.active.n as u32;
        (m.hordes, m.horde_zombies) = self.horde.counts();
        c.last_metrics = *m;
    }

    /// On a stride tick: takes the horde step launched one stride ago (it ran on the horde-tier
    /// thread while the ticks in between went on), turns its orders into active zombies, demotes
    /// far active zombies, syncs players and weather, and launches the next step.
    /// Returns (demoted, promoted, the finished step's counters, phase microseconds
    /// [demote, sync, waiting for the step, orders]).
    fn sync_and_step_hordes(&mut self) -> (u32, u32, knox_horde::TickStats, [u32; 4]) {
        let mut h_us = [0u32; 4];
        let mut demoted = 0u32;
        let mut promoted = 0u32;

        // Take the step launched one stride ago.
        let t = std::time::Instant::now();
        let h_stats = self.horde.take();
        if h_stats.replenished > 0 {
            self.core_mut().ledger.replenished[0] += h_stats.replenished as u64;
        }
        h_us[2] = t.elapsed().as_micros() as u32;

        let t = std::time::Instant::now();
        // Pass D: Materialize every `Order` the finished step issued into `ActiveSoA` (or return overflow cleanly!)
        let n_orders = self.horde.view().orders().len();
        for oi in 0..n_orders {
            let ord = self.horde.view().orders()[oi];
            let mut target_xy = (ord.x + ord.heading_x * 12.0, ord.y + ord.heading_y * 12.0);
            let hint_slot = self.core().players.slot_of(ord.player);
            if let Some(pslot) = hint_slot {
                target_xy = (self.core().players.x[pslot], self.core().players.y[pslot]);
            }
            let init_st = if ord.alerted {
                ZSTATE_INVESTIGATING
            } else {
                ZSTATE_SHAMBLING
            };
            let tkey = self.core().tick_key();
            let mut leftover = [0u32; KINDS];
            let mut any_leftover = false;

            {
                let c = self.core_mut();
                for (k, (&nk, left)) in ord.kinds.iter().zip(leftover.iter_mut()).enumerate() {
                    for s_i in 0..nk {
                        let jseed = mix64(
                            tkey ^ ((oi as u64) << 20) ^ ((k as u64) << 12) ^ (s_i as u64),
                        );
                        let ang = unit_f32(jseed) * core::f32::consts::TAU;
                        let rad = 1.6 * unit_f32(jseed << 16);
                        let (sn, cs) = sin_cos_det(ang);
                        let mut sx = ord.x + cs * rad;
                        let mut sy = ord.y + sn * rad;
                        if !world_walkable_at(&c.world, sx, sy) {
                            sx = ord.x;
                            sy = ord.y;
                        }
                        if let Some(spawn_idx) = c.active.spawn(
                            sx,
                            sy,
                            0,
                            k as u8,
                            ord.origin,
                            init_st,
                            target_xy.0,
                            target_xy.1,
                        ) {
                            if let Some(pslot) = hint_slot {
                                c.active.near_player_hint[spawn_idx] = pslot as u16;
                            }
                            c.ledger.promoted_total += 1;
                            promoted += 1;
                        } else {
                            *left += 1;
                            any_leftover = true;
                        }
                    }
                }
            }
            if any_leftover {
                let _ = self.horde.get_mut().absorb_kinds(ord.x, ord.y, leftover);
            }
        }

        h_us[3] = t.elapsed().as_micros() as u32;

        let t = std::time::Instant::now();
        // Pass A: Count `active_near` per player and demote far `ActiveSoA` zombies back to `knox-horde`
        {
            let c = Arc::get_mut(&mut self.core).expect("unique SimCore");
            let mut horde = self.horde.get_mut();
            c.players.active_near[..c.players.n].fill(0);
            let demote_r = c.cfg.demote_radius;
            let demote_r2 = demote_r * demote_r;
            let demote_cells = ((demote_r / 128.0).ceil() as i32).clamp(1, 3);

            let mut zi = 0usize;
            while zi < c.active.n {
                let zx = c.active.x[zi];
                let zy = c.active.y[zi];

                // Fast O(1) temporal coherence check: 99%+ of active zombies remain near their hinted player!
                let mut found_p: Option<usize> = None;
                let hint = c.active.near_player_hint[zi] as usize;
                if hint < c.players.n && (c.players.flags[hint] & PFLAG_ALIVE != 0) {
                    let dx = c.players.x[hint] - zx;
                    let dy = c.players.y[hint] - zy;
                    if dx * dx + dy * dy <= demote_r2 {
                        found_p = Some(hint);
                    }
                }

                if found_p.is_none() && c.players.n > 0 {
                    let mut nearest_p: Option<(f32, usize)> = None;
                    if c.players.n <= 32 {
                        for p in 0..c.players.n {
                            if c.players.flags[p] & PFLAG_ALIVE == 0 {
                                continue;
                            }
                            let dx = c.players.x[p] - zx;
                            let dy = c.players.y[p] - zy;
                            let d2 = dx * dx + dy * dy;
                            if d2 <= demote_r2 && nearest_p.is_none_or(|(bd, _)| d2 < bd) {
                                nearest_p = Some((d2, p));
                            }
                        }
                    } else {
                        let zcx = (zx.floor() as i32) >> 7;
                        let zcy = (zy.floor() as i32) >> 7;
                        for dcy in -demote_cells..=demote_cells {
                            for dcx in -demote_cells..=demote_cells {
                                let b = hash_cell2d(zcx + dcx, zcy + dcy);
                                let mut cur = c.players.demote_grid.head[b];
                                while cur != EMPTY_SLOT {
                                    let p = cur as usize;
                                    cur = c.players.demote_grid.next[p];
                                    if c.players.demote_grid.cell_x[p] != zcx + dcx
                                        || c.players.demote_grid.cell_y[p] != zcy + dcy
                                        || (c.players.flags[p] & PFLAG_ALIVE == 0)
                                    {
                                        continue;
                                    }
                                    let dx = c.players.x[p] - zx;
                                    let dy = c.players.y[p] - zy;
                                    let d2 = dx * dx + dy * dy;
                                    if d2 <= demote_r2 && nearest_p.is_none_or(|(bd, _)| d2 < bd) {
                                        nearest_p = Some((d2, p));
                                    }
                                }
                            }
                        }
                    }
                    found_p = nearest_p.map(|(_, p)| p);
                }

                if let Some(p) = found_p {
                    c.active.near_player_hint[zi] = p as u16;
                    c.players.active_near[p] = c.players.active_near[p].saturating_add(1);
                    zi += 1;
                } else {
                    let k = (c.active.kind[zi] as usize) & (KINDS - 1);
                    let mut kinds = [0u32; KINDS];
                    kinds[k] = 1;
                    if horde.absorb_kinds(zx, zy, kinds) == 1 {
                        c.active.swap_remove(zi);
                        c.ledger.demoted_total += 1;
                        demoted += 1;
                    } else {
                        zi += 1;
                    }
                }
            }
        }

        h_us[0] = t.elapsed().as_micros() as u32;

        let t = std::time::Instant::now();
        // Pass B: Sync players & weather into `knox-horde`, respecting global `ActiveSoA` capacity!
        {
            let c = &*self.core;
            let mut horde = self.horde.get_mut();
            let day = (c.time_s / 86_400.0) as u32;
            let hour = ((c.time_s % 86_400.0) / 3600.0) as f32;
            horde.set_time(day, hour);
            horde.set_weather(c.rain, c.fog);

            let mut free_active = c.active.capacity.saturating_sub(c.active.n) as u32;
            for p in 0..c.players.n {
                if c.players.flags[p] & PFLAG_ALIVE == 0 {
                    let _ = horde.player_remove(c.players.id[p]);
                    continue;
                }
                let want_cap = c.cfg.per_player_active_cap as u32;
                let present = c.players.active_near[p] as u32;
                let room = want_cap.saturating_sub(present);
                let budget = room
                    .min(c.cfg.per_player_promote_budget as u32)
                    .min(free_active);
                free_active = free_active.saturating_sub(budget);
                let _ = horde.player_set(HordePlayer {
                    id: c.players.id[p],
                    x: c.players.x[p],
                    y: c.players.y[p],
                    present,
                    cap: want_cap,
                    budget,
                });
            }
        }

        // Pass C: launch the next step (parallel inside `knox-horde` when there are >= 512 hordes).
        self.horde.launch();
        h_us[1] = t.elapsed().as_micros() as u32;
        (demoted, promoted, h_stats, h_us)
    }

    /// Deterministic 64-bit digest of the whole simulation: the two [`KnoxSim::state_hash_parts`]
    /// mixed.
    pub fn state_hash(&self) -> u64 {
        let [a, w] = self.state_hash_parts();
        mix64(a ^ w.rotate_left(21).wrapping_mul(0x9E37_79B9_7F4A_7C15))
    }

    /// The state hash in parts, so a divergence names its side: `[actors, world]`.
    /// Actors: players, active zombies, `knox-horde`, ledger and rigid bodies. World: the
    /// `ChunkStore`'s damaged edges in key order and every chunk's revision and tiles.
    pub fn state_hash_parts(&self) -> [u64; 2] {
        let fold = |h: &mut u64, v: u64| *h = mix64(*h ^ v.wrapping_mul(0x9E37_79B9_7F4A_7C15));
        let c = self.core();
        let mut w = mix64(0x57_4F_52_4C_44);
        for (k, e) in c.chunks.edges_iter() {
            fold(&mut w, (k.tx as u32 as u64) | ((k.ty as u32 as u64) << 32));
            fold(
                &mut w,
                (k.z as u8 as u64) | ((k.north as u64) << 8) | ((e.hp as u64) << 16) | ((e.max_hp as u64) << 32) | ((e.is_door as u64) << 48),
            );
        }
        for ch in c.chunks.chunks_iter() {
            fold(&mut w, (ch.cx as u32 as u64) | ((ch.cy as u32 as u64) << 32));
            fold(&mut w, (ch.revision as u64) | ((ch.min_z as u8 as u64) << 32) | ((ch.max_z as u8 as u64) << 40));
            for lvl in &ch.levels {
                for q in lvl.tiles.chunks(4) {
                    let mut v = 0u64;
                    for (i, t) in q.iter().enumerate() {
                        v |= (*t as u64) << (16 * i);
                    }
                    fold(&mut w, v);
                }
            }
        }
        [self.actors_hash(), w]
    }

    /// Players, active zombies, `knox-horde` state, the ledger and rigid bodies (what
    /// `state_hash` covered before the world and ragdoll parts).
    fn actors_hash(&self) -> u64 {
        let c = self.core();
        let mut h = mix64(c.seed ^ c.tick ^ self.horde.view().hash() ^ self.horde.schedule_hash());
        let fold = |h: &mut u64, v: u64| *h = mix64(*h ^ v.wrapping_mul(0x9E37_79B9_7F4A_7C15));

        fold(&mut h, c.players.n as u64);
        for i in 0..c.players.n {
            fold(&mut h, c.players.id[i] as u64);
            fold(&mut h, c.players.x[i].to_bits() as u64);
            fold(&mut h, c.players.y[i].to_bits() as u64);
            fold(
                &mut h,
                (c.players.z[i] as u8 as u64) | ((c.players.hp[i] as u64) << 8),
            );
            fold(&mut h, c.players.kills[i] as u64);
        }

        fold(&mut h, c.active.n as u64);
        for i in 0..c.active.n {
            fold(&mut h, c.active.id[i] as u64);
            fold(&mut h, c.active.x[i].to_bits() as u64);
            fold(&mut h, c.active.y[i].to_bits() as u64);
            fold(
                &mut h,
                (c.active.z[i] as u8 as u64)
                    | ((c.active.state[i] as u64) << 8)
                    | ((c.active.kind[i] as u64) << 16)
                    | ((c.active.hp[i] as u64) << 24),
            );
        }

        for k in 0..KINDS {
            fold(&mut h, c.ledger.expected_alive_by_kind()[k]);
            fold(&mut h, c.ledger.killed[k]);
        }
        fold(&mut h, self.physics.n as u64);
        for i in 0..self.physics.n {
            let p = self.physics.pos[i];
            let q = self.physics.rot[i];
            fold(&mut h, (p.x.to_bits() as u64) | ((p.y.to_bits() as u64) << 32));
            fold(&mut h, (p.z.to_bits() as u64) | ((q.w.to_bits() as u64) << 32));
            fold(&mut h, (q.x.to_bits() as u64) | ((q.z.to_bits() as u64) << 32));
        }
        h
    }

    /// Audits `knox-horde` invariants AND unified two-tier per-kind population conservation!
    pub fn audit(&self) -> Result<(), String> {
        self.horde.view().audit()?;
        let c = self.core();
        let active_kinds = c.active.counts_by_kind();
        let horde_kinds = self.horde.view().zombies_by_kind();
        let mut expected = c.ledger.expected_alive_by_kind();
        // A finished step whose result is not taken yet may have let newcomers in already.
        expected[0] += self.horde.pending_stats().replenished as u64;

        let transit = self.horde.in_transit_by_kind();
        for k in 0..KINDS {
            let actual = active_kinds[k] + horde_kinds[k] + transit[k];
            if actual != expected[k] {
                return Err(format!(
                    "unified ledger mismatch for kind {k}: active({}) + horde({}) + in transit({}) = {} != expected({})",
                    active_kinds[k], horde_kinds[k], transit[k], actual, expected[k]
                ));
            }
        }
        for i in 0..c.active.n {
            if !(c.active.x[i].is_finite() && c.active.y[i].is_finite()) {
                return Err(format!("active zombie {i} has non-finite position"));
            }
            if c.active.hp[i] == 0 {
                return Err(format!("dead active zombie {i} remained in live pool"));
            }
        }
        Ok(())
    }
}
