//! Every zombie the player cannot see.
//!
//! The game simulates individual zombies only near a player. Everything else on the map is this
//! crate's business: hordes that live in the places of the real map, roam, hear what happens
//! and walk towards it, migrate between places along the real roads and over the real bridges,
//! gather into mega-hordes, besiege player bases without entering them, and are handed to the
//! game as zombies to spawn when a player comes near, under a budget, and taken back when the
//! game lets them go.
//!
//! What it is built to guarantee, each of which the tests check with a control that fails:
//!
//! - **No zombie is ever created or lost by the simulation.** Every source and sink is in the
//!   [`Ledger`]; merging, splitting, welding, emerging, absorbing, saving and loading conserve
//!   the total exactly, per kind.
//! - **Deterministic.** The same seed and the same inputs give the same world, bit for bit, on
//!   one thread or several, so a server can own the simulation and a run can be replayed from
//!   its recorded inputs. Randomness is drawn per horde from its identity and the tick, never
//!   from a shared stream whose order could change.
//! - **Nothing is allocated during a tick.** All storage is sized when the simulation is made.
//! - **Water is crossed only on bridges; a route along a road stays on the road; a registered
//!   base is never entered and never spawned into.**
//! - **Saving is invisible.** A simulation loaded from a save continues exactly as the one that
//!   was saved would have.
//!
//! What it is not: the animation-bound behaviour of a zombie on screen (lunging, climbing,
//! attacking), and anything that needs the game's squares (finding walls, line of sight). Those
//! stay on the game's side of [the host interface](Sim).

#![forbid(unsafe_code)]

pub mod bake;
pub mod ground;
pub mod mapread;
pub mod math;
pub mod render;
pub mod settings;
pub mod terrain;
pub mod world;

mod pool;
mod record;
mod save;
mod tick;

use std::ops::{Deref, DerefMut};
use std::sync::Arc;

pub use ground::Ground;
pub use settings::Settings;
pub use terrain::Terrain;
pub use world::{Poi, World, NO_POI};

/// The first version called its settings `Params`.
pub type Params = Settings;

/// Kinds of zombie a horde's composition distinguishes. What each slot means is the host's
/// choice (ordinary, crawler, a district's uniform, ...); the simulation only conserves them.
pub const KINDS: usize = 4;
pub const MAX_SOUNDS: usize = 64;
/// The farthest a noise is taken to carry, in tiles.
pub const MAX_SOUND_RADIUS: f32 = 4096.0;
pub const MAX_STATIC_POIS: usize = 48;
pub const MAX_DYNAMIC_POIS: usize = 16;
pub const MAX_POIS: usize = MAX_STATIC_POIS + MAX_DYNAMIC_POIS;
pub const MAX_ZONES: usize = 64;
pub const MAX_PLAYERS: usize = 4_096;
pub const MAX_ENTRIES: usize = 64;
/// Spawn orders one tick can issue.
pub const MAX_ORDERS: usize = 8_192;
/// Version of the save format this build writes. See `save.rs`.
pub const SAVE_VERSION: u32 = 1;


/// What a horde is doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum State {
    /// Standing about, belonging nowhere.
    Idle = 0,
    /// Wandering; near its place if it has one.
    Roam = 1,
    /// Walking to something it heard.
    Investigate = 2,
    /// Travelling to a place along the roads.
    Migrate = 3,
    /// Settled at its place.
    Hold = 4,
    /// Pressing on the edge of a besieged zone.
    Siege = 5,
}

impl State {
    pub fn from_u8(v: u8) -> State {
        match v {
            0 => State::Idle,
            1 => State::Roam,
            2 => State::Investigate,
            3 => State::Migrate,
            4 => State::Hold,
            _ => State::Siege,
        }
    }
}

pub(crate) const IDLE: u8 = 0;
pub(crate) const ROAM: u8 = 1;
pub(crate) const INVESTIGATE: u8 = 2;
pub(crate) const MIGRATE: u8 = 3;
pub(crate) const HOLD: u8 = 4;
pub(crate) const SIEGE: u8 = 5;

/// Horde flag: a mega-horde, exempt from the size limit until its time runs out.
pub const FLAG_MEGA: u8 = 1;
/// Horde flag, within a tick only: it is to leave a part of itself behind at the tick's end.
pub(crate) const FLAG_SHED: u8 = 2;

/// Zone mode: hordes never enter (and so are never spawned inside).
pub const ZONE_NO_ENTRY: u8 = 1;
/// Zone mode: hordes may pass but are never handed to the game while inside.
pub const ZONE_NO_SPAWN: u8 = 2;
/// Zone mode: hordes nearby are drawn to its edge and press on it.
pub const ZONE_BESIEGE: u8 = 4;

/// A rectangle the host registers: a player base, a safe area, a place under siege.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Zone {
    pub id: u32,
    pub x0: f32,
    pub y0: f32,
    pub x1: f32,
    pub y1: f32,
    pub mode: u8,
    /// Zombies pressing on the zone's edge at the end of the last tick: what the host turns
    /// into damage to walls.
    pub pressure: u32,
}

impl Zone {
    #[inline]
    pub fn contains(&self, x: f32, y: f32) -> bool {
        x >= self.x0 && x < self.x1 && y >= self.y0 && y < self.y1
    }

    /// Distance from a point to the rectangle; zero inside.
    #[inline]
    pub fn distance(&self, x: f32, y: f32) -> f32 {
        let (dx, dy) = ((self.x0 - x).max(x - self.x1).max(0.0), (self.y0 - y).max(y - self.y1).max(0.0));
        (dx * dx + dy * dy).sqrt()
    }
}

/// A player as the host reports them.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Player {
    pub id: u32,
    pub x: f32,
    pub y: f32,
    /// Zombies the game currently has alive near this player.
    pub present: u32,
    /// The most it wants there.
    pub cap: u32,
    /// The most it accepts per tick.
    pub budget: u32,
}

/// A noise in the world: where, and the radius in tiles at which the game says it can be heard
/// across open ground.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Sound {
    pub x: f32,
    pub y: f32,
    pub radius: f32,
}

/// Zombies handed over to the game: spawn `count` of them around `(x, y)`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Order {
    /// The player they are for; `u32::MAX` when taken by [`Core::emerge`].
    pub player: u32,
    pub x: f32,
    pub y: f32,
    pub count: u32,
    /// How many of each kind; sums to `count`.
    pub kinds: [u32; KINDS],
    pub heading_x: f32,
    pub heading_y: f32,
    /// They were after a noise or pressing on a base.
    pub alerted: bool,
    /// The kind of district the horde first belonged to (`world::KIND_*`), for dressing them.
    pub origin: u8,
}

/// The first version called an order a `Spawn`.
pub type Spawn = Order;

/// Counters of what one tick did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TickStats {
    pub heard: u32,
    pub merges: u32,
    pub splits: u32,
    pub blocked_moves: u32,
    /// Hordes that left a part of themselves behind.
    pub sheds: u32,
    /// Migrants that reached their place, and hordes that set off for one.
    pub arrivals: u32,
    pub departures: u32,
    /// Migrants that gave up: blocked too long, or no road leads there.
    pub gave_up: u32,
    /// Zombies handed to the game, in how many orders.
    pub handed: u32,
    pub orders: u32,
    /// Hordes moved back to the spawn ring because a player came too close.
    pub displaced: u32,
    pub replenished: u32,
    /// Hordes welded into a mega-horde.
    pub welded: u32,
}

/// Where every zombie came from and went. `seeded + absorbed + replenished - emerged` is the
/// number in the simulation, always.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Ledger {
    pub seeded: u64,
    pub absorbed: u64,
    pub replenished: u64,
    pub emerged: u64,
    /// Offered by the host and not taken (no room, or nowhere to stand). Not in the simulation.
    pub refused: u64,
}

impl Ledger {
    pub fn expected(&self) -> u64 {
        self.seeded + self.absorbed + self.replenished - self.emerged
    }
}

/// A summary for the host.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Stats {
    pub tick: u64,
    pub hordes: u32,
    pub capacity: u32,
    pub zombies: u64,
    /// Zombies by what their horde is doing, indexed by [`State`].
    pub by_state: [u64; 6],
    pub megas: u32,
    pub mega_zombies: u64,
    pub largest: u32,
    pub ledger: Ledger,
    pub day: u32,
    pub hour: f32,
    /// 0 by day, 1 at night.
    pub night: f32,
    pub last: TickStats,
    pub sounds_dropped: u64,
    pub orders_dropped: u64,
}

/// A mega-horde, for a warning.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct MegaInfo {
    pub id: u32,
    pub x: f32,
    pub y: f32,
    pub count: u32,
    pub heading_x: f32,
    pub heading_y: f32,
    /// Where it is going; its own position if nowhere.
    pub dest_x: f32,
    pub dest_y: f32,
    pub seconds_left: f32,
}

/// The nearest mega-horde to a player.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Threat {
    pub id: u32,
    pub distance: f32,
    /// Unit vector from the player towards it.
    pub bearing_x: f32,
    pub bearing_y: f32,
    pub count: u32,
    /// Whether its heading brings it nearer.
    pub approaching: bool,
    /// Seconds until it would arrive walking straight at its present speed.
    pub eta_seconds: f32,
}

/// Why a zone was not registered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ZoneError {
    /// Not a rectangle with a positive area and finite corners.
    BadRectangle,
    /// [`MAX_ZONES`] are already registered.
    Full,
    /// A horde inside has nowhere outside to go.
    NoWayOut,
    /// A zone hordes may not enter is at most [`MAX_BASE_SIDE`] tiles on a side: it is a base,
    /// not a country.
    TooLarge,
}

/// The longest side, in tiles, of a zone that hordes may not enter.
pub const MAX_BASE_SIDE: f32 = 1024.0;

pub(crate) const M_ENTRY: u8 = 1; // a no-entry zone overlaps this bucket
pub(crate) const M_PLAYER: u8 = 2; // a player is within the spawn distance of this bucket
pub(crate) const M_SIEGE: u8 = 4; // a besieged zone is within siege distance of this bucket
pub(crate) const M_NOSPAWN: u8 = 8; // a no-spawn zone overlaps this bucket

#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct TickCache {
    pub inv_coarse_x: f32,
    pub inv_coarse_y: f32,
    pub inv_bucket: f32,
    pub key: u64,
    pub restless: f32,
    pub settle: f32,
    pub roam_speed: f32,
    pub migrate_p: f32,
    pub hear: f32,
    pub siege_p: f32,
    pub spawn_min2: f32,
}

/// The simulation's state. Reached through [`Sim`], which adds the worker threads.
pub struct Core {
    pub world: Arc<World>,
    /// Read freely; change through [`Core::set_settings`] so a recording sees it.
    pub settings: Settings,
    pub(crate) seed: u64,
    pub(crate) tick: u64,
    pub(crate) time_s: f64,
    pub(crate) rain: f32,
    pub(crate) fog: f32,
    pub(crate) capacity: usize,
    pub(crate) n: usize,
    pub(crate) next_id: u32,
    pub(crate) total: u64,
    // one entry per horde in each
    pub(crate) x: Vec<f32>,
    pub(crate) y: Vec<f32>,
    pub(crate) hx: Vec<f32>,
    pub(crate) hy: Vec<f32>,
    pub(crate) tx: Vec<f32>,
    pub(crate) ty: Vec<f32>,
    pub(crate) timer: Vec<f32>,
    pub(crate) count: Vec<u32>,
    pub(crate) kinds: Vec<[u32; KINDS]>,
    pub(crate) id: Vec<u32>,
    pub(crate) stuck: Vec<u16>,
    pub(crate) state: Vec<u8>,
    pub(crate) flags: Vec<u8>,
    pub(crate) dest: Vec<u8>,
    pub(crate) home: Vec<u8>,
    pub(crate) origin: Vec<u8>,
    /// What the ground under the horde is to a walker (see `World::walk`): kept beside it so
    /// that a horde walking within its patch needs no look at the map.
    pub(crate) gcode: Vec<u8>,
    // spatial index, rebuilt in place
    pub(crate) bucket: f32,
    pub(crate) bw: usize,
    pub(crate) bh: usize,
    pub(crate) bucket_start: Vec<u32>,
    pub(crate) bucket_fill: Vec<u32>,
    pub(crate) order: Vec<u32>,
    pub(crate) mask: Vec<u8>,
    /// The mask at a glance: 64 x 64 bits over the whole map, set where any bucket is marked.
    pub(crate) coarse: [u64; 64],
    // mega-horde scan: migrating zombies per 256-tile cell
    pub(crate) cw: usize,
    pub(crate) cell_sum: Vec<u32>,
    // inputs
    pub(crate) sounds: [Sound; MAX_SOUNDS],
    pub(crate) nsounds: usize,
    /// Sounds offered when the list was already full this tick.
    pub sounds_dropped: u64,
    /// Hordes that could not be handed over because the tick's order list was full.
    pub orders_dropped: u64,
    pub(crate) zones: [Zone; MAX_ZONES],
    pub(crate) nzones: usize,
    pub(crate) players: Vec<Player>,
    pub(crate) nplayers: usize,
    pub(crate) player_budget: Vec<u32>,
    pub(crate) p_bucket_head: Vec<u32>,
    pub(crate) p_next: Vec<u32>,
    pub(crate) p_touched: Vec<u32>,
    pub(crate) dyn_pois: [Poi; MAX_DYNAMIC_POIS],
    pub(crate) dyn_routes: Vec<u8>,
    pub(crate) poi_occ: [u32; MAX_POIS],
    /// How full each place is (1 at capacity): worked out at the start of each tick.
    pub(crate) poi_fill: [f32; MAX_POIS],
    pub(crate) megas: u32,
    pub(crate) repl_acc: f32,
    pub(crate) orders: Vec<Order>,
    pub(crate) ledger: Ledger,
    pub(crate) last: TickStats,
    pub(crate) tc: TickCache,
    pub(crate) rec: record::Recorder,
}

#[inline]
pub(crate) fn mix(mut z: u64) -> u64 {
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

#[inline]
pub(crate) fn unit24(z: u64) -> f32 {
    (z >> 40) as f32 / (1u64 << 24) as f32
}

/// Takes `take` zombies out of a composition, in proportion, exactly: the parts returned sum
/// to `take` and none exceeds what was there. `take` must not exceed the total.
pub fn split_kinds(k: [u32; KINDS], take: u32) -> [u32; KINDS] {
    let total: u64 = k.iter().map(|v| *v as u64).sum();
    let mut out = [0u32; KINDS];
    if total == 0 {
        return out;
    }
    let mut left = take as u64;
    for j in 0..KINDS {
        out[j] = (k[j] as u64 * take as u64 / total) as u32;
        left -= out[j] as u64;
    }
    while left > 0 {
        for j in 0..KINDS {
            if left > 0 && out[j] < k[j] {
                out[j] += 1;
                left -= 1;
            }
        }
    }
    out
}

impl Core {
    pub(crate) fn new(world: Arc<World>, capacity: usize, seed: u64, settings: Settings) -> Core {
        let (ew, eh) = world.extent();
        // buckets of 32 tiles, or larger while there would be many more buckets than hordes:
        // going through empty buckets is the fixed cost of a tick
        let mut bucket = 32.0f32;
        while bucket < 256.0 && (ew / bucket).ceil() * (eh / bucket).ceil() > 4.0 * capacity.max(1024) as f32 {
            bucket *= 2.0;
        }
        let bw = (ew / bucket).ceil().max(1.0) as usize;
        let bh = (eh / bucket).ceil().max(1.0) as usize;
        let cw = (ew / 256.0).ceil().max(1.0) as usize;
        let ch = (eh / 256.0).ceil().max(1.0) as usize;
        let route_bytes = world.net.route_bytes();
        Core {
            settings,
            seed,
            tick: 0,
            time_s: 12.0 * 3600.0,
            rain: 0.0,
            fog: 0.0,
            capacity,
            n: 0,
            next_id: 0,
            total: 0,
            x: vec![0.0; capacity],
            y: vec![0.0; capacity],
            hx: vec![1.0; capacity],
            hy: vec![0.0; capacity],
            tx: vec![0.0; capacity],
            ty: vec![0.0; capacity],
            timer: vec![0.0; capacity],
            count: vec![0; capacity],
            kinds: vec![[0; KINDS]; capacity],
            id: vec![0; capacity],
            stuck: vec![0; capacity],
            state: vec![0; capacity],
            flags: vec![0; capacity],
            dest: vec![NO_POI; capacity],
            home: vec![NO_POI; capacity],
            origin: vec![0; capacity],
            gcode: vec![0; capacity],
            bucket,
            bw,
            bh,
            bucket_start: vec![0; bw * bh + 1],
            bucket_fill: vec![0; bw * bh],
            order: vec![0; capacity],
            mask: vec![0; bw * bh],
            coarse: [0; 64],
            cw,
            cell_sum: vec![0; cw * ch],
            sounds: [Sound { x: 0.0, y: 0.0, radius: 0.0 }; MAX_SOUNDS],
            nsounds: 0,
            sounds_dropped: 0,
            orders_dropped: 0,
            zones: [Zone { id: 0, x0: 0.0, y0: 0.0, x1: 0.0, y1: 0.0, mode: 0, pressure: 0 }; MAX_ZONES],
            nzones: 0,
            players: vec![Player { id: 0, x: 0.0, y: 0.0, present: 0, cap: 0, budget: 0 }; MAX_PLAYERS],
            nplayers: 0,
            player_budget: vec![0; MAX_PLAYERS],
            p_bucket_head: vec![u32::MAX; bw * bh],
            p_next: vec![u32::MAX; MAX_PLAYERS],
            p_touched: Vec::with_capacity(MAX_PLAYERS),
            dyn_pois: [Poi { x: 0.0, y: 0.0, weight: 0.0, radius: 0.0, kind: 0 }; MAX_DYNAMIC_POIS],
            dyn_routes: vec![0; route_bytes * MAX_DYNAMIC_POIS],
            poi_occ: [0; MAX_POIS],
            megas: 0,
            repl_acc: 0.0,
            orders: Vec::with_capacity(MAX_ORDERS),
            ledger: Ledger::default(),
            last: TickStats::default(),
            tc: TickCache { inv_bucket: 1.0 / bucket, ..TickCache::default() },
            poi_fill: [0.0; MAX_POIS],
            rec: record::Recorder::default(),
            world,
        }
    }

    pub fn hordes(&self) -> usize {
        self.n
    }

    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// Zombies in the simulation (`O(1)`, verified against per-horde sum by `audit()`).
    #[inline]
    pub fn zombies(&self) -> u64 {
        self.total
    }

    /// Zombies of each kind.
    pub fn zombies_by_kind(&self) -> [u64; KINDS] {
        let mut k = [0u64; KINDS];
        for row in &self.kinds[..self.n] {
            for j in 0..KINDS {
                k[j] += row[j] as u64;
            }
        }
        k
    }

    pub fn tick_number(&self) -> u64 {
        self.tick
    }

    pub fn seed(&self) -> u64 {
        self.seed
    }

    pub fn ledger(&self) -> Ledger {
        self.ledger
    }

    /// One horde, for inspection: `(x, y, count, state)`.
    pub fn horde(&self, i: usize) -> (f32, f32, u32, State) {
        (self.x[i], self.y[i], self.count[i], State::from_u8(self.state[i]))
    }

    /// More of one horde: `(id, kinds, flags, destination, home, origin)`.
    pub fn horde_more(&self, i: usize) -> (u32, [u32; KINDS], u8, u8, u8, u8) {
        (self.id[i], self.kinds[i], self.flags[i], self.dest[i], self.home[i], self.origin[i])
    }

    /// A horde's heading, a unit vector.
    pub fn horde_heading(&self, i: usize) -> (f32, f32) {
        (self.hx[i], self.hy[i])
    }

    /// The day and the hour of the clock.
    pub fn time(&self) -> (u32, f32) {
        ((self.time_s / 86400.0) as u32, (self.time_s % 86400.0 / 3600.0) as f32)
    }

    /// 0 by day, 1 at night, with an hour of dusk and dawn between.
    pub fn night(&self) -> f32 {
        let (s, hour) = (&self.settings, self.time().1);
        let len = (s.night_end - s.night_start).rem_euclid(24.0);
        let t = (hour - s.night_start).rem_euclid(24.0);
        if t < len { t.min(len - t).min(1.0) } else { 0.0 }
    }

    pub fn weather(&self) -> (f32, f32) {
        (self.rain, self.fog)
    }

    pub fn zones(&self) -> &[Zone] {
        &self.zones[..self.nzones]
    }

    pub fn players(&self) -> &[Player] {
        &self.players[..self.nplayers]
    }

    /// The orders of the last tick: zombies the game should now spawn. Valid until the next
    /// tick.
    pub fn orders(&self) -> &[Order] {
        &self.orders
    }

    /// The places in use: the map's own and the host's, with their index.
    pub fn pois(&self) -> impl Iterator<Item = (u8, Poi)> + '_ {
        (0..MAX_POIS as u8).filter_map(|j| self.poi(j).map(|p| (j, p)))
    }

    /// A place by index, if in use.
    #[inline]
    pub fn poi(&self, j: u8) -> Option<Poi> {
        let j = j as usize;
        let p = if j < MAX_STATIC_POIS { *self.world.pois.get(j)? } else { *self.dyn_pois.get(j - MAX_STATIC_POIS)? };
        if p.weight > 0.0 { Some(p) } else { None }
    }

    /// Zombies settled at a place at the end of the last tick, and how many it holds when full.
    pub fn poi_fill(&self, j: u8) -> (u32, u32) {
        (self.poi_occ[j as usize], self.poi(j).map_or(0, |p| self.poi_capacity(&p) as u32))
    }

    #[inline]
    pub(crate) fn poi_capacity(&self, p: &Poi) -> f32 {
        (self.settings.poi_capacity * p.weight).max(50.0)
    }

    #[inline]
    pub(crate) fn route(&self, j: u8) -> &[u8] {
        let j = j as usize;
        if j < MAX_STATIC_POIS {
            &self.world.routes[j]
        } else {
            let rb = self.world.net.route_bytes();
            &self.dyn_routes[(j - MAX_STATIC_POIS) * rb..(j - MAX_STATIC_POIS + 1) * rb]
        }
    }

    #[inline]
    pub(crate) fn bucket_of(&self, x: f32, y: f32) -> usize {
        let g = &self.world.ground;
        let inv = self.tc.inv_bucket;
        let bx = (((x - g.x0 as f32) * inv) as isize).clamp(0, self.bw as isize - 1) as usize;
        let by = (((y - g.y0 as f32) * inv) as isize).clamp(0, self.bh as isize - 1) as usize;
        by * self.bw + bx
    }

    /// The per-tick part of a horde's randomness: depends only on the seed, the horde and the
    /// tick.
    #[inline]
    pub(crate) fn base(&self, id: u32) -> u64 {
        mix(self.tick_key() ^ (id as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15))
    }

    /// What this tick contributes to every horde's randomness.
    #[inline]
    pub(crate) fn tick_key(&self) -> u64 {
        mix(self.seed ^ self.tick.wrapping_mul(0x9E37_79B9_7F4A_7C15))
    }

    /// The size a horde will not merge beyond: fixed by its identity.
    #[inline]
    pub(crate) fn own_cap(&self, id: u32) -> u32 {
        let (lo, hi) = (self.settings.min_cap.min(self.settings.max_horde), self.settings.max_horde);
        (lo + (hi - lo) * unit24(mix(self.seed ^ (id as u64) << 24 ^ 0xCA9))) as u32
    }

    /// A draw in `[0, 1)` from a horde's per-tick randomness.
    #[inline]
    pub(crate) fn rnd(base: u64, salt: u64) -> f32 {
        unit24(mix(base.wrapping_add(salt.wrapping_mul(0xD6E8_FEB8_6659_FD93))))
    }

    /// A draw in `[0, 1)` that depends only on the seed, the tick and `salt`: for decisions the
    /// world makes rather than a horde.
    pub(crate) fn world_draw(&self, salt: u64) -> f32 {
        unit24(mix(self.seed ^ mix(0x5EED_0000_0000_0000 | salt) ^ self.tick.wrapping_mul(0x9E37_79B9_7F4A_7C15)))
    }

    /// Whether a point may hold a horde: walkable ground, outside every no-entry zone.
    pub fn standable(&self, x: f32, y: f32) -> bool {
        ground::walkable(self.world.ground.class_at(x, y)) && !self.in_zone(x, y, ZONE_NO_ENTRY)
    }

    /// Whether a point lies in a zone with any of the given modes.
    pub fn in_zone(&self, x: f32, y: f32, modes: u8) -> bool {
        self.zones[..self.nzones].iter().any(|z| z.mode & modes != 0 && z.contains(x, y))
    }

    pub(crate) fn push_horde(&mut self, x: f32, y: f32, kinds: [u32; KINDS], state: u8, home: u8, dest: u8) -> usize {
        let i = self.n;
        self.x[i] = x;
        self.y[i] = y;
        self.id[i] = self.next_id;
        self.next_id = self.next_id.wrapping_add(1);
        self.count[i] = kinds.iter().sum();
        self.kinds[i] = kinds;
        self.state[i] = state;
        self.flags[i] = 0;
        self.dest[i] = dest;
        self.home[i] = home;
        self.origin[i] = self.world.density.kind[self.world.block_of(x, y)];
        self.gcode[i] = self.world.ground.cell_of(x, y).map_or(0, |c| self.world.walk(c));
        self.stuck[i] = 0;
        self.timer[i] = 0.0;
        self.tx[i] = x;
        self.ty[i] = y;
        self.n += 1;
        // a heading from two draws: a point in the square, taken to the unit circle
        let base = self.base(self.id[i]);
        let (u, v) = (unit24(base) * 2.0 - 1.0, unit24(base << 24) * 2.0 - 1.0);
        let l = math::length(u, v);
        (self.hx[i], self.hy[i]) = if l > 1e-3 { (u / l, v / l) } else { (1.0, 0.0) };
        self.total += self.count[i] as u64;
        i
    }

    /// Takes zombies back from the game as a horde at a place: all of them or none. They are
    /// put on the nearest ground a horde may stand on within 64 tiles. Returns how many were
    /// taken; a refusal is counted in the ledger.
    pub fn absorb_kinds(&mut self, x: f32, y: f32, kinds: [u32; KINDS]) -> u32 {
        self.rec.absorb(x, y, kinds);
        let count: u64 = kinds.iter().map(|k| *k as u64).sum();
        if count == 0 || count > u32::MAX as u64 {
            return 0;
        }
        let place = if !(x.is_finite() && y.is_finite()) || self.n == self.capacity || self.world.ground.cell_of(x, y).is_none() {
            None
        } else if self.standable(x, y) {
            Some((x, y))
        } else {
            let g = &self.world.ground;
            g.nearest(x, y, 16, |i| ground::walkable(g.cells[i] & 7) && !self.in_zone(g.centre(i).0, g.centre(i).1, ZONE_NO_ENTRY)).map(|i| g.centre(i))
        };
        let Some((px, py)) = place else {
            self.ledger.refused += count;
            return 0;
        };
        self.push_horde(px, py, kinds, IDLE, NO_POI, NO_POI);
        self.ledger.absorbed += count;
        count as u32
    }

    /// [`Core::absorb_kinds`] with every zombie of the first kind.
    pub fn absorb(&mut self, x: f32, y: f32, count: u32) -> u32 {
        let mut k = [0; KINDS];
        k[0] = count;
        self.absorb_kinds(x, y, k)
    }

    /// Offers a noise to the next tick. Returns `false` if the tick's list was already full, or
    /// the noise is not one: not on the map (or within its own radius of it), or without a
    /// radius. A radius beyond [`MAX_SOUND_RADIUS`] is taken as that.
    pub fn hear(&mut self, s: Sound) -> bool {
        self.rec.sound(s);
        let g = &self.world.ground;
        let (ew, eh) = self.world.extent();
        let radius = if s.radius > 0.0 { s.radius.min(MAX_SOUND_RADIUS) } else { 0.0 };
        let (dx, dy) = ((g.x0 as f32 - s.x).max(s.x - g.x0 as f32 - ew).max(0.0), (g.y0 as f32 - s.y).max(s.y - g.y0 as f32 - eh).max(0.0));
        if self.nsounds == MAX_SOUNDS || !(s.x.is_finite() && s.y.is_finite() && radius > 0.0 && dx <= radius && dy <= radius) {
            self.sounds_dropped += 1;
            return false;
        }
        let s = Sound { radius, ..s };
        self.sounds[self.nsounds] = s;
        self.nsounds += 1;
        true
    }

    /// Sets the clock: the day (from 0) and the hour, 0 up to 24. Left alone, the clock runs
    /// by itself, one tick's `dt` at a time, from noon of day 0.
    pub fn set_time(&mut self, day: u32, hour: f32) {
        self.rec.time(day, hour);
        if hour.is_finite() {
            self.time_s = day as f64 * 86400.0 + (hour.clamp(0.0, 23.999) as f64) * 3600.0;
        }
    }

    /// Sets the weather: rain and fog, each 0 to 1. Rain masks sound.
    pub fn set_weather(&mut self, rain: f32, fog: f32) {
        self.rec.weather(rain, fog);
        if rain.is_finite() && fog.is_finite() {
            self.rain = rain.clamp(0.0, 1.0);
            self.fog = fog.clamp(0.0, 1.0);
        }
    }

    /// Replaces the settings. Each value must be in its range (see [`Settings::KEYS`]).
    pub fn set_settings(&mut self, settings: Settings) -> Result<(), String> {
        let checked = Settings::from_values(&settings.values())?;
        self.rec.settings(&checked);
        self.settings = checked;
        Ok(())
    }

    /// Reports a player: where they are, how many zombies the game has near them, the most it
    /// wants and the most it accepts per tick. Returns `false` if [`MAX_PLAYERS`] others are
    /// already known.
    pub fn player_set(&mut self, p: Player) -> bool {
        self.rec.player(&p);
        if !(p.x.is_finite() && p.y.is_finite()) {
            return false;
        }
        let at = self.players[..self.nplayers].partition_point(|q| q.id < p.id);
        if at < self.nplayers && self.players[at].id == p.id {
            self.players[at] = p;
            return true;
        }
        if self.nplayers == MAX_PLAYERS {
            return false;
        }
        self.players.copy_within(at..self.nplayers, at + 1);
        self.players[at] = p;
        self.nplayers += 1;
        true
    }

    pub fn player_remove(&mut self, id: u32) -> bool {
        self.rec.player_remove(id);
        let Some(at) = self.players[..self.nplayers].iter().position(|q| q.id == id) else { return false };
        self.players.copy_within(at + 1..self.nplayers, at);
        self.nplayers -= 1;
        true
    }

    /// Registers a zone, or replaces the one with the same id. With [`ZONE_NO_ENTRY`], every
    /// horde inside is first moved out across the nearest edge it can leave by, onto ground
    /// outside all such zones; if one has nowhere to go within 64 tiles of any edge, the zone is
    /// refused and nothing changes.
    pub fn zone_set(&mut self, id: u32, x0: f32, y0: f32, x1: f32, y1: f32, mode: u8) -> Result<(), ZoneError> {
        self.rec.zone(id, x0, y0, x1, y1, mode);
        if !(x0.is_finite() && y0.is_finite() && x1.is_finite() && y1.is_finite()) || !(x1 > x0 && y1 > y0) {
            return Err(ZoneError::BadRectangle);
        }
        let zone = Zone { id, x0, y0, x1, y1, mode, pressure: 0 };
        let at = self.zones[..self.nzones].partition_point(|z| z.id < id);
        let replace = at < self.nzones && self.zones[at].id == id;
        if !replace && self.nzones == MAX_ZONES {
            return Err(ZoneError::Full);
        }
        if mode & ZONE_NO_ENTRY != 0 && (x1 - x0 > MAX_BASE_SIDE || y1 - y0 > MAX_BASE_SIDE) {
            return Err(ZoneError::TooLarge);
        }
        let mut moves: Vec<(usize, f32, f32)> = Vec::new();
        if mode & ZONE_NO_ENTRY != 0 {
            let g = &self.world.ground;
            let free = |c: usize| {
                let (cx, cy) = g.centre(c);
                ground::walkable(g.cells[c] & 7) && !zone.contains(cx, cy) && !self.zones[..self.nzones].iter().any(|z| z.id != id && z.mode & ZONE_NO_ENTRY != 0 && z.contains(cx, cy))
            };
            for i in 0..self.n {
                let (x, y) = (self.x[i], self.y[i]);
                if !zone.contains(x, y) {
                    continue;
                }
                // the way out is across one of the four edges: the nearest first, and at each
                // the nearest free ground within 64 tiles of where the horde would step out
                let mut exits = [(x - x0, x0 - 2.0, y), (x1 - x, x1 + 2.0, y), (y - y0, x, y0 - 2.0), (y1 - y, x, y1 + 2.0)];
                exits.sort_by(|a, b| a.0.total_cmp(&b.0));
                let out = exits.iter().find_map(|(_, ex, ey)| g.nearest(*ex, *ey, 16, free));
                match out {
                    Some(c) => moves.push((i, g.centre(c).0, g.centre(c).1)),
                    None => return Err(ZoneError::NoWayOut),
                }
            }
        }
        for (i, x, y) in moves {
            self.x[i] = x;
            self.y[i] = y;
            self.gcode[i] = self.world.ground.cell_of(x, y).map_or(0, |c| self.world.walk(c));
            self.tx[i] = if self.state[i] == MIGRATE { f32::NAN } else { self.tx[i] };
        }
        if !replace {
            self.zones.copy_within(at..self.nzones, at + 1);
            self.nzones += 1;
        }
        self.zones[at] = zone;
        Ok(())
    }

    pub fn zone_remove(&mut self, id: u32) -> bool {
        self.rec.zone_remove(id);
        let Some(at) = self.zones[..self.nzones].iter().position(|z| z.id == id) else { return false };
        self.zones.copy_within(at + 1..self.nzones, at);
        self.nzones -= 1;
        true
    }

    /// Adds a place of the host's own: something that draws hordes from afar and holds them
    /// (a crashed helicopter, a signal fire, a camp that has been lived in too long). Works out
    /// the way to it along the roads. Returns its index, or `None` when [`MAX_DYNAMIC_POIS`]
    /// are in use, the point is off the map, or the values are not usable.
    pub fn poi_add(&mut self, x: f32, y: f32, weight: f32, radius: f32, kind: u8) -> Option<u8> {
        self.rec.poi_add(x, y, weight, radius, kind);
        if !(x.is_finite() && y.is_finite() && weight > 0.0 && weight.is_finite() && radius > 0.0 && radius.is_finite()) || self.world.ground.cell_of(x, y).is_none() {
            return None;
        }
        let slot = self.dyn_pois.iter().position(|p| p.weight <= 0.0)?;
        let world = self.world.clone();
        let g = &world.ground;
        // anchor on the nearest road within 160 tiles, else where it is
        let (ax, ay) = g.nearest(x, y, 40, |c| ground::roadlike(g.cells[c] & 7)).map_or((x, y), |c| g.centre(c));
        self.dyn_pois[slot] = Poi { x: ax, y: ay, weight, radius, kind };
        let rb = world.net.route_bytes();
        world.net.route(g, ax, ay, &mut self.dyn_routes[slot * rb..(slot + 1) * rb], |_| false);
        Some((MAX_STATIC_POIS + slot) as u8)
    }

    /// Removes a place added with [`Core::poi_add`]. Hordes on their way there or settled
    /// there become ordinary roamers.
    pub fn poi_remove(&mut self, index: u8) -> bool {
        self.rec.poi_remove(index);
        let j = index as usize;
        if !(MAX_STATIC_POIS..MAX_POIS).contains(&j) || self.dyn_pois[j - MAX_STATIC_POIS].weight <= 0.0 {
            return false;
        }
        self.dyn_pois[j - MAX_STATIC_POIS].weight = 0.0;
        self.poi_occ[j] = 0;
        for i in 0..self.n {
            if self.dest[i] == index {
                self.dest[i] = NO_POI;
                if self.state[i] == MIGRATE {
                    self.state[i] = ROAM;
                    if self.flags[i] & FLAG_MEGA == 0 {
                        self.timer[i] = 0.0;
                    }
                }
            }
            if self.home[i] == index {
                self.home[i] = NO_POI;
                if self.state[i] == HOLD {
                    self.state[i] = IDLE;
                }
            }
        }
        true
    }

    /// Sends every ordinary horde within `radius` of a point on its way to a place: for a host
    /// that stages an event. Returns the zombies sent.
    pub fn dispatch(&mut self, x: f32, y: f32, radius: f32, place: u8) -> u64 {
        self.rec.dispatch(x, y, radius, place);
        if self.poi(place).is_none() {
            return 0;
        }
        let (mut sent, r2) = (0u64, radius * radius);
        for i in 0..self.n {
            let (dx, dy) = (self.x[i] - x, self.y[i] - y);
            if dx * dx + dy * dy <= r2 && self.flags[i] & FLAG_MEGA == 0 {
                self.state[i] = MIGRATE;
                self.dest[i] = place;
                self.home[i] = NO_POI;
                self.stuck[i] = 0;
                self.tx[i] = f32::NAN; // no next step worked out yet
                sent += self.count[i] as u64;
            }
        }
        sent
    }

    /// Puts `total` zombies on the map as hordes of 1 to 19, spread by how inhabited each
    /// district is; those near a place start settled there. `mix` is the share of each kind.
    /// Returns how many were placed (fewer than asked only when the simulation is full, or
    /// when a hundred thousand tries in a row found no ground to stand on).
    pub fn seed_population(&mut self, total: u64, mix_of: [f32; KINDS]) -> u64 {
        self.rec.seed_population(total, mix_of);
        let world = self.world.clone();
        let d = &world.density;
        // a block's share is the square of its stored weight (see bake)
        let mut cumulative = Vec::with_capacity(d.weight.len());
        let mut sum = 0u64;
        for w in &d.weight {
            sum += (*w as u64) * (*w as u64);
            cumulative.push(sum);
        }
        if sum == 0 {
            return 0;
        }
        let mut s = mix(self.seed ^ 0x5EED_5EED ^ self.next_id as u64);
        let mut next = || {
            s = s.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (s >> 11) as f64 / (1u64 << 53) as f64
        };
        let share_sum: f32 = mix_of.iter().map(|m| m.max(0.0)).sum();
        let max_span = (((total / (self.capacity.max(1) as u64)) * 2 + 4).clamp(19, 200)) as f64;
        let (mut placed, mut misses) = (0u64, 0u32);
        while placed < total && self.n < self.capacity && misses < 100_000 {
            let pick = (next() * sum as f64) as u64;
            let b = cumulative.partition_point(|c| *c <= pick).min(d.weight.len() - 1);
            let (bx, by) = (b % d.bw, b / d.bw);
            // a fraction that as f32 can never round up into the next block
            let x = world.ground.x0 as f32 + (bx as f32 + (next() as f32).min(0.999_99)) * d.cell;
            let y = world.ground.y0 as f32 + (by as f32 + (next() as f32).min(0.999_99)) * d.cell;
            if !self.standable(x, y) {
                misses += 1;
                continue;
            }
            misses = 0;
            let size = (1 + (next() * max_span) as u64).min(total - placed) as u32;
            let mut kinds = [0u32; KINDS];
            if share_sum > 0.0 {
                let mut left = size;
                for j in 1..KINDS {
                    let exact = size as f32 * mix_of[j].max(0.0) / share_sum;
                    let k = (exact.floor() as u32 + ((next() as f32) < exact.fract()) as u32).min(left);
                    kinds[j] = k;
                    left -= k;
                }
                kinds[0] = left;
            } else {
                kinds[0] = size;
            }
            // settled at the nearest place whose neighbourhood it is in
            let mut home = (NO_POI, f32::MAX);
            for (j, p) in world.pois.iter().enumerate() {
                let dist = math::length(p.x - x, p.y - y);
                if dist <= p.radius && dist < home.1 {
                    home = (j as u8, dist);
                }
            }
            let i = self.push_horde(x, y, kinds, if home.0 == NO_POI { IDLE } else { HOLD }, home.0, NO_POI);
            if home.0 != NO_POI {
                let span = (self.settings.stay_max_hours - self.settings.stay_min_hours).max(0.0);
                self.timer[i] = (self.settings.stay_min_hours + span * next() as f32) * 3600.0 * next() as f32;
            }
            placed += size as u64;
        }
        self.ledger.seeded += placed;
        self.recount_places();
        placed
    }

    /// Takes every horde within `radius` of a point out of the simulation and appends it to
    /// `out` for the game to spawn, whatever the budgets and zones say: for a host that wants
    /// to decide by itself. Returns the number of zombies handed over.
    pub fn emerge(&mut self, px: f32, py: f32, radius: f32, out: &mut Vec<Order>) -> u64 {
        self.rec.emerge(px, py, radius);
        let (mut i, mut handed, r2) = (0, 0u64, radius * radius);
        while i < self.n {
            let (dx, dy) = (self.x[i] - px, self.y[i] - py);
            if dx * dx + dy * dy <= r2 {
                out.push(self.order_for(i, u32::MAX, self.count[i], self.kinds[i]));
                handed += self.count[i] as u64;
                self.remove(i);
            } else {
                i += 1;
            }
        }
        self.ledger.emerged += handed;
        self.total -= handed;
        handed
    }

    pub(crate) fn order_for(&self, i: usize, player: u32, count: u32, kinds: [u32; KINDS]) -> Order {
        Order { player, x: self.x[i], y: self.y[i], count, kinds, heading_x: self.hx[i], heading_y: self.hy[i], alerted: self.state[i] == INVESTIGATE || self.state[i] == SIEGE, origin: self.origin[i] }
    }

    pub(crate) fn copy_row(&mut self, to: usize, from: usize) {
        self.x[to] = self.x[from];
        self.y[to] = self.y[from];
        self.hx[to] = self.hx[from];
        self.hy[to] = self.hy[from];
        self.tx[to] = self.tx[from];
        self.ty[to] = self.ty[from];
        self.timer[to] = self.timer[from];
        self.count[to] = self.count[from];
        self.kinds[to] = self.kinds[from];
        self.id[to] = self.id[from];
        self.stuck[to] = self.stuck[from];
        self.state[to] = self.state[from];
        self.flags[to] = self.flags[from];
        self.dest[to] = self.dest[from];
        self.home[to] = self.home[from];
        self.origin[to] = self.origin[from];
        self.gcode[to] = self.gcode[from];
    }

    pub(crate) fn remove(&mut self, i: usize) {
        let last = self.n - 1;
        self.copy_row(i, last);
        self.n = last;
    }

    /// A summary of the world as it stands.
    pub fn stats(&self) -> Stats {
        let mut s = Stats { tick: self.tick, hordes: self.n as u32, capacity: self.capacity as u32, ledger: self.ledger, last: self.last, sounds_dropped: self.sounds_dropped, orders_dropped: self.orders_dropped, night: self.night(), ..Stats::default() };
        (s.day, s.hour) = self.time();
        for i in 0..self.n {
            let c = self.count[i];
            s.zombies += c as u64;
            s.by_state[(self.state[i] as usize).min(5)] += c as u64;
            s.largest = s.largest.max(c);
            if self.flags[i] & FLAG_MEGA != 0 {
                s.megas += 1;
                s.mega_zombies += c as u64;
            }
        }
        s
    }

    /// The mega-hordes now on the map, into `out`. Returns how many there are (which may be
    /// more than `out` holds).
    pub fn megas(&self, out: &mut [MegaInfo]) -> usize {
        if self.megas == 0 {
            return 0;
        }
        let mut k = 0;
        for i in 0..self.n {
            if self.flags[i] & FLAG_MEGA == 0 {
                continue;
            }
            if k < out.len() {
                let (dx, dy) = self.poi(self.dest[i]).map_or((self.x[i], self.y[i]), |p| (p.x, p.y));
                out[k] = MegaInfo { id: self.id[i], x: self.x[i], y: self.y[i], count: self.count[i], heading_x: self.hx[i], heading_y: self.hy[i], dest_x: dx, dest_y: dy, seconds_left: self.timer[i].max(0.0) };
            }
            k += 1;
        }
        k
    }

    /// The nearest mega-horde to a player: what a warning shows.
    pub fn threat(&self, player: u32) -> Option<Threat> {
        let p = self.players[..self.nplayers].iter().find(|p| p.id == player)?;
        let mut best: Option<Threat> = None;
        for i in 0..self.n {
            if self.flags[i] & FLAG_MEGA == 0 {
                continue;
            }
            let (dx, dy) = (self.x[i] - p.x, self.y[i] - p.y);
            let d = (dx * dx + dy * dy).sqrt();
            if best.is_some_and(|b| b.distance <= d) {
                continue;
            }
            let closing = -(self.hx[i] * dx + self.hy[i] * dy) / d.max(1e-3);
            let speed = self.settings.migrate_speed * self.settings.mega_speed;
            best = Some(Threat { id: self.id[i], distance: d, bearing_x: dx / d.max(1e-3), bearing_y: dy / d.max(1e-3), count: self.count[i], approaching: closing > 0.2, eta_seconds: d / speed.max(1e-3) });
        }
        best
    }

    /// Checks everything that must always be true and names the first thing that is not.
    pub fn audit(&self) -> Result<(), String> {
        let g = &self.world.ground;
        let mut sum = 0u64;
        for i in 0..self.n {
            let c = self.count[i];
            if c == 0 {
                return Err(format!("horde {i} is empty"));
            }
            if self.kinds[i].iter().map(|k| *k as u64).sum::<u64>() != c as u64 {
                return Err(format!("horde {i}: kinds {:?} do not sum to {c}", self.kinds[i]));
            }
            if !ground::walkable(g.class_at(self.x[i], self.y[i])) {
                return Err(format!("horde {i} stands on class {} at {}, {}", g.class_at(self.x[i], self.y[i]), self.x[i], self.y[i]));
            }
            if self.in_zone(self.x[i], self.y[i], ZONE_NO_ENTRY) {
                return Err(format!("horde {i} is inside a no-entry zone at {}, {}", self.x[i], self.y[i]));
            }
            if g.cell_of(self.x[i], self.y[i]).map_or(0, |c| self.world.walk(c)) != self.gcode[i] {
                return Err(format!("horde {i} remembers the wrong ground under it"));
            }
            if self.state[i] > SIEGE {
                return Err(format!("horde {i} has state {}", self.state[i]));
            }
            if self.state[i] == MIGRATE && self.poi(self.dest[i]).is_none() {
                return Err(format!("horde {i} migrates to nowhere"));
            }
            if self.home[i] != NO_POI && self.poi(self.home[i]).is_none() {
                return Err(format!("horde {i} is at home in a place that is gone"));
            }
            sum += c as u64;
        }
        if sum != self.total {
            return Err(format!("{sum} zombies counted, {} on the running total", self.total));
        }
        if sum != self.ledger.expected() {
            return Err(format!("{sum} zombies counted, the ledger says {}", self.ledger.expected()));
        }
        Ok(())
    }

    /// A fingerprint of the whole state. Two simulations that agree here agree everywhere that
    /// can influence the future.
    pub fn hash(&self) -> u64 {
        let mut h = 0xCBF2_9CE4_8422_2325u64;
        let mut eat = |v: u64| h = (h ^ v).wrapping_mul(0x0000_0100_0000_01B3);
        for v in [self.tick, self.time_s.to_bits(), self.seed, self.next_id as u64, self.n as u64, self.rain.to_bits() as u64, self.fog.to_bits() as u64, self.repl_acc.to_bits() as u64, self.nsounds as u64, self.megas as u64, self.world.signature] {
            eat(v);
        }
        for v in self.settings.values() {
            eat(v.to_bits() as u64);
        }
        for i in 0..self.n {
            eat(self.id[i] as u64 | (self.count[i] as u64) << 32);
            eat(self.x[i].to_bits() as u64 | (self.y[i].to_bits() as u64) << 32);
            eat(self.hx[i].to_bits() as u64 | (self.hy[i].to_bits() as u64) << 32);
            eat(self.tx[i].to_bits() as u64 | (self.ty[i].to_bits() as u64) << 32);
            eat(self.timer[i].to_bits() as u64 | (self.stuck[i] as u64) << 32 | (self.state[i] as u64) << 48 | (self.flags[i] as u64) << 56);
            eat(self.dest[i] as u64 | (self.home[i] as u64) << 8 | (self.origin[i] as u64) << 16);
            for k in self.kinds[i] {
                eat(k as u64);
            }
        }
        for s in &self.sounds[..self.nsounds] {
            eat(s.x.to_bits() as u64 | (s.y.to_bits() as u64) << 32);
            eat(s.radius.to_bits() as u64);
        }
        for z in &self.zones[..self.nzones] {
            eat(z.id as u64 | (z.mode as u64) << 32);
            eat(z.x0.to_bits() as u64 | (z.y0.to_bits() as u64) << 32);
            eat(z.x1.to_bits() as u64 | (z.y1.to_bits() as u64) << 32);
        }
        for p in &self.players[..self.nplayers] {
            eat(p.id as u64 | (p.present as u64) << 32);
            eat(p.x.to_bits() as u64 | (p.y.to_bits() as u64) << 32);
            eat(p.cap as u64 | (p.budget as u64) << 32);
        }
        for v in self.poi_occ {
            eat(v as u64);
        }
        for p in &self.dyn_pois {
            eat(p.x.to_bits() as u64 | (p.y.to_bits() as u64) << 32);
            eat(p.weight.to_bits() as u64 | (p.radius.to_bits() as u64) << 32 | (p.kind as u64) << 56);
        }
        let l = self.ledger;
        for v in [l.seeded, l.absorbed, l.replenished, l.emerged, l.refused, self.sounds_dropped, self.orders_dropped] {
            eat(v);
        }
        h
    }

    /// The first version's name for [`Core::hash`].
    pub fn fingerprint(&self) -> u64 {
        self.hash()
    }

    /// Bytes of memory this simulation holds besides the shared [`World`]: what grows with the
    /// number of hordes it has room for, and what does not.
    pub fn bytes(&self) -> (usize, usize) {
        let per_horde = 7 * 4 + 4 + 4 * KINDS + 4 + 2 + 6 + 4;
        let fixed = self.bucket_start.len() * 4 + self.bucket_fill.len() * 4 + self.mask.len() + self.cell_sum.len() * 4 + self.dyn_routes.len() + MAX_ORDERS * std::mem::size_of::<Order>() + std::mem::size_of::<Core>();
        (per_horde * self.capacity, fixed)
    }
}

/// The simulation, as a host holds it: [`Core`] (every method of which is available on it)
/// plus, if asked for, worker threads that share the work of a tick without changing its
/// result.
pub struct Sim {
    core: Arc<Core>,
    pool: Option<pool::Pool>,
    share_from: usize,
    shared_ticks: u64,
    /// Wall-clock nanoseconds of the last `step`'s three parts (start, per-horde, end). Diagnostics only.
    pub last_step_ns: [u64; 3],
}

impl Deref for Sim {
    type Target = Core;
    fn deref(&self) -> &Core {
        &self.core
    }
}

impl DerefMut for Sim {
    fn deref_mut(&mut self) -> &mut Core {
        Arc::get_mut(&mut self.core).expect("workers hold the state only inside a tick")
    }
}

impl Sim {
    /// Room for `capacity` hordes; none yet. The clock starts at noon of day 0.
    pub fn new(world: Arc<World>, capacity: usize, seed: u64, settings: Settings) -> Sim {
        Sim { core: Arc::new(Core::new(world, capacity, seed, settings)), pool: None, share_from: 4096, shared_ticks: 0, last_step_ns: [0; 3] }
    }

    pub(crate) fn from_core(core: Core) -> Sim {
        Sim { core: Arc::new(core), pool: None, share_from: 4096, shared_ticks: 0, last_step_ns: [0; 3] }
    }

    /// Shares each tick's per-horde work among `threads` workers (0 or 1: none). The result of
    /// every tick is bit for bit what one thread computes.
    pub fn set_threads(&mut self, threads: usize) {
        self.set_threads_from(threads, 4096);
    }

    /// As [`Sim::set_threads`], choosing the number of hordes below which a tick is not worth
    /// sharing and is done by the calling thread alone (4096 unless said otherwise).
    pub fn set_threads_from(&mut self, threads: usize, hordes: usize) {
        self.pool = None;
        self.share_from = hordes;
        if threads > 1 {
            self.pool = Some(pool::Pool::new(threads, self.core.capacity));
        }
    }

    pub fn threads(&self) -> usize {
        self.pool.as_ref().map_or(1, |p| p.workers())
    }

    /// How many ticks so far had their per-horde work done by the workers.
    pub fn shared_ticks(&self) -> u64 {
        self.shared_ticks
    }

    /// Advances the world by one tick: hears the sounds it was given, moves every horde,
    /// merges, splits, and writes the orders for the game (see [`Core::orders`]).
    pub fn step(&mut self) -> TickStats {
        match &mut self.pool {
            // few hordes: the hand-off would cost more than the work
            Some(pool) if self.core.n >= self.share_from => {
                let t0 = std::time::Instant::now();
                let core = Arc::get_mut(&mut self.core).expect("workers hold the state only inside a tick");
                let st = core.begin();
                self.shared_ticks += 1;
                let t1 = std::time::Instant::now();
                pool.run(&self.core);
                let core = Arc::get_mut(&mut self.core).expect("every worker has let go of the state");
                let tally = pool.apply(core);
                let t2 = std::time::Instant::now();
                let out = core.end(st, tally);
                self.last_step_ns = [(t1 - t0).as_nanos() as u64, (t2 - t1).as_nanos() as u64, t2.elapsed().as_nanos() as u64];
                out
            }
            _ => self.deref_mut().step_serial(),
        }
    }

    /// One tick on the calling thread, with the nanoseconds its three parts took: the start
    /// (index, hearing), the per-horde part, the end (merging and the rest). For measuring.
    pub fn step_profiled(&mut self) -> (TickStats, [u64; 3]) {
        let core = self.deref_mut();
        let t0 = std::time::Instant::now();
        let st = core.begin();
        let t1 = std::time::Instant::now();
        let mut tally = tick::Tally::default();
        for i in 0..core.n {
            let h = core.compute(i, &mut tally);
            core.apply(i, &h);
        }
        let t2 = std::time::Instant::now();
        let st = core.end(st, tally);
        (st, [(t1 - t0).as_nanos() as u64, (t2 - t1).as_nanos() as u64, t2.elapsed().as_nanos() as u64])
    }

    /// Writes the whole state to `out` (cleared first). See [`Sim::load`].
    pub fn save(&self, out: &mut Vec<u8>) {
        save::save(&self.core, out);
    }

    /// Restores a simulation saved on the same map. It continues exactly as the saved one
    /// would have. Refuses, with the reason, a save of another format version, of another
    /// map, or one that is damaged.
    pub fn load(world: Arc<World>, bytes: &[u8]) -> Result<Sim, String> {
        save::load(world, bytes).map(Sim::from_core)
    }

    /// Starts recording every input from now, up to `max_bytes`. The recording begins with a
    /// save of the present state, so it stands by itself.
    pub fn record(&mut self, max_bytes: usize) {
        let mut start = Vec::new();
        self.save(&mut start);
        self.deref_mut().rec.start(start, max_bytes);
    }

    /// The recording so far, and whether it is complete (`false` if it ran out of room).
    pub fn recording(&self) -> (&[u8], bool) {
        self.core.rec.bytes()
    }

    /// Plays a recording back on the same map, calling `each_tick` after every tick. The
    /// simulation it returns is in the state the recorded one was in.
    pub fn replay(world: Arc<World>, recording: &[u8], each_tick: impl FnMut(&Sim)) -> Result<Sim, String> {
        record::replay(world, recording, each_tick)
    }
}
