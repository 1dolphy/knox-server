//! `knox-save`: Zero-stall Copy-on-Write background snapshotter & bit-exact resume (`#![forbid(unsafe_code)]`).
//!
//! Vanilla Project Zomboid's `ServerMap.SaveAll()` freezes the server and sends client-pause
//! packets whenever saving exceeds `SAVE_CLIENT_PAUSE_THRESHOLD_MS = 600 ms`.
//!
//! `knox-save` eliminates save stalls completely:
//! 1. On the 60 Hz tick thread, `encode_snapshot_into` writes the flat SoA state (`knox-horde`,
//!    `PlayerSoA`, `ActiveSoA`, `ChunkStore` deltas, `PopulationLedger`) into a **pre-allocated
//!    staging `Vec<u8>`** with **zero heap allocations** in sub-millisecond time.
//! 2. `ZeroStallSaver::trigger` swaps that filled `Vec<u8>` (`24` bytes pointer swap!) with an
//!    idle pre-allocated buffer owned by a dedicated background writer thread, which computes the
//!    SHA-256 + CRC32 trailer and writes atomically (`tmp` -> `rename`) without blocking a single tick!
//! 3. Loading a snapshot resumes **bit-for-bit identically** (`sim_resumed.state_hash() == sim_orig.state_hash()`).

#![forbid(unsafe_code)]

use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;

use knox_horde::{Sim as HordeSim, World as HordeWorld};
use knox_sim::{KINDS, KnoxSim, PopulationLedger, SimConfig};
use knox_world::ChunkStore;
use knox_world::math::{crc32, sha256};

pub const SAVE_MAGIC: &[u8; 8] = b"KNOXSAV1";
/// 2: adds vehicle/flow config, the `knox-box3d` world (bodies, vehicles, warm-start contacts),
/// flow-field routing, and the store's default-ground flag.
/// 3: adds the horde tier's section (its step schedule, buffered sounds, and a step launched but
/// not yet taken, which zero-stall saves capture) and the flow-field rebuild budget.
/// 4: adds `SimConfig::walls_hold`.
/// 5: (retired) ragdoll section.
/// 6: removes ragdoll config and section. Snapshots in any other format are refused.
pub const SAVE_FORMAT_VERSION: u32 = 6;

struct Writer<'a>(&'a mut Vec<u8>);

impl Writer<'_> {
    #[inline]
    fn u8(&mut self, v: u8) {
        self.0.push(v);
    }
    #[inline]
    fn u16(&mut self, v: u16) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    #[inline]
    fn u32(&mut self, v: u32) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    #[inline]
    fn i32(&mut self, v: i32) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    #[inline]
    fn u64(&mut self, v: u64) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    #[inline]
    fn f32(&mut self, v: f32) {
        self.u32(v.to_bits());
    }
    #[inline]
    fn f64(&mut self, v: f64) {
        self.u64(v.to_bits());
    }
}

struct Reader<'a> {
    b: &'a [u8],
    p: usize,
}

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], String> {
        let s = self.b.get(self.p..self.p + n).ok_or("truncated KNOXSAV1")?;
        self.p += n;
        Ok(s)
    }
    fn u8(&mut self) -> Result<u8, String> {
        Ok(self.take(1)?[0])
    }
    fn u16(&mut self) -> Result<u16, String> {
        let s = self.take(2)?;
        Ok(u16::from_le_bytes([s[0], s[1]]))
    }
    fn u32(&mut self) -> Result<u32, String> {
        let s = self.take(4)?;
        Ok(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
    }
    fn i32(&mut self) -> Result<i32, String> {
        let s = self.take(4)?;
        Ok(i32::from_le_bytes([s[0], s[1], s[2], s[3]]))
    }
    fn u64(&mut self) -> Result<u64, String> {
        let s = self.take(8)?;
        Ok(u64::from_le_bytes(s.try_into().unwrap()))
    }
    fn f32(&mut self) -> Result<f32, String> {
        Ok(f32::from_bits(self.u32()?))
    }
    fn f64(&mut self) -> Result<f64, String> {
        Ok(f64::from_bits(self.u64()?))
    }
}

/// Captures the whole simulation state into `out`, the horde tier included (it waits for a
/// running horde step). For tests and tools; the server saves with `ZeroStallSaver`.
pub fn capture_raw_snapshot_into(sim: &KnoxSim, horde_scratch: &mut Vec<u8>, out: &mut Vec<u8>) {
    horde_scratch.clear();
    sim.horde.view().save(horde_scratch);
    capture_core_into(sim, out, false);
    append_horde_section(out, horde_scratch);
}

/// Appends the embedded `knox-horde` snapshot that ends every save.
pub fn append_horde_section(out: &mut Vec<u8>, horde_bytes: &[u8]) {
    out.extend_from_slice(&(horde_bytes.len() as u64).to_le_bytes());
    out.extend_from_slice(horde_bytes);
}

/// Captures everything except the horde section into `out` (cleared first). With
/// `at_launch`, the horde-tier schedule is written for a snapshot whose horde state was taken
/// at this tick's launch (`HordeTier::request_snapshot`), so it never waits for the horde.
pub fn capture_core_into(sim: &KnoxSim, out: &mut Vec<u8>, at_launch: bool) {
    out.clear();
    let c = sim.core();
    let mut w = Writer(out);
    w.0.extend_from_slice(SAVE_MAGIC);
    w.u32(SAVE_FORMAT_VERSION);
    w.u64(c.seed);
    w.u64(c.tick);
    w.f64(c.time_s);
    w.f32(c.rain);
    w.f32(c.fog);

    // SimConfig
    w.f32(c.cfg.dt);
    w.u64(c.cfg.max_players as u64);
    w.u64(c.cfg.max_active_zombies as u64);
    w.u64(c.cfg.max_hordes as u64);
    w.u64(c.cfg.horde_stride);
    w.u16(c.cfg.per_player_active_cap);
    w.u16(c.cfg.per_player_promote_budget);
    w.f32(c.cfg.promote_min_radius);
    w.f32(c.cfg.promote_max_radius);
    w.f32(c.cfg.demote_radius);
    w.f32(c.cfg.player_walk_speed);
    w.f32(c.cfg.player_sprint_speed);
    w.f32(c.cfg.zombie_sight_radius);
    w.f32(c.cfg.db_per_built_block);
    w.f32(c.cfg.rain_sound_mask);
    w.f32(c.cfg.night_speed);
    w.u64(c.cfg.max_vehicles as u64);
    w.f32(c.cfg.vehicle_hit_min_speed);
    w.f32(c.cfg.vehicle_damage_per_dv2);
    w.u8(c.cfg.flow_fields as u8);
    w.u64(c.cfg.flow_max_fields as u64);
    w.u64(c.cfg.flow_max_builds_per_tick as u64);
    w.u8(c.cfg.walls_hold as u8);

    // Unified PopulationLedger
    for k in 0..KINDS {
        w.u64(c.ledger.seeded[k]);
        w.u64(c.ledger.replenished[k]);
        w.u64(c.ledger.spawned_direct[k]);
        w.u64(c.ledger.killed[k]);
    }
    w.u64(c.ledger.promoted_total);
    w.u64(c.ledger.demoted_total);
    w.u64(c.ledger.headshots_total);

    // Players SoA
    w.u32(c.players.n as u32);
    for i in 0..c.players.n {
        w.u32(c.players.id[i]);
        w.f32(c.players.x[i]);
        w.f32(c.players.y[i]);
        w.f32(c.players.vx[i]);
        w.f32(c.players.vy[i]);
        w.u8(c.players.z[i] as u8);
        w.f32(c.players.aim_rad[i]);
        w.u16(c.players.hp[i]);
        w.u16(c.players.stamina[i]);
        w.u16(c.players.flags[i]);
        w.u8(c.players.cooldown[i]);
        w.u32(c.players.last_seq[i]);
        w.u32(c.players.kills[i]);
        w.u16(c.players.active_near[i]);
        w.u16(c.players.violations[i]);
    }

    // Active Zombies SoA
    w.u32(c.active.n as u32);
    w.u32(c.active.next_net_id);
    for i in 0..c.active.n {
        w.u32(c.active.id[i]);
        w.f32(c.active.x[i]);
        w.f32(c.active.y[i]);
        w.f32(c.active.vx[i]);
        w.f32(c.active.vy[i]);
        w.f32(c.active.goal_x[i]);
        w.f32(c.active.goal_y[i]);
        w.u8(c.active.z[i] as u8);
        w.u8(c.active.state[i]);
        w.u8(c.active.kind[i]);
        w.u8(c.active.origin[i]);
        w.u16(c.active.hp[i]);
        w.u16(c.active.timer[i]);
        w.u16(c.active.target_player[i]);
        w.u16(c.active.near_player_hint[i]);
    }

    // ChunkStore loaded/modified chunks
    w.u32(c.chunks.len() as u32);
    for ch in c.chunks.chunks_iter() {
        ChunkStore::encode_chunk_rle(ch, w.0);
    }
    let edge_count_pos = w.0.len();
    w.u32(0);
    let mut ec = 0u32;
    for (ek, eh) in c.chunks.edges_iter() {
        w.i32(ek.tx);
        w.i32(ek.ty);
        w.u8(ek.z as u8);
        w.u8(ek.north as u8);
        w.u16(eh.hp);
        w.u16(eh.max_hp);
        w.u8(eh.is_door as u8);
        ec += 1;
    }
    w.0[edge_count_pos..edge_count_pos + 4].copy_from_slice(&ec.to_le_bytes());
    w.u8(c.chunks.default_ground_open() as u8);

    // Rigid bodies and vehicles (`knox-box3d`), flow-field routing, and the horde tier's schedule
    // (pending step, buffered sounds): length-prefixed.
    w.u8(sim.vehicle_impacts as u8);
    for section in 0..3 {
        let len_pos = w.0.len();
        w.u64(0);
        let start = w.0.len();
        match section {
            0 => sim.physics.encode_state(w.0),
            1 => c.flow.encode_state(w.0),
            _ if at_launch => sim.horde.encode_launch_state(w.0),
            _ => sim.horde.encode_state(w.0),
        }
        let len = (w.0.len() - start) as u64;
        w.0[len_pos..len_pos + 8].copy_from_slice(&len.to_le_bytes());
    }
}

/// Appends the 32-byte SHA-256 + 4-byte CRC32 integrity trailer (executed on the background saver thread!).
pub fn seal_snapshot_trailer(out: &mut Vec<u8>) {
    let digest = sha256(out);
    out.extend_from_slice(&digest);
    let crc = crc32(out);
    out.extend_from_slice(&crc.to_le_bytes());
}

/// Serializes and seals the entire authoritative `KnoxSim` into `out`.
pub fn encode_snapshot_into(sim: &KnoxSim, horde_scratch: &mut Vec<u8>, out: &mut Vec<u8>) {
    capture_raw_snapshot_into(sim, horde_scratch, out);
    seal_snapshot_trailer(out);
}

/// Restores a complete `KnoxSim` from a verified `KNOXSAV1` byte slice; refuses any bit flip or map mismatch!
pub fn decode_snapshot(
    world: Arc<HordeWorld>,
    bytes: &[u8],
    threads: usize,
) -> Result<KnoxSim, String> {
    if bytes.len() < 64 || &bytes[0..8] != SAVE_MAGIC {
        return Err("not a KNOXSAV1 snapshot".into());
    }
    let crc_pos = bytes.len() - 4;
    let want_crc = u32::from_le_bytes(bytes[crc_pos..].try_into().unwrap());
    if crc32(&bytes[..crc_pos]) != want_crc {
        return Err("snapshot CRC32 mismatch (corrupted file)".into());
    }
    let sha_pos = crc_pos - 32;
    if sha256(&bytes[..sha_pos]) != bytes[sha_pos..crc_pos] {
        return Err("snapshot SHA-256 digest mismatch".into());
    }

    let mut r = Reader {
        b: &bytes[..sha_pos],
        p: 8,
    };
    let ver = r.u32()?;
    if ver != SAVE_FORMAT_VERSION {
        return Err(format!("unsupported snapshot version {ver}"));
    }
    let seed = r.u64()?;
    let tick = r.u64()?;
    let time_s = r.f64()?;
    let rain = r.f32()?;
    let fog = r.f32()?;

    let cfg = SimConfig {
        dt: r.f32()?,
        max_players: r.u64()? as usize,
        max_active_zombies: r.u64()? as usize,
        max_hordes: r.u64()? as usize,
        horde_stride: r.u64()?,
        per_player_active_cap: r.u16()?,
        per_player_promote_budget: r.u16()?,
        promote_min_radius: r.f32()?,
        promote_max_radius: r.f32()?,
        demote_radius: r.f32()?,
        player_walk_speed: r.f32()?,
        player_sprint_speed: r.f32()?,
        zombie_sight_radius: r.f32()?,
        db_per_built_block: r.f32()?,
        rain_sound_mask: r.f32()?,
        night_speed: r.f32()?,
        max_vehicles: r.u64()? as usize,
        vehicle_hit_min_speed: r.f32()?,
        vehicle_damage_per_dv2: r.f32()?,
        flow_fields: r.u8()? != 0,
        flow_max_fields: r.u64()? as usize,
        flow_max_builds_per_tick: r.u64()? as usize,
        walls_hold: r.u8()? != 0,
    };

    let mut ledger = PopulationLedger::default();
    for k in 0..KINDS {
        ledger.seeded[k] = r.u64()?;
        ledger.replenished[k] = r.u64()?;
        ledger.spawned_direct[k] = r.u64()?;
        ledger.killed[k] = r.u64()?;
    }
    ledger.promoted_total = r.u64()?;
    ledger.demoted_total = r.u64()?;
    ledger.headshots_total = r.u64()?;

    let np = r.u32()? as usize;
    if np > cfg.max_players {
        return Err("player count exceeds snapshot capacity".into());
    }

    let mut chunks = ChunkStore::new(true);
    let mut sim = KnoxSim::new(Arc::clone(&world), chunks.clone(), seed, threads, cfg);

    {
        let c = sim.core_mut_unrecorded();
        c.tick = tick;
        c.time_s = time_s;
        c.rain = rain;
        c.fog = fog;
        c.ledger = ledger;
        c.players.n = np;
        for i in 0..np {
            c.players.id[i] = r.u32()?;
            c.players.x[i] = r.f32()?;
            c.players.y[i] = r.f32()?;
            c.players.vx[i] = r.f32()?;
            c.players.vy[i] = r.f32()?;
            c.players.z[i] = r.u8()? as i8;
            c.players.aim_rad[i] = r.f32()?;
            c.players.hp[i] = r.u16()?;
            c.players.stamina[i] = r.u16()?;
            c.players.flags[i] = r.u16()?;
            c.players.cooldown[i] = r.u8()?;
            c.players.last_seq[i] = r.u32()?;
            c.players.kills[i] = r.u32()?;
            c.players.active_near[i] = r.u16()?;
            c.players.violations[i] = r.u16()?;
        }

        let na = r.u32()? as usize;
        if na > cfg.max_active_zombies {
            return Err("active zombie count exceeds snapshot capacity".into());
        }
        c.active.n = na;
        c.active.next_net_id = r.u32()?;
        for i in 0..na {
            c.active.id[i] = r.u32()?;
            c.active.x[i] = r.f32()?;
            c.active.y[i] = r.f32()?;
            c.active.vx[i] = r.f32()?;
            c.active.vy[i] = r.f32()?;
            c.active.goal_x[i] = r.f32()?;
            c.active.goal_y[i] = r.f32()?;
            c.active.z[i] = r.u8()? as i8;
            c.active.state[i] = r.u8()?;
            c.active.kind[i] = r.u8()?;
            c.active.origin[i] = r.u8()?;
            c.active.hp[i] = r.u16()?;
            c.active.timer[i] = r.u16()?;
            c.active.target_player[i] = r.u16()?;
            c.active.near_player_hint[i] = r.u16()?;
        }

        let nchunks = r.u32()? as usize;
        for _ in 0..nchunks {
            let (ch, used) = ChunkStore::decode_chunk_rle(&r.b[r.p..])?;
            r.p += used;
            chunks.insert(ch);
        }
        let nedges = r.u32()? as usize;
        for _ in 0..nedges {
            let tx = r.i32()?;
            let ty = r.i32()?;
            let z = r.u8()? as i8;
            let north = r.u8()? != 0;
            let hp = r.u16()?;
            let max_hp = r.u16()?;
            let _is_door = r.u8()? != 0;
            if max_hp > hp {
                let _ = chunks.damage_edge(tx, ty, z as i32, north, max_hp - hp);
            }
        }
        let ground_open = r.u8()? != 0;
        if ground_open != chunks.default_ground_open() {
            let mut fixed = ChunkStore::new(ground_open);
            for ch in chunks.chunks_iter() {
                fixed.insert(ch.clone());
            }
            for (k, e) in chunks.edges_iter() {
                let _ = fixed.damage_edge(k.tx, k.ty, k.z as i32, k.north, e.max_hp - e.hp);
            }
            chunks = fixed;
        }
        c.chunks = chunks;
        c.players.rebuild_grids();
        c.active
            .grid
            .rebuild(&c.active.x, &c.active.y, c.active.n);
    }

    sim.vehicle_impacts = r.u8()? != 0;
    let phys_len = r.u64()? as usize;
    let phys = r.take(phys_len)?;
    if sim.physics.decode_state(phys)? != phys_len {
        return Err("physics section length mismatch".into());
    }
    let flow_len = r.u64()? as usize;
    let flow_bytes = r.take(flow_len)?;
    {
        let c = sim.core_mut_unrecorded();
        if c.flow.decode_state(flow_bytes, &c.chunks, &c.world)? != flow_len {
            return Err("flow-field section length mismatch".into());
        }
    }

    let tier_len = r.u64()? as usize;
    let tier_bytes = r.take(tier_len)?;

    let horde_len = r.u64()? as usize;
    let horde_bytes = r.take(horde_len)?;
    if r.p != r.b.len() {
        return Err("trailing bytes in KNOXSAV1".into());
    }
    let mut restored_horde = HordeSim::load(world, horde_bytes)?;
    if threads > 1 {
        restored_horde.set_threads_from(threads, 512);
    }
    sim.horde.replace(restored_horde);
    if sim.horde.decode_state(tier_bytes)? != tier_len {
        return Err("horde-tier section length mismatch".into());
    }
    sim.audit()?;
    Ok(sim)
}

struct SaverState {
    /// (core part, horde section, path) waiting for the disk thread.
    pending: Option<(Vec<u8>, Vec<u8>, PathBuf)>,
    /// Absent while a save is queued or being written. The worker takes pending before I/O.
    recycled: Option<(Vec<u8>, Vec<u8>)>,
    completed_saves: u64,
    last_error: Option<String>,
    quit: bool,
}

/// Zero-stall background snapshot writer: swaps pre-allocated buffers in `O(1)` on the tick thread!
pub struct ZeroStallSaver {
    staging: Vec<u8>,
    /// Swapped with the horde tier's snapshot buffer (no copy on the tick thread).
    horde_spare: Vec<u8>,
    phase: SavePhase,
    target: Option<PathBuf>,
    /// `tick` the core state was captured at (for the stale-capture guard).
    armed_at_tick: u64,
    shared: Arc<(Mutex<SaverState>, Condvar)>,
    worker: Option<JoinHandle<()>>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum SavePhase {
    Idle,
    /// Waiting for the next stride tick's launch to take the horde state.
    Armed,
    /// Core state captured at the launch tick; waiting for the horde bytes.
    CoreCaptured,
}

impl ZeroStallSaver {
    pub fn new(prealloc_bytes: usize) -> Self {
        let cap = prealloc_bytes.max(1 << 20);
        let shared = Arc::new((
            Mutex::new(SaverState {
                pending: None,
                recycled: Some((Vec::with_capacity(cap), Vec::with_capacity(cap))),
                completed_saves: 0,
                last_error: None,
                quit: false,
            }),
            Condvar::new(),
        ));
        let sh = Arc::clone(&shared);
        let worker = std::thread::Builder::new()
            .name("knox-saver".into())
            .spawn(move || saver_loop(&sh))
            .expect("failed to spawn knox-saver");

        Self {
            staging: Vec::with_capacity(cap),
            horde_spare: Vec::with_capacity(cap),
            phase: SavePhase::Idle,
            target: None,
            armed_at_tick: 0,
            shared,
            worker: Some(worker),
        }
    }

    /// Starts a save. Nothing is copied now: the next stride tick's horde launch writes the
    /// horde state on the horde-tier thread, `poll` (called after every `step`) captures the
    /// rest at the end of that tick (about 1 ms at 100k active zombies) and hands both halves to
    /// the disk thread. Returns `false` if a save is already in progress.
    pub fn trigger_save(&mut self, sim: &mut KnoxSim, target_path: &Path) -> bool {
        if self.phase != SavePhase::Idle || self.shared.0.lock().unwrap().recycled.is_none() {
            return false;
        }
        sim.horde.request_snapshot();
        self.target = Some(target_path.to_path_buf());
        self.phase = SavePhase::Armed;
        true
    }

    /// Advances a save in progress. Call right after every `KnoxSim::step`. Returns true when a
    /// snapshot was handed to the disk thread this call.
    pub fn poll(&mut self, sim: &mut KnoxSim) -> bool {
        match self.phase {
            SavePhase::Idle => false,
            SavePhase::Armed => {
                if sim.horde.take_snapshot_launch() {
                    capture_core_into(sim, &mut self.staging, true);
                    self.armed_at_tick = sim.core().tick;
                    self.phase = SavePhase::CoreCaptured;
                    self.poll(sim)
                } else {
                    false
                }
            }
            SavePhase::CoreCaptured => {
                let spare = core::mem::take(&mut self.horde_spare);
                match sim.horde.take_snapshot_bytes(spare) {
                    Err(spare) => {
                        self.horde_spare = spare;
                        false
                    }
                    Ok(horde) => {
                        let mut guard = self.shared.0.lock().unwrap();
                        let (core_buf, horde_buf) = guard.recycled.take().expect("one save at a time");
                        let core_full = core::mem::replace(&mut self.staging, core_buf);
                        self.horde_spare = horde_buf;
                        let path = self.target.take().expect("armed save has a target");
                        guard.pending = Some((core_full, horde, path));
                        self.shared.1.notify_one();
                        self.phase = SavePhase::Idle;
                        true
                    }
                }
            }
        }
    }

    /// Waiting for the next stride tick's launch.
    pub fn is_armed(&self) -> bool {
        self.phase == SavePhase::Armed
    }

    /// The tick a save in progress captured its core state at (diagnostics).
    pub fn captured_at_tick(&self) -> Option<u64> {
        (self.phase == SavePhase::CoreCaptured).then_some(self.armed_at_tick)
    }

    pub fn completed_saves(&self) -> u64 {
        self.shared.0.lock().unwrap().completed_saves
    }

    /// Blocks until a save in progress has reached disk (shutdown, tests). A save still waiting
    /// for its launch tick cannot finish without more ticks; it is reported as an error.
    pub fn flush(&mut self, sim: &mut KnoxSim) -> Result<u64, String> {
        if self.phase == SavePhase::Armed {
            return Err("a save is still waiting for a stride tick: step the simulation first".into());
        }
        while self.phase == SavePhase::CoreCaptured {
            if !self.poll(sim) {
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
        }
        let mut guard = self.shared.0.lock().unwrap();
        while guard.recycled.is_none() {
            guard = self.shared.1.wait(guard).unwrap();
        }
        if let Some(err) = &guard.last_error {
            return Err(err.clone());
        }
        Ok(guard.completed_saves)
    }
}

fn saver_loop(shared: &(Mutex<SaverState>, Condvar)) {
    loop {
        let (mut buf, horde, path) = {
            let mut guard = shared.0.lock().unwrap();
            while guard.pending.is_none() && !guard.quit {
                guard = shared.1.wait(guard).unwrap();
            }
            if guard.pending.is_none() && guard.quit {
                return;
            }
            guard.pending.take().unwrap()
        };

        // Joining the halves, hashing and writing all happen here, off the tick thread.
        append_horde_section(&mut buf, &horde);
        seal_snapshot_trailer(&mut buf);
        let tmp = path.with_extension("knoxsave.tmp");
        let res = std::fs::write(&tmp, &buf).and_then(|()| std::fs::rename(&tmp, &path));

        let mut guard = shared.0.lock().unwrap();
        match res {
            Ok(()) => {
                guard.completed_saves += 1;
            }
            Err(e) => {
                guard.last_error = Some(format!("{}: {e}", path.display()));
            }
        }
        buf.clear();
        guard.recycled = Some((buf, horde));
        shared.1.notify_all();
    }
}

impl Drop for ZeroStallSaver {
    fn drop(&mut self) {
        self.shared.0.lock().unwrap().quit = true;
        self.shared.1.notify_all();
        if let Some(w) = self.worker.take() {
            let _ = w.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use knox_sim::{ACT_FIRE, PlayerInput};

    /// `ZeroStallSaver` never serialises the horde tier on the tick thread: the horde state is
    /// written by the horde-tier thread at a launch and joined with the core state captured at
    /// the end of that tick. The file must resume exactly to that tick.
    #[test]
    fn zero_stall_save_resumes_exactly_at_its_launch_tick_and_halves_must_match() {
        use knox_sim::SoundEvent;
        let world = Arc::new(HordeWorld::open(1024));
        let mut sim = KnoxSim::new(Arc::clone(&world), ChunkStore::new(true), 9090, 4, SimConfig::default());
        sim.seed_hordes(30_000, [0.7, 0.2, 0.05, 0.05]);
        for pid in 1..=4 {
            sim.upsert_player(pid, 300.0 + 90.0 * pid as f32, 500.0, 0).unwrap();
        }
        let drive = |sim: &mut KnoxSim, t: u32| {
            for pid in 1..=4u32 {
                sim.submit_input(PlayerInput {
                    player_id: pid,
                    seq: t + 1,
                    move_x: 0.4,
                    move_y: 0.2 * pid as f32 - 0.5,
                    aim_rad: 0.3,
                    aim_pitch: 0.0,
                    actions: if (t + pid) % 25 == 0 { ACT_FIRE } else { 0 },
                    door_north: false,
                });
            }
            if t % 5 == 2 {
                sim.emit_sound(SoundEvent { x: 450.0, y: 500.0, z: 0, radius: 50.0, source_player: 2 });
            }
            sim.step();
        };
        let dir = std::env::temp_dir().join(format!("knox-zero-stall-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("world.knoxsave");
        let mut saver = ZeroStallSaver::new(4 << 20);
        let mut t = 0u32;
        for _ in 0..40 {
            drive(&mut sim, t);
            t += 1;
        }
        assert!(saver.trigger_save(&mut sim, &path));
        assert!(!saver.trigger_save(&mut sim, &path), "one save at a time");
        let mut hash_at_capture = None;
        while hash_at_capture.is_none() {
            drive(&mut sim, t);
            t += 1;
            let armed_before = saver.is_armed();
            saver.poll(&mut sim);
            if armed_before && !saver.is_armed() {
                hash_at_capture = Some(sim.state_hash());
            }
            assert!(t < 200, "the save never reached a launch tick");
        }
        let capture_tick = t;
        saver.flush(&mut sim).unwrap();
        assert_eq!(saver.completed_saves(), 1);

        let bytes = std::fs::read(&path).unwrap();
        let mut resumed = decode_snapshot(Arc::clone(&world), &bytes, 4).unwrap();
        resumed.audit().unwrap();
        assert_eq!(resumed.state_hash(), hash_at_capture.unwrap(), "the file is the world as it was at the launch tick");

        // Control: the file's horde half joined with a core half captured 9 ticks later is not a
        // save of any one moment and must not pass for the original at that later tick.
        for _ in 0..9 {
            drive(&mut sim, t);
            t += 1;
        }
        let magic = b"KNOXHORDESAVE\n";
        let at = bytes.windows(magic.len()).position(|w| w == magic).expect("horde section") - 8;
        let mut mixed = Vec::new();
        capture_core_into(&sim, &mut mixed, true);
        mixed.extend_from_slice(&bytes[at..bytes.len() - 36]);
        seal_snapshot_trailer(&mut mixed);
        let ok_mixed = decode_snapshot(Arc::clone(&world), &mixed, 4)
            .map(|m| m.audit().is_ok() && m.state_hash() == sim.state_hash())
            .unwrap_or(false);
        assert!(!ok_mixed, "[control] halves from different ticks must not pass for the world");

        // The resumed world continues exactly like a second load of the same file.
        let mut replay = decode_snapshot(Arc::clone(&world), &bytes, 4).unwrap();
        for k in capture_tick..capture_tick + 120 {
            drive(&mut resumed, k);
            drive(&mut replay, k);
        }
        assert_eq!(resumed.state_hash(), replay.state_hash());
        resumed.audit().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The horde tier steps in the background between stride ticks. A snapshot taken while a
    /// step is pending (zombies handed over but not active yet, sounds buffered) must resume
    /// exactly, and must match a single-threaded run where the step runs inline.
    #[test]
    fn snapshot_with_a_pending_background_horde_step_resumes_bit_exact() {
        use knox_sim::SoundEvent;
        let world = Arc::new(HordeWorld::open(1024));
        let input = |t: u32, pid: u32| PlayerInput {
            player_id: pid,
            seq: t + 1,
            move_x: 0.5 - 0.1 * pid as f32,
            move_y: 0.3,
            aim_rad: 0.4 * pid as f32,
            aim_pitch: 0.0,
            actions: if (t + pid) % 20 == 0 { ACT_FIRE } else { 0 },
            door_north: false,
        };
        let make = |threads: usize| {
            let mut sim = KnoxSim::new(Arc::clone(&world), ChunkStore::new(true), 4242, threads, SimConfig::default());
            sim.seed_hordes(30_000, [0.7, 0.2, 0.05, 0.05]);
            for pid in 1..=4 {
                sim.upsert_player(pid, 300.0 + 90.0 * pid as f32, 500.0, 0).unwrap();
            }
            sim
        };
        let drive = |sim: &mut KnoxSim, t: u32| {
            for pid in 1..=4 {
                sim.submit_input(input(t, pid));
            }
            if t % 7 == 3 {
                sim.emit_sound(SoundEvent { x: 420.0, y: 500.0, z: 0, radius: 60.0, source_player: 1 });
            }
            sim.step();
            sim.audit().unwrap();
        };
        let mut bg = make(4);
        let mut inline = make(1);
        // Run until a pending step has handed zombies over and a sound is buffered.
        let mut t = 0u32;
        loop {
            drive(&mut bg, t);
            drive(&mut inline, t);
            t += 1;
            let transit: u64 = bg.horde.in_transit_by_kind().iter().sum();
            if bg.horde.pending() && transit > 0 && bg.horde.buffered_sounds() > 0 {
                break;
            }
            assert!(t < 3_000, "never reached a pending step with zombies in transit and a buffered sound");
        }
        assert_eq!(bg.state_hash(), inline.state_hash(), "background and inline horde steps agree");

        let mut h_scratch = Vec::new();
        let mut bytes = Vec::new();
        encode_snapshot_into(&bg, &mut h_scratch, &mut bytes);
        let mut resumed = decode_snapshot(Arc::clone(&world), &bytes, 4).unwrap();
        assert_eq!(resumed.state_hash(), bg.state_hash());
        resumed.audit().unwrap();

        // Control: the same snapshot with the schedule state cleared (no pending step, no
        // buffered sounds) loses the zombies in transit and must not pass for the original.
        let mut cleared = decode_snapshot(Arc::clone(&world), &bytes, 4).unwrap();
        let mut blank = Vec::new();
        knox_sim::horde_tier::HordeTier::new(HordeSim::new(Arc::clone(&world), 64, 1, Default::default()), false)
            .encode_state(&mut blank);
        cleared.horde.decode_state(&blank).unwrap();
        assert!(cleared.audit().is_err(), "[control] without the pending step the ledger does not balance");

        for k in t..t + 180 {
            drive(&mut bg, k);
            drive(&mut inline, k);
            drive(&mut resumed, k);
        }
        assert_eq!(resumed.state_hash(), bg.state_hash(), "resumed run matches the original");
        assert_eq!(inline.state_hash(), bg.state_hash(), "inline run matches the background run");
    }

    #[test]
    fn snapshot_resume_is_bit_for_bit_invisible_and_detects_tampering() {
        let world = Arc::new(HordeWorld::open(1024));
        let mut sim = KnoxSim::new(Arc::clone(&world), ChunkStore::new(true), 777, 1, SimConfig::default());
        sim.seed_hordes(5_000, [0.7, 0.2, 0.05, 0.05]);
        sim.upsert_player(1, 512.0, 512.0, 0).unwrap();
        for t in 0..60 {
            sim.submit_input(PlayerInput {
                player_id: 1,
                seq: t + 1,
                move_x: 0.6,
                move_y: 0.3,
                aim_rad: 0.4,
                aim_pitch: 0.0,
                actions: if t % 20 == 0 { ACT_FIRE } else { 0 },
                door_north: false,
            });
            sim.step();
        }
        sim.audit().unwrap();

        let mut h_scratch = Vec::new();
        let mut bytes = Vec::new();
        encode_snapshot_into(&sim, &mut h_scratch, &mut bytes);

        // Negative control: 1 flipped byte in snapshot MUST be refused!
        let mut bad = bytes.clone();
        bad[32] ^= 0x01;
        assert!(decode_snapshot(Arc::clone(&world), &bad, 1).is_err());

        // Resume into a fresh KnoxSim and run both forward 60 more ticks -> hashes MUST match bit-for-bit!
        let mut resumed = decode_snapshot(Arc::clone(&world), &bytes, 4).unwrap();
        assert_eq!(sim.state_hash(), resumed.state_hash());

        for t in 60..120 {
            let inp = PlayerInput {
                player_id: 1,
                seq: t + 1,
                move_x: -0.4,
                move_y: 0.7,
                aim_rad: 1.1,
                aim_pitch: 0.0,
                actions: 0,
                door_north: false,
            };
            sim.submit_input(inp);
            resumed.submit_input(inp);
            sim.step();
            resumed.step();
        }
        assert_eq!(sim.state_hash(), resumed.state_hash());
        resumed.audit().unwrap();
    }

    /// Resume with everything new in format 2 live at the moment of the save: a car mid-drive
    /// (contacts warm-starting), zombies following a flow field round a wall, a damaged door.
    #[test]
    fn snapshot_resume_with_vehicles_and_flow_fields_is_bit_exact() {
        use knox_sim::{ACT_SHOUT, KIND_SPRINTER};
        use knox_world::{TILE_DOOR_N, TILE_FLOOR, TILE_WALL_N};
        let world = Arc::new(HordeWorld::open(1024));
        let mut chunks = ChunkStore::new(true);
        for x in 20..62 {
            let bits = if x == 44 { TILE_FLOOR | TILE_DOOR_N } else { TILE_FLOOR | TILE_WALL_N };
            chunks.set_tile_flags(x, 50, 0, bits);
        }
        let cfg = SimConfig {
            horde_stride: 1,
            ..SimConfig::default()
        };
        let mut sim = KnoxSim::new(Arc::clone(&world), chunks, 909, 1, cfg);
        sim.upsert_player(1, 40.5, 53.5, 0).unwrap();
        for k in 0..12 {
            sim.spawn_active_direct(30.5 + 2.0 * k as f32, 46.5, 0, KIND_SPRINTER, 0).unwrap();
        }
        let car = sim.spawn_vehicle(20.0, 80.0, 0, 0.0).unwrap();
        // The player paces east-west so the flow goals lag it by up to FLOW_GOAL_SLACK tiles
        // (a resumed server must restore those goals, not rebuild at the player's tile).
        let input = |t: u32| PlayerInput {
            player_id: 1,
            seq: t + 1,
            move_x: if (t / 70) % 2 == 0 { 0.35 } else { -0.35 },
            move_y: 0.0,
            aim_rad: 0.0,
            aim_pitch: 0.0,
            actions: if t % 30 == 0 { ACT_SHOUT } else { 0 },
            door_north: false,
        };
        for t in 0..150 {
            sim.submit_input(input(t));
            sim.drive_vehicle(car, 0.8, 0.15, 0.0);
            sim.step();
        }
        assert!(sim.core().flow.fields_in_use > 0, "flow fields are live at the save");
        assert!(sim.physics.awake[sim.physics.vehicles[car].body_idx as usize], "the car is moving at the save");

        let mut h_scratch = Vec::new();
        let mut bytes = Vec::new();
        encode_snapshot_into(&sim, &mut h_scratch, &mut bytes);
        let mut resumed = decode_snapshot(Arc::clone(&world), &bytes, 4).unwrap();
        let mut no_flow = decode_snapshot(Arc::clone(&world), &bytes, 1).unwrap();
        no_flow.core_mut_unrecorded().flow.enabled = false;
        let mut nudged = decode_snapshot(Arc::clone(&world), &bytes, 1).unwrap();
        let b = nudged.physics.vehicles[car].body_idx as usize;
        nudged.physics.lin_vel[b].x += 1e-4;
        assert_eq!(sim.state_hash(), resumed.state_hash());
        let flow_bytes = |s: &KnoxSim| {
            let mut v = Vec::new();
            s.core().flow.encode_state(&mut v);
            v
        };
        assert_eq!(flow_bytes(&sim), flow_bytes(&resumed), "same flow goals after resume");
        let probe_all = |s: &KnoxSim| -> Vec<Option<(u16, bool)>> {
            (0..40).flat_map(|k| (0..12).map(move |j| (k, j))).map(|(k, j)| s.core().flow.probe(0, 20 + k, 44 + j)).collect()
        };

        for t in 150..550 {
            for s in [&mut sim, &mut resumed, &mut no_flow, &mut nudged] {
                s.submit_input(input(t));
                s.drive_vehicle(car, 0.8, 0.15, 0.0);
                s.step();
            }
            if t == 150 {
                assert!(probe_all(&sim).iter().any(|p| p.is_some_and(|(c, _)| c != u16::MAX)), "the field has costs");
                assert_eq!(probe_all(&sim), probe_all(&resumed), "identical fields on the first resumed tick");
            }
        }
        assert_eq!(sim.state_hash(), resumed.state_hash(), "resumed run (4 threads) matches bit for bit");
        assert_eq!(flow_bytes(&sim), flow_bytes(&resumed));
        assert_eq!(probe_all(&sim), probe_all(&resumed), "identical field costs");
        resumed.audit().unwrap();
        assert_ne!(sim.state_hash(), no_flow.state_hash(), "[control] without its flow fields the run diverges");
        assert_ne!(sim.state_hash(), nudged.state_hash(), "[control] a 0.1 mm/s change to the car diverges");
    }

    /// Format 4 keeps `walls_hold`. Control: a sim saved without it resumes without it.
    #[test]
    fn snapshot_keeps_walls_hold_with_control() {
        let world = Arc::new(HordeWorld::open(256));
        for hold in [true, false] {
            let cfg = SimConfig { walls_hold: hold, ..SimConfig::default() };
            let mut sim = KnoxSim::new(Arc::clone(&world), ChunkStore::new(true), 9, 1, cfg);
            sim.upsert_player(1, 100.0, 100.0, 0).unwrap();
            sim.step();
            let (mut h, mut bytes) = (Vec::new(), Vec::new());
            encode_snapshot_into(&sim, &mut h, &mut bytes);
            let resumed = decode_snapshot(Arc::clone(&world), &bytes, 1).unwrap();
            assert_eq!(resumed.core().cfg.walls_hold, hold);
            assert_eq!(resumed.core().cfg, sim.core().cfg);
        }
    }
}
