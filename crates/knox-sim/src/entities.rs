//! Flat Structure-of-Arrays (SoA) pools, spatial hash grids, inputs, and the conservation ledger.

use knox_world::EdgeKey;

pub const KINDS: usize = 4;
pub const KIND_WALKER: u8 = 0;
pub const KIND_FAST_SHAMBLER: u8 = 1;
pub const KIND_SPRINTER: u8 = 2;
pub const KIND_CRAWLER: u8 = 3;

pub const MAX_TICK_SOUNDS: usize = 256;

// Player input action bits
pub const ACT_SPRINT: u16 = 1 << 0;
pub const ACT_CROUCH: u16 = 1 << 1;
pub const ACT_MELEE: u16 = 1 << 2;
pub const ACT_FIRE: u16 = 1 << 3;
pub const ACT_TOGGLE_DOOR: u16 = 1 << 4;
pub const ACT_SHOUT: u16 = 1 << 5;
pub const ACT_USE_STAIRS_UP: u16 = 1 << 6;
pub const ACT_USE_STAIRS_DOWN: u16 = 1 << 7;
pub const ACT_SHOVE: u16 = 1 << 8;
pub const ACT_KICK: u16 = 1 << 9;

// Player state flags
pub const PFLAG_ALIVE: u16 = 1 << 0;
pub const PFLAG_SPRINTING: u16 = 1 << 1;
pub const PFLAG_CROUCHING: u16 = 1 << 2;
pub const PFLAG_FIRED_THIS_TICK: u16 = 1 << 3;
pub const PFLAG_SWUNG_THIS_TICK: u16 = 1 << 4;

// Active zombie states
pub const ZSTATE_IDLE: u8 = 0;
pub const ZSTATE_SHAMBLING: u8 = 1;
pub const ZSTATE_CHASING: u8 = 2;
pub const ZSTATE_INVESTIGATING: u8 = 3;
pub const ZSTATE_THUMPING: u8 = 4;
pub const ZSTATE_CRAWLING: u8 = 5;
pub const ZSTATE_STAGGERED: u8 = 6;
pub const ZSTATE_RAGDOLL_DOWN: u8 = 7;

#[inline]
pub const fn kind_speed(kind: u8) -> f32 {
    match kind {
        KIND_WALKER => 1.65,
        KIND_FAST_SHAMBLER => 2.45,
        KIND_SPRINTER => 5.50,
        KIND_CRAWLER => 0.78,
        _ => 1.65,
    }
}

#[inline]
pub const fn kind_max_hp(kind: u8) -> u16 {
    match kind {
        KIND_WALKER => 100,
        KIND_FAST_SHAMBLER => 110,
        KIND_SPRINTER => 90,
        KIND_CRAWLER => 65,
        _ => 100,
    }
}

/// Authoritative client command submitted for the next 60 Hz server tick.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PlayerInput {
    pub player_id: u32,
    pub seq: u32,
    pub move_x: f32,
    pub move_y: f32,
    pub aim_rad: f32,
    /// Vertical aim pitch in radians (`-pi/2..=pi/2`; `0.0` aims chest/head level).
    pub aim_pitch: f32,
    pub actions: u16,
    pub door_north: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct SoundEvent {
    pub x: f32,
    pub y: f32,
    pub z: i8,
    pub radius: f32,
    pub source_player: u32,
}

/// Ironclad conservation ledger across `knox-horde` + `ActiveSoA` + `Killed`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PopulationLedger {
    pub seeded: [u64; KINDS],
    pub replenished: [u64; KINDS],
    pub spawned_direct: [u64; KINDS],
    pub killed: [u64; KINDS],
    pub promoted_total: u64,
    pub demoted_total: u64,
    pub headshots_total: u64,
}

impl PopulationLedger {
    #[inline]
    pub fn expected_alive_by_kind(&self) -> [u64; KINDS] {
        let mut out = [0u64; KINDS];
        for (k, o) in out.iter_mut().enumerate() {
            *o = self.seeded[k] + self.replenished[k] + self.spawned_direct[k] - self.killed[k];
        }
        out
    }

    #[inline]
    pub fn expected_alive_total(&self) -> u64 {
        self.expected_alive_by_kind().iter().sum()
    }

    #[inline]
    pub fn total_killed(&self) -> u64 {
        self.killed.iter().sum()
    }
}

/// Counters emitted by a single 60 Hz tick.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TickMetrics {
    pub tick: u64,
    pub players: u32,
    pub active_zombies: u32,
    pub hordes: u32,
    pub horde_zombies: u64,
    pub inputs_applied: u32,
    pub anti_cheat_clamps: u32,
    pub shots_fired: u32,
    pub melee_swings: u32,
    pub headshots: u32,
    pub zombies_killed: u32,
    pub edges_damaged: u32,
    pub edges_breached: u32,
    /// Thumps on a plain wall that `SimConfig::walls_hold` left undamaged.
    pub edges_held: u32,
    pub promoted: u32,
    pub demoted: u32,
    pub horde_merges: u32,
    pub horde_splits: u32,
    pub mega_welds: u32,
    pub replenished: u32,
    pub sounds_processed: u32,
    pub vehicles_awake: u32,
    /// Zombies a vehicle touched this tick (pushes included).
    pub vehicle_contacts: u32,
    /// Hits fast enough to hurt (knockdown or kill).
    pub vehicle_hits: u32,
    pub vehicle_kills: u32,
    pub flow_builds: u32,
    pub flow_fields: u32,
    /// Players that wanted a flow field this tick but found the pool full (their zombies steer straight).
    pub flow_fields_denied: u32,
    /// Goal rebuilds postponed to a later tick by `flow_max_builds_per_tick`.
    pub flow_builds_deferred: u32,
    /// Wall-clock time spent building flow fields this tick (microseconds; not part of the state).
    pub flow_build_us: u32,
    /// Wall-clock microseconds per tick phase (diagnostics only, not part of the state):
    /// see `PHASE_NAMES`.
    pub phase_us: [u32; PHASES],
}

pub const PHASES: usize = 11;
/// `hordes` is the whole horde update; `h_*` are its parts (demote far zombies, sync players,
/// step the horde tier, turn its orders into active zombies).
pub const PHASE_NAMES: [&str; PHASES] = [
    "inputs_combat", "flow", "active", "vehicles", "edges", "hordes", "grid", "h_demote", "h_sync", "h_step",
    "h_orders",
];

pub const SPATIAL_BUCKETS: usize = 65_536;
pub const SPATIAL_MASK: usize = SPATIAL_BUCKETS - 1;
pub const EMPTY_SLOT: u32 = u32::MAX;

#[inline]
pub const fn hash_cell2d(cx: i32, cy: i32) -> usize {
    let h = (cx as u32)
        .wrapping_mul(0x9E37_79B1)
        .wrapping_add((cy as u32).wrapping_mul(0x85EB_CA77));
    ((h ^ (h >> 16)) as usize) & SPATIAL_MASK
}

#[derive(Clone, Debug)]
pub struct SpatialGrid {
    pub cell_shift: u32,
    pub head: Vec<u32>,
    pub next: Vec<u32>,
    pub cell_x: Vec<i32>,
    pub cell_y: Vec<i32>,
    pub touched: Vec<u32>,
}

impl SpatialGrid {
    pub fn new(capacity: usize, cell_shift: u32) -> Self {
        Self {
            cell_shift,
            head: vec![EMPTY_SLOT; SPATIAL_BUCKETS],
            next: vec![EMPTY_SLOT; capacity],
            cell_x: vec![0; capacity],
            cell_y: vec![0; capacity],
            touched: Vec::with_capacity(SPATIAL_BUCKETS.min(capacity.max(64))),
        }
    }

    #[inline]
    pub fn clear(&mut self) {
        for &b in &self.touched {
            self.head[b as usize] = EMPTY_SLOT;
        }
        self.touched.clear();
    }

    #[inline]
    pub fn rebuild(&mut self, xs: &[f32], ys: &[f32], n: usize) {
        self.clear();
        let shift = self.cell_shift;
        for i in 0..n {
            let cx = (xs[i].floor() as i32) >> shift;
            let cy = (ys[i].floor() as i32) >> shift;
            self.cell_x[i] = cx;
            self.cell_y[i] = cy;
            let b = hash_cell2d(cx, cy);
            if self.head[b] == EMPTY_SLOT {
                self.touched.push(b as u32);
            }
            self.next[i] = self.head[b];
            self.head[b] = i as u32;
        }
    }
}

#[derive(Clone, Debug)]
pub struct PlayerSoA {
    pub capacity: usize,
    pub n: usize,
    pub id: Vec<u32>,
    pub x: Vec<f32>,
    pub y: Vec<f32>,
    pub vx: Vec<f32>,
    pub vy: Vec<f32>,
    pub z: Vec<i8>,
    pub aim_rad: Vec<f32>,
    pub hp: Vec<u16>,
    pub stamina: Vec<u16>,
    pub flags: Vec<u16>,
    pub cooldown: Vec<u8>,
    pub last_seq: Vec<u32>,
    pub kills: Vec<u32>,
    pub active_near: Vec<u16>,
    pub violations: Vec<u16>,
    pub grid: SpatialGrid,
    pub demote_grid: SpatialGrid,
}

impl PlayerSoA {
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity,
            n: 0,
            id: vec![0; capacity],
            x: vec![0.0; capacity],
            y: vec![0.0; capacity],
            vx: vec![0.0; capacity],
            vy: vec![0.0; capacity],
            z: vec![0; capacity],
            aim_rad: vec![0.0; capacity],
            hp: vec![0; capacity],
            stamina: vec![0; capacity],
            flags: vec![0; capacity],
            cooldown: vec![0; capacity],
            last_seq: vec![0; capacity],
            kills: vec![0; capacity],
            active_near: vec![0; capacity],
            violations: vec![0; capacity],
            grid: SpatialGrid::new(capacity, 3),
            demote_grid: SpatialGrid::new(capacity, 7),
        }
    }

    #[inline]
    pub fn rebuild_grids(&mut self) {
        self.grid.rebuild(&self.x, &self.y, self.n);
        self.demote_grid.rebuild(&self.x, &self.y, self.n);
    }

    #[inline]
    pub fn slot_of(&self, player_id: u32) -> Option<usize> {
        self.id[..self.n].binary_search(&player_id).ok()
    }

    pub fn upsert(&mut self, player_id: u32, x: f32, y: f32, z: i8) -> Option<usize> {
        if !(x.is_finite() && y.is_finite()) {
            return None;
        }
        match self.id[..self.n].binary_search(&player_id) {
            Ok(slot) => {
                self.x[slot] = x;
                self.y[slot] = y;
                self.z[slot] = z;
                self.flags[slot] |= PFLAG_ALIVE;
                if self.hp[slot] == 0 {
                    self.hp[slot] = 100;
                }
                Some(slot)
            }
            Err(at) => {
                if self.n >= self.capacity {
                    return None;
                }
                let n = self.n;
                self.id.copy_within(at..n, at + 1);
                self.x.copy_within(at..n, at + 1);
                self.y.copy_within(at..n, at + 1);
                self.vx.copy_within(at..n, at + 1);
                self.vy.copy_within(at..n, at + 1);
                self.z.copy_within(at..n, at + 1);
                self.aim_rad.copy_within(at..n, at + 1);
                self.hp.copy_within(at..n, at + 1);
                self.stamina.copy_within(at..n, at + 1);
                self.flags.copy_within(at..n, at + 1);
                self.cooldown.copy_within(at..n, at + 1);
                self.last_seq.copy_within(at..n, at + 1);
                self.kills.copy_within(at..n, at + 1);
                self.active_near.copy_within(at..n, at + 1);
                self.violations.copy_within(at..n, at + 1);

                self.id[at] = player_id;
                self.x[at] = x;
                self.y[at] = y;
                self.vx[at] = 0.0;
                self.vy[at] = 0.0;
                self.z[at] = z;
                self.aim_rad[at] = 0.0;
                self.hp[at] = 100;
                self.stamina[at] = 1_000;
                self.flags[at] = PFLAG_ALIVE;
                self.cooldown[at] = 0;
                self.last_seq[at] = 0;
                self.kills[at] = 0;
                self.active_near[at] = 0;
                self.violations[at] = 0;
                self.n += 1;
                Some(at)
            }
        }
    }

    pub fn remove(&mut self, player_id: u32) -> bool {
        let Ok(at) = self.id[..self.n].binary_search(&player_id) else {
            return false;
        };
        let n = self.n;
        self.id.copy_within(at + 1..n, at);
        self.x.copy_within(at + 1..n, at);
        self.y.copy_within(at + 1..n, at);
        self.vx.copy_within(at + 1..n, at);
        self.vy.copy_within(at + 1..n, at);
        self.z.copy_within(at + 1..n, at);
        self.aim_rad.copy_within(at + 1..n, at);
        self.hp.copy_within(at + 1..n, at);
        self.stamina.copy_within(at + 1..n, at);
        self.flags.copy_within(at + 1..n, at);
        self.cooldown.copy_within(at + 1..n, at);
        self.last_seq.copy_within(at + 1..n, at);
        self.kills.copy_within(at + 1..n, at);
        self.active_near.copy_within(at + 1..n, at);
        self.violations.copy_within(at + 1..n, at);
        self.n -= 1;
        true
    }
}

#[derive(Clone, Debug)]
pub struct ActiveSoA {
    pub capacity: usize,
    pub n: usize,
    pub next_net_id: u32,
    pub id: Vec<u32>,
    pub x: Vec<f32>,
    pub y: Vec<f32>,
    pub vx: Vec<f32>,
    pub vy: Vec<f32>,
    pub goal_x: Vec<f32>,
    pub goal_y: Vec<f32>,
    pub z: Vec<i8>,
    pub state: Vec<u8>,
    pub kind: Vec<u8>,
    pub origin: Vec<u8>,
    pub hp: Vec<u16>,
    pub timer: Vec<u16>,
    pub target_player: Vec<u16>,
    pub near_player_hint: Vec<u16>,
    pub grid: SpatialGrid,
    pub grid_dirty: bool,
}

impl ActiveSoA {
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity,
            n: 0,
            next_net_id: 1,
            id: vec![0; capacity],
            x: vec![0.0; capacity],
            y: vec![0.0; capacity],
            vx: vec![0.0; capacity],
            vy: vec![0.0; capacity],
            goal_x: vec![0.0; capacity],
            goal_y: vec![0.0; capacity],
            z: vec![0; capacity],
            state: vec![ZSTATE_IDLE; capacity],
            kind: vec![KIND_WALKER; capacity],
            origin: vec![0; capacity],
            hp: vec![100; capacity],
            timer: vec![0; capacity],
            target_player: vec![u16::MAX; capacity],
            near_player_hint: vec![u16::MAX; capacity],
            grid: SpatialGrid::new(capacity, 3),
            grid_dirty: false,
        }
    }

    #[inline]
    pub fn rebuild_grid(&mut self) {
        self.grid.rebuild(&self.x, &self.y, self.n);
        self.grid_dirty = false;
    }

    #[inline]
    // Nine arguments on purpose: the spawn record's fields, as the FFI passes them.
    #[allow(clippy::too_many_arguments)]
    pub fn spawn(
        &mut self,
        x: f32,
        y: f32,
        z: i8,
        kind: u8,
        origin: u8,
        state: u8,
        gx: f32,
        gy: f32,
    ) -> Option<usize> {
        if self.n >= self.capacity {
            return None;
        }
        let i = self.n;
        let nid = self.next_net_id;
        self.next_net_id = self.next_net_id.wrapping_add(1).max(1);
        self.id[i] = nid;
        self.x[i] = x;
        self.y[i] = y;
        self.vx[i] = 0.0;
        self.vy[i] = 0.0;
        self.goal_x[i] = gx;
        self.goal_y[i] = gy;
        self.z[i] = z;
        self.state[i] = if kind == KIND_CRAWLER {
            ZSTATE_CRAWLING
        } else {
            state
        };
        self.kind[i] = kind;
        self.origin[i] = origin;
        self.hp[i] = kind_max_hp(kind);
        self.timer[i] = 0;
        self.target_player[i] = u16::MAX;
        self.near_player_hint[i] = u16::MAX;
        self.n += 1;
        self.grid_dirty = true;
        Some(i)
    }

    #[inline]
    pub fn swap_remove(&mut self, i: usize) {
        let last = self.n - 1;
        if i != last {
            self.id[i] = self.id[last];
            self.x[i] = self.x[last];
            self.y[i] = self.y[last];
            self.vx[i] = self.vx[last];
            self.vy[i] = self.vy[last];
            self.goal_x[i] = self.goal_x[last];
            self.goal_y[i] = self.goal_y[last];
            self.z[i] = self.z[last];
            self.state[i] = self.state[last];
            self.kind[i] = self.kind[last];
            self.origin[i] = self.origin[last];
            self.hp[i] = self.hp[last];
            self.timer[i] = self.timer[last];
            self.target_player[i] = self.target_player[last];
            self.near_player_hint[i] = self.near_player_hint[last];
        }
        self.n = last;
        self.grid_dirty = true;
    }

    pub fn counts_by_kind(&self) -> [u64; KINDS] {
        let mut out = [0u64; KINDS];
        for &k in &self.kind[..self.n] {
            out[(k as usize) & (KINDS - 1)] += 1;
        }
        out
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct ActiveStepOut {
    pub x: f32,
    pub y: f32,
    pub vx: f32,
    pub vy: f32,
    pub goal_x: f32,
    pub goal_y: f32,
    pub z: i8,
    pub state: u8,
    pub timer: u16,
    pub target_player: u16,
    pub player_damage: u8,
    pub has_edge_hit: bool,
    pub edge_hit: EdgeKey,
}
