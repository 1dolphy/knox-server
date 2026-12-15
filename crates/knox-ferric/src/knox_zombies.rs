//! B2: Knox-authoritative zombies for a real client (`KNOX_FERRIC_KNOX_ZOMBIES=N`, N zombies).
//!
//! A small `KnoxSim` of its own (a 512 x 512 tile world, one step per server tick, dt 0.1 s) is
//! placed around the first real player: its local origin is set once, chunk-aligned, about 256
//! tiles south-west of where that player is when the first one is seen, so Knox's local
//! coordinates plus the origin are the game's world coordinates. With the real map
//! (`KNOX_FERRIC_KNOX_MAP_DIR` and `KNOX_FERRIC_KNOX_TILE_DIR`, the game's `media/maps/Muldraugh, KY`
//! and `media/tile_definitions`, read only), that window's chunks are decoded on a thread of their
//! own and put into the sim before any zombie is spawned: walls, doors, windows and furniture
//! then block Knox's zombies as they block Knox's movement rule. N active zombies are spawned on
//! walkable tiles 8 to 20 tiles from the player, outdoors where there is one. Every server tick the real players' positions go into the sim, the sim steps, and its
//! active zombies are sent as one UDP datagram to every client that said hello in the last 10 s.
//! Each snapshot is also appended to a log for the judge (`KNOX_FERRIC_KNOX_ZOMBIE_LOG`).
//!
//! Without the map the sim's world is open ground: zombies walk through the game's buildings.
//! They chase the nearest player and stand around them; Knox's copy of a player is restored to full health every
//! tick, so they never kill it. The stock server's own zombies are not touched.
//!
//! Wire (little-endian), port `KNOX_FERRIC_KNOX_ZOMBIE_PORT` (default 27443):
//! - client to server, hello, every second: `b"KNXH"`, `u16` version (1).
//! - server to client, snapshot, every tick: `b"KNXZ"`, `u16` version (1), `u16` count, `u32` seq,
//!   `u64` server unix ms, then per zombie `u32` id, `u8` state, `u8` z, 2 bytes padding, `f32` x,
//!   `f32` y, `f32` heading (radians, from the velocity; 0 when standing). 20 + 20 x count bytes.
//!
//! Log line per zombie per snapshot: `seq unix_ms id x y z state`.

use std::io::Write;
use std::net::{SocketAddr, UdpSocket};
use std::sync::Arc;
use std::time::{Duration, Instant};

use std::path::PathBuf;
use std::sync::mpsc::{Receiver, TryRecvError};

use knox_horde::World as HordeWorld;
use knox_sim::{KnoxSim, SimConfig};
use knox_world::formats::{TileCatalog, load_map_window};
use knox_world::{CHUNK_DIM, Chunk, ChunkStore, TILE_DOOR_N, TILE_DOOR_W, TILE_INDOOR, tile_walkable};

pub use crate::zombie_wire::{HEADER, MAGIC_HELLO, PER_ZOMBIE, VERSION, Zombie, encode};
#[cfg(test)]
use crate::zombie_wire::decode;
/// The sim's world side, in tiles.
pub const SIDE: usize = 512;
const SUB_TIMEOUT: Duration = Duration::from_secs(10);

/// A map window loaded off the tick thread: its chunks and how long the load took, or why it failed.
type LoadedMap = Result<(Vec<Chunk>, u64), String>;

/// The sim and its origin, without the network (so it can be stepped in a test).
pub struct Herd {
    pub sim: KnoxSim,
    /// Game world coordinates of the sim's (0, 0); set at the first player.
    pub origin: Option<(f32, f32)>,
    pub want: usize,
    pub spawned: usize,
    pub out: Vec<Zombie>,
    /// The real map's folders, if asked for.
    pub map: Option<(PathBuf, PathBuf)>,
    loading: Option<Receiver<LoadedMap>>,
    /// The map window is in the sim (or there is no map); zombies may spawn.
    pub ready: bool,
    pub map_chunks: usize,
    pub map_ms: u64,
    pub map_error: Option<String>,
    /// Doors and windows Knox's zombies broke, in game coordinates, not yet taken by the host.
    pub breaches: Vec<Breach>,
    pub breached: u64,
}

/// A door or window Knox's zombies broke: the north (`north`) or west edge of game tile
/// `(x, y)` on floor `z`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Breach {
    pub x: i32,
    pub y: i32,
    pub z: i8,
    pub north: bool,
    pub door: bool,
}

impl Herd {
    pub fn new(want: usize) -> Self {
        let cfg = SimConfig {
            dt: 0.1,
            max_players: 64,
            max_active_zombies: want.max(1) * 2 + 16,
            max_hordes: 16,
            horde_stride: 1,
            max_vehicles: 1,
            // The game cannot break a map wall, so neither may Knox: only doors and windows.
            walls_hold: true,
            ..SimConfig::default()
        };
        let sim = KnoxSim::new(Arc::new(HordeWorld::open(SIDE)), ChunkStore::new(true), 0x4B4E_5A42, 1, cfg);
        Self {
            sim,
            origin: None,
            want,
            spawned: 0,
            out: Vec::with_capacity(want + 8),
            map: None,
            loading: None,
            ready: false,
            map_chunks: 0,
            map_ms: 0,
            map_error: None,
            breaches: Vec::new(),
            breached: 0,
        }
    }

    /// The real map from these folders (game world coordinates), loaded at the first player.
    pub fn with_map(mut self, map_dir: PathBuf, tile_dir: PathBuf) -> Self {
        self.map = Some((map_dir, tile_dir));
        self
    }

    /// Starts decoding the window at `origin` (on a thread), or marks the herd ready without a map.
    fn start_map(&mut self, ox: f32, oy: f32) {
        let Some((map_dir, tile_dir)) = self.map.clone() else {
            self.ready = true;
            return;
        };
        let (tx0, ty0) = (ox as i32, oy as i32);
        let (send, recv) = std::sync::mpsc::channel();
        let spawned = std::thread::Builder::new().name("knox-zombie-map".into()).spawn(move || {
            let t = Instant::now();
            let r = TileCatalog::load_dir(&tile_dir)
                .and_then(|cat| load_map_window(&map_dir, &cat, tx0, ty0, SIDE as i32, SIDE as i32))
                .map(|mut chunks| {
                    // Into the sim's local coordinates (the origin is chunk-aligned).
                    for c in &mut chunks {
                        c.cx -= tx0 / CHUNK_DIM;
                        c.cy -= ty0 / CHUNK_DIM;
                    }
                    chunks
                });
            let _ = send.send(r.map(|c| (c, t.elapsed().as_millis() as u64)));
        });
        match spawned {
            Ok(_) => self.loading = Some(recv),
            Err(e) => {
                self.map_error = Some(format!("thread: {e}"));
                self.ready = true;
            }
        }
    }

    /// Takes the decoded window into the sim once it is ready.
    fn poll_map(&mut self) {
        let Some(rx) = self.loading.as_ref() else {
            return;
        };
        match rx.try_recv() {
            Ok(Ok((chunks, ms))) => {
                self.map_chunks = chunks.len();
                self.map_ms = ms;
                let store = &mut self.sim.core_mut_unrecorded().chunks;
                for c in chunks {
                    store.insert(c);
                }
                self.loading = None;
                self.ready = true;
            }
            Ok(Err(e)) => {
                self.map_error = Some(e);
                self.loading = None;
                self.ready = true;
            }
            Err(TryRecvError::Empty) => {}
            Err(TryRecvError::Disconnected) => {
                self.map_error = Some("map thread ended without a result".into());
                self.loading = None;
                self.ready = true;
            }
        }
    }

    /// A walkable tile near (`lx`, `ly`) at `angle`, 8 to 20 tiles out; outdoors if one is found.
    fn spawn_point(&self, lx: f32, ly: f32, z: i8, angle: f32) -> (f32, f32) {
        let chunks = &self.sim.core().chunks;
        let mut fallback = None;
        for step in 0..24 {
            let a = angle + step as f32 * 0.26;
            for r in [8.0f32, 11.0, 14.0, 17.0, 20.0] {
                let (x, y) = (lx + r * a.cos(), ly + r * a.sin());
                let f = chunks.tile_flags(x.floor() as i32, y.floor() as i32, z as i32);
                if tile_walkable(f) {
                    let centred = (x.floor() + 0.5, y.floor() + 0.5);
                    if f & TILE_INDOOR == 0 {
                        return centred;
                    }
                    fallback.get_or_insert(centred);
                }
            }
        }
        fallback.unwrap_or((lx + 8.0 * angle.cos(), ly + 8.0 * angle.sin()))
    }

    /// One server tick: `players` are (id, game x, game y, floor). Returns the zombies in game
    /// coordinates (in `self.out`); empty until the first player is seen.
    pub fn tick(&mut self, players: &[(u32, f32, f32, i8)]) -> &[Zombie] {
        self.out.clear();
        let Some(&(_, px, py, pz)) = players.first() else {
            return &self.out;
        };
        if self.origin.is_none() {
            let dim = CHUNK_DIM as f32;
            let o = (((px - SIDE as f32 / 2.0) / dim).floor() * dim, ((py - SIDE as f32 / 2.0) / dim).floor() * dim);
            self.origin = Some(o);
            self.start_map(o.0, o.1);
        }
        let (ox, oy) = self.origin.unwrap_or_default();
        self.poll_map();
        if !self.ready {
            return &self.out;
        }
        if self.spawned == 0 {
            for k in 0..self.want {
                let a = k as f32 * std::f32::consts::TAU / self.want.max(1) as f32;
                let (sx, sy) = self.spawn_point(px - ox, py - oy, pz, a);
                if self.sim.spawn_active_direct(sx, sy, pz, 0, 0).is_some() {
                    self.spawned += 1;
                }
            }
        }
        let side = SIDE as f32;
        for &(id, x, y, z) in players {
            let (lx, ly) = (x - ox, y - oy);
            if (0.0..side).contains(&lx) && (0.0..side).contains(&ly) {
                let _ = self.sim.upsert_player(id, lx, ly, z);
            }
        }
        // Knox's copies of the players never die here: a dead player leaves no live player nearby,
        // and the sim then takes every zombie off the map (first real run: every 5.5 s).
        self.sim.restore_players(100);
        let _ = self.sim.step();
        // The origin is a whole number of tiles (chunk-aligned).
        let (oxi, oyi) = (ox as i32, oy as i32);
        let core = self.sim.core();
        for e in &core.breached_edges {
            let door_bit = if e.north { TILE_DOOR_N } else { TILE_DOOR_W };
            let door = core.chunks.tile_flags(e.tx, e.ty, e.z as i32) & door_bit != 0;
            self.breaches.push(Breach { x: e.tx + oxi, y: e.ty + oyi, z: e.z, north: e.north, door });
            self.breached += 1;
        }
        let a = &self.sim.core().active;
        for i in 0..a.n {
            let (vx, vy) = (a.vx[i], a.vy[i]);
            let heading = if vx * vx + vy * vy > 1e-6 { vy.atan2(vx) } else { 0.0 };
            self.out.push(Zombie { id: a.id[i], state: a.state[i], z: a.z[i].max(0) as u8, x: a.x[i] + ox, y: a.y[i] + oy, heading });
        }
        &self.out
    }
}

/// The herd plus its socket, subscribers and judge log.
pub struct KnoxZombies {
    herd: Herd,
    sock: UdpSocket,
    subs: Vec<(SocketAddr, Instant)>,
    seq: u32,
    log: Option<std::io::BufWriter<std::fs::File>>,
    buf: Vec<u8>,
    pub sent: u64,
    pub hellos: u64,
    pub max_subs: usize,
    pub max_zombies: usize,
    /// Apply Knox's breaches to the game (`KNOX_FERRIC_KNOX_BREACH_SYNC`, default 1).
    pub breach_sync: bool,
    /// What applying them did: smashed, destroyed, already passable, square not loaded, no door
    /// or window there, Java exception, not applied (sync off).
    pub broke: [u64; 7],
    /// Applied breaches after which the game's own edge reads passable.
    pub after_passable: u64,
}

/// `knox_zombies_breach_<name>` in the results, in `KnoxZombies::broke` order.
pub const BROKE_NAMES: [&str; 7] = ["smashed", "destroyed", "already", "no_square", "no_object", "failed", "not_applied"];

pub fn broke_index(b: crate::edge_probe::Broke) -> usize {
    use crate::edge_probe::Broke;
    match b {
        Broke::Smashed => 0,
        Broke::Destroyed => 1,
        Broke::Already => 2,
        Broke::NoSquare => 3,
        Broke::NoObject => 4,
        Broke::Failed => 5,
    }
}

impl KnoxZombies {
    pub fn open(want: usize, port: u16, log: Option<&str>, map: Option<(PathBuf, PathBuf)>) -> std::io::Result<Self> {
        let sock = UdpSocket::bind(("0.0.0.0", port))?;
        sock.set_nonblocking(true)?;
        let log = match log {
            Some(p) => Some(std::io::BufWriter::new(std::fs::File::create(p)?)),
            None => None,
        };
        Ok(Self {
            herd: match map {
                Some((m, t)) => Herd::new(want).with_map(m, t),
                None => Herd::new(want),
            },
            sock,
            subs: Vec::new(),
            seq: 0,
            log,
            buf: Vec::with_capacity(HEADER + PER_ZOMBIE * (want + 8)),
            sent: 0,
            hellos: 0,
            max_subs: 0,
            max_zombies: 0,
            breach_sync: true,
            broke: [0; 7],
            after_passable: 0,
        })
    }

    /// One server tick (the main loop's thread).
    pub fn tick(&mut self, players: &[(u32, f32, f32, i8)]) {
        let now = Instant::now();
        let mut b = [0u8; 64];
        while let Ok((n, from)) = self.sock.recv_from(&mut b) {
            if n >= 6 && &b[0..4] == MAGIC_HELLO && u16::from_le_bytes([b[4], b[5]]) == VERSION {
                self.hellos += 1;
                match self.subs.iter_mut().find(|(a, _)| *a == from) {
                    Some(s) => s.1 = now,
                    None => self.subs.push((from, now)),
                }
            }
        }
        self.subs.retain(|(_, t)| now.duration_since(*t) < SUB_TIMEOUT);
        self.max_subs = self.max_subs.max(self.subs.len());
        if players.is_empty() && self.herd.origin.is_none() {
            return;
        }
        self.herd.tick(players);
        let zs = &self.herd.out;
        self.max_zombies = self.max_zombies.max(zs.len());
        self.seq = self.seq.wrapping_add(1);
        let ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64);
        encode(self.seq, ms, zs, &mut self.buf);
        for (a, _) in &self.subs {
            if self.sock.send_to(&self.buf, a).is_ok() {
                self.sent += 1;
            }
        }
        if let Some(l) = self.log.as_mut() {
            for z in zs {
                let _ = writeln!(l, "{} {ms} {} {:.4} {:.4} {} {}", self.seq, z.id, z.x, z.y, z.z, z.state);
            }
            if self.seq % 10 == 0 {
                let _ = l.flush();
            }
        }
    }

    /// Breaches since the last call, oldest first.
    pub fn take_breaches(&mut self) -> Vec<Breach> {
        std::mem::take(&mut self.herd.breaches)
    }

    pub fn flush(&mut self) {
        if let Some(l) = self.log.as_mut() {
            let _ = l.flush();
        }
    }

    pub fn report(&self) -> String {
        format!(
            "knox_zombies_seq={}\nknox_zombies_sent={}\nknox_zombies_hellos={}\nknox_zombies_max_subs={}\nknox_zombies_max={}\nknox_zombies_origin={}\n\
             knox_zombies_map={}\nknox_zombies_map_chunks={}\nknox_zombies_map_ms={}\nknox_zombies_map_error={}\n",
            self.seq,
            self.sent,
            self.hellos,
            self.max_subs,
            self.max_zombies,
            self.herd.origin.map_or("none".to_string(), |(x, y)| format!("{x},{y}")),
            self.herd.map.is_some() as u8,
            self.herd.map_chunks,
            self.herd.map_ms,
            self.herd.map_error.as_deref().unwrap_or("none").replace(' ', "_"),
        ) + &format!(
            "knox_zombies_breached={}\nknox_zombies_breach_sync={}\nknox_zombies_breach_after_passable={}\n",
            self.herd.breached, self.breach_sync as u8, self.after_passable
        )
            + &BROKE_NAMES.iter().zip(self.broke).map(|(n, v)| format!("knox_zombies_breach_{n}={v}\n")).collect::<String>()
    }
}

/// The game's players on the server, read through JNI (`GameServer.Players`).
pub struct PlayerReader {
    class: crate::jni::JObject,
    players: crate::jni::FieldId,
    size: crate::jni::MethodId,
    get: crate::jni::MethodId,
    get_x: crate::jni::MethodId,
    get_y: crate::jni::MethodId,
    get_z: crate::jni::MethodId,
    online_id: crate::jni::MethodId,
}
// SAFETY: a JNI global reference and member IDs are valid on any thread; only the main loop's
// thread uses them.
unsafe impl Send for PlayerReader {}

impl PlayerReader {
    /// # Safety
    /// `env` must be the calling thread's `JNIEnv`, with no exception pending.
    pub unsafe fn resolve(env: crate::jni::Env) -> Option<Self> {
        unsafe {
            let class = env.load_class(c"zombie.network.GameServer");
            let list = env.load_class(c"java.util.ArrayList");
            let player = env.load_class(c"zombie.characters.IsoPlayer");
            if class.is_null() || list.is_null() || player.is_null() {
                env.take_exception();
                return None;
            }
            let r = Self {
                class,
                players: env.get_static_field_id(class, c"Players", c"Ljava/util/ArrayList;"),
                size: env.get_method_id(list, c"size", c"()I"),
                get: env.get_method_id(list, c"get", c"(I)Ljava/lang/Object;"),
                get_x: env.get_method_id(player, c"getX", c"()F"),
                get_y: env.get_method_id(player, c"getY", c"()F"),
                get_z: env.get_method_id(player, c"getZ", c"()F"),
                online_id: env.get_method_id(player, c"getOnlineID", c"()S"),
            };
            env.delete_global_ref(list);
            env.delete_global_ref(player);
            if env.take_exception()
                || [r.players, r.size, r.get, r.get_x, r.get_y, r.get_z, r.online_id].iter().any(|p| p.is_null())
            {
                return None;
            }
            Some(r)
        }
    }

    /// Fills `out` with (online id + 1, x, y, floor) of every player in the world.
    ///
    /// # Safety
    /// `env` must be the calling thread's `JNIEnv`, with no exception pending.
    pub unsafe fn read(&self, env: crate::jni::Env, out: &mut Vec<(u32, f32, f32, i8)>) {
        out.clear();
        unsafe {
            let list = env.get_static_object_field(self.class, self.players);
            if list.is_null() || env.take_exception() {
                return;
            }
            let n = env.call_int(list, self.size, &[]);
            for i in 0..n.max(0) {
                let p = env.call_object(list, self.get, &[crate::jni::JValue { i }]);
                if p.is_null() || env.take_exception() {
                    continue;
                }
                let (x, y, z) = (env.call_float(p, self.get_x, &[]), env.call_float(p, self.get_y, &[]), env.call_float(p, self.get_z, &[]));
                let id = env.call_short(p, self.online_id, &[]);
                env.delete_local_ref(p);
                if !env.take_exception() && x.is_finite() && y.is_finite() {
                    out.push(((id as i32 + 1).max(0) as u32, x, y, z.floor() as i8));
                }
            }
            env.delete_local_ref(list);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The wire round-trips, and the herd walks: over 20 s of server ticks with a standing player,
    /// the zombies move (they shamble; with no sound they do not chase) and stay near the player in
    /// game coordinates.
    /// Control: a datagram of the wrong length or magic is not a snapshot.
    /// With the real map (skipped when the game is not installed): the window loads, every zombie
    /// spawns on a walkable tile, and over 30 s none stands on an unwalkable tile or steps
    /// between tiles Knox's movement rule refuses.
    #[test]
    fn with_the_real_map_zombies_keep_to_walkable_tiles() {
        let game = std::path::PathBuf::from(std::env::var("HOME").unwrap_or_default())
            .join("Library/Application Support/Steam/steamapps/common/ProjectZomboid/Project Zomboid.app/Contents/Java/media");
        let (map, tiles) = (game.join("maps/Muldraugh, KY"), game.join("tile_definitions"));
        if !map.exists() || !tiles.exists() {
            eprintln!("skipped: no game map at {}", map.display());
            return;
        }
        let mut h = Herd::new(6).with_map(map, tiles);
        let player = [(1u32, 10721.5f32, 10630.5f32, 0i8)];
        let t = Instant::now();
        while !h.ready && t.elapsed() < Duration::from_secs(20) {
            h.tick(&player);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(h.ready && h.map_error.is_none(), "{:?}", h.map_error);
        assert!(h.map_chunks > 3000, "a 512-tile window is 4096 chunks where the map has them: {}", h.map_chunks);
        let (ox, oy) = h.origin.unwrap();
        let mut last: Vec<Zombie> = Vec::new();
        let (mut bad, mut refused, mut moved) = (0, 0, 0.0f32);
        for _ in 0..300 {
            let now = h.tick(&player).to_vec();
            let chunks = &h.sim.core().chunks;
            for z in &now {
                let (tx, ty) = ((z.x - ox).floor() as i32, (z.y - oy).floor() as i32);
                if !tile_walkable(chunks.tile_flags(tx, ty, z.z as i32)) {
                    bad += 1;
                }
                if let Some(p) = last.iter().find(|p| p.id == z.id) {
                    moved += (z.x - p.x).hypot(z.y - p.y);
                    let (px, py) = ((p.x - ox).floor() as i32, (p.y - oy).floor() as i32);
                    if (px, py) != (tx, ty) && !chunks.can_step_tile(px, py, tx, ty, z.z as i32) {
                        refused += 1;
                    }
                }
            }
            last = now;
        }
        eprintln!("map chunks {} in {} ms; moved {moved:.1}; on unwalkable {bad}; refused steps {refused}", h.map_chunks, h.map_ms);
        assert_eq!(last.len(), 6);
        assert!(moved > 3.0, "they walked: {moved}");
        assert_eq!((bad, refused), (0, 0));
    }

    #[test]
    fn wire_round_trips_and_the_herd_walks_to_the_player() {
        let zs = [Zombie { id: 7, state: 2, z: 0, x: 10721.5, y: 10630.25, heading: 1.5 }];
        let mut buf = Vec::new();
        encode(42, 1_795_960_000_000, &zs, &mut buf);
        assert_eq!(buf.len(), HEADER + PER_ZOMBIE);
        let mut back = Vec::new();
        assert_eq!(decode(&buf, &mut back), Some((42, 1_795_960_000_000)));
        assert_eq!(back, zs);
        assert_eq!(decode(&buf[..buf.len() - 1], &mut back), None);
        let mut bad = buf.clone();
        bad[0] = b'X';
        assert_eq!(decode(&bad, &mut back), None);

        let mut h = Herd::new(6);
        let player = [(1u32, 10721.5f32, 10630.5f32, 0i8)];
        let start: Vec<f32> = h.tick(&player).iter().map(|z| ((z.x - 10721.5).powi(2) + (z.y - 10630.5).powi(2)).sqrt()).collect();
        assert_eq!(start.len(), 6, "six zombies spawned");
        assert!(start.iter().all(|&d| (7.0..15.0).contains(&d)), "{start:?}");
        let mut moved = 0.0f32;
        let mut last = h.out.clone();
        for _ in 0..200 {
            let now = h.tick(&player).to_vec();
            for (a, b) in now.iter().zip(&last) {
                moved += ((a.x - b.x).powi(2) + (a.y - b.y).powi(2)).sqrt();
            }
            last = now;
        }
        let end: Vec<f32> = last.iter().map(|z| ((z.x - 10721.5).powi(2) + (z.y - 10630.5).powi(2)).sqrt()).collect();
        eprintln!("start {start:?}\nend {end:?}\nmoved {moved}");
        assert!(moved > 6.0, "the zombies walked (total {moved} tiles)");
        assert!(end.iter().all(|&d| d < 30.0), "still near the player: {end:?}");
    }
    /// A player shut in a room with a window on its north side and a door on its south, a zombie
    /// outside each, shots every 3 s. Knox's breaches come out in game coordinates (the herd's
    /// origin added), the window flagged a window and the door a door, and no wall ever breaks.
    /// With walls only, the zombies thump for 4 minutes and nothing breaks (the herd's
    /// `walls_hold`). Control: the same 4 minutes with `walls_hold` off break a wall.
    #[test]
    fn breaches_come_out_in_game_coordinates() {
        use knox_world::{TILE_FLOOR, TILE_WALL_N, TILE_WALL_W, TILE_WIN_N};
        let run = |openings: bool, hold: bool, ticks: u32| -> (Vec<Breach>, bool, (i32, i32), (i32, i32)) {
            let mut herd = Herd::new(0);
            let (gx, gy) = (1000.5f32, 2000.5f32);
            let players = [(7u32, gx, gy, 0i8)];
            herd.tick(&players);
            let (ox, oy) = herd.origin.expect("origin set at the first player");
            let (lx, ly) = ((gx - ox) as i32, (gy - oy) as i32);
            herd.sim.core_mut_unrecorded().cfg.walls_hold = hold;
            {
                let c = &mut herd.sim.core_mut_unrecorded().chunks;
                for x in lx - 2..=lx + 2 {
                    let north = if x == lx && openings { TILE_WIN_N } else { TILE_WALL_N };
                    let south = if x == lx && openings { TILE_DOOR_N } else { TILE_WALL_N };
                    c.set_tile_flags(x, ly - 1, 0, TILE_FLOOR | north);
                    c.set_tile_flags(x, ly + 2, 0, TILE_FLOOR | south);
                }
                for y in ly - 1..=ly + 1 {
                    let f = c.tile_flags(lx - 2, y, 0);
                    c.set_tile_flags(lx - 2, y, 0, f | TILE_FLOOR | TILE_WALL_W);
                    let f = c.tile_flags(lx + 3, y, 0);
                    c.set_tile_flags(lx + 3, y, 0, f | TILE_FLOOR | TILE_WALL_W);
                }
            }
            herd.sim.spawn_active_direct(lx as f32 + 0.5, (ly - 1) as f32 - 0.7, 0, 0, 0).unwrap();
            herd.sim.spawn_active_direct(lx as f32 + 0.5, (ly + 2) as f32 + 0.7, 0, 0, 0).unwrap();
            let (mut out, mut thumped) = (Vec::new(), false);
            for t in 0..ticks {
                if t % 30 == 0 {
                    herd.sim.submit_input(knox_sim::PlayerInput {
                        player_id: 7,
                        seq: t + 1,
                        move_x: 0.0,
                        move_y: 0.0,
                        aim_rad: 0.0,
                        aim_pitch: 0.0,
                        actions: knox_sim::ACT_FIRE,
                        door_north: false,
                    });
                }
                thumped |= herd.tick(&players).iter().any(|z| z.state == knox_sim::ZSTATE_THUMPING);
                out.append(&mut herd.breaches);
            }
            (out, thumped, (lx + ox as i32, ly - 1 + oy as i32), (lx + ox as i32, ly + 2 + oy as i32))
        };
        let (got, _, window, door) = run(true, true, 1_200);
        assert_eq!(window, (1000, 1999));
        assert_eq!(door, (1000, 2002));
        let w = Breach { x: window.0, y: window.1, z: 0, north: true, door: false };
        let d = Breach { x: door.0, y: door.1, z: 0, north: true, door: true };
        assert!(got.contains(&w), "the window breaks, in game coordinates: {got:?}");
        assert!(got.contains(&d), "the door breaks, in game coordinates: {got:?}");
        assert_eq!(got.len(), 2, "nothing but the window and the door: {got:?}");
        let (walls, thumped, _, _) = run(false, true, 2_400);
        assert!(thumped, "the zombies thump the walls");
        assert!(walls.is_empty(), "walls hold: {walls:?}");
        let (broken, _, _, _) = run(false, false, 2_400);
        assert!(!broken.is_empty() && broken.iter().all(|b| !b.door), "control: without walls_hold a wall breaks in that time");
    }
}
