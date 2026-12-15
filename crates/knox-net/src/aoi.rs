//! Zero-allocation Area-of-Interest (AOI) gatherer and delta-quantized snapshot packer.

use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;

use knox_horde::MegaInfo;
use knox_sim::horde_tier::HordeTier as HordeSim;
use knox_sim::{EMPTY_SLOT, SimCore, hash_cell2d, kind_max_hp};

use crate::wire::{
    ENT_DELTA_PLAYER, ENT_DELTA_ZOMBIE, ENT_FULL_PLAYER, ENT_FULL_ZOMBIE, MTU_SAFE_BYTES,
    PKT_SNAPSHOT, begin_packet, finish_packet, quantize_coord,
};

pub const BASELINE_SLOTS: usize = 256;
const BASELINE_MASK: usize = BASELINE_SLOTS - 1;

#[derive(Clone, Copy, Debug, Default)]
pub struct BaselineEntry {
    pub key: u32,
    pub qx: i32,
    pub qy: i32,
    pub z: i8,
    pub meta: u8,
    pub hp_pct: u8,
    pub sent_tick: u32,
}

#[derive(Clone, Copy, Debug, Default)]
struct Candidate {
    priority: u32,
    is_player: bool,
    slot: u32,
}

#[derive(Clone, Debug)]
pub struct ClientAoiState {
    pub acked_tick: u32,
    pub entries: [BaselineEntry; BASELINE_SLOTS],
}

impl Default for ClientAoiState {
    fn default() -> Self {
        Self {
            acked_tick: 0,
            entries: [BaselineEntry::default(); BASELINE_SLOTS],
        }
    }
}

impl ClientAoiState {
    #[inline]
    fn slot_idx(key: u32) -> usize {
        ((key.wrapping_mul(0x9E37_79B1)) >> 24) as usize & BASELINE_MASK
    }

    #[inline]
    pub fn lookup(&self, key: u32, max_acked_tick: u32) -> Option<BaselineEntry> {
        let base = Self::slot_idx(key);
        for probe in 0..4 {
            let e = self.entries[(base + probe) & BASELINE_MASK];
            if e.key == key && e.sent_tick <= max_acked_tick && max_acked_tick != 0 {
                return Some(e);
            }
        }
        None
    }

    #[inline]
    pub fn record(&mut self, entry: BaselineEntry) {
        let base = Self::slot_idx(entry.key);
        let mut oldest_idx = base;
        let mut oldest_tick = u32::MAX;
        for probe in 0..4 {
            let idx = (base + probe) & BASELINE_MASK;
            let cur = self.entries[idx];
            if cur.key == 0 || cur.key == entry.key {
                self.entries[idx] = entry;
                return;
            }
            if cur.sent_tick < oldest_tick {
                oldest_tick = cur.sent_tick;
                oldest_idx = idx;
            }
        }
        self.entries[oldest_idx] = entry;
    }
}

pub struct AoiScratch {
    candidates: Vec<Candidate>,
    megas: [MegaInfo; 8],
    nmegas: usize,
    megas_tick: u64,
}

impl Default for AoiScratch {
    fn default() -> Self {
        Self::new()
    }
}

impl AoiScratch {
    pub fn new() -> Self {
        Self {
            candidates: Vec::with_capacity(256),
            megas: [MegaInfo::default(); 8],
            nmegas: 0,
            megas_tick: u64::MAX,
        }
    }

    pub fn pack_snapshot_for_player(
        &mut self,
        core: &SimCore,
        horde: &HordeSim,
        viewer_slot: usize,
        aoi_chunks: i32,
        client_state: &mut ClientAoiState,
        out_pkt: &mut Vec<u8>,
    ) -> (u32, u32) {
        self.candidates.clear();
        if self.megas_tick != core.tick {
            self.nmegas = horde.megas(&mut self.megas).min(self.megas.len());
            self.megas_tick = core.tick;
        }
        let server_tick = core.tick as u32;
        let baseline_tick = client_state.acked_tick;

        let vx = core.players.x[viewer_slot];
        let vy = core.players.y[viewer_slot];
        let vz = core.players.z[viewer_slot];
        let v_qx = quantize_coord(vx);
        let v_qy = quantize_coord(vy);
        let v_cx = (vx.floor() as i32) >> 3;
        let v_cy = (vy.floor() as i32) >> 3;
        let viewer_pid = core.players.id[viewer_slot];

        // Walk concentric Chebyshev rings (nearest chunks first) and cap candidate budget to MTU need (144)
        const MAX_CANDS: usize = 144;
        let rad = aoi_chunks.clamp(1, 8);
        'rings: for ring in 0..=rad {
            for dcy in -ring..=ring {
                for dcx in -ring..=ring {
                    if dcx.abs().max(dcy.abs()) != ring {
                        continue;
                    }
                    let cx = v_cx + dcx;
                    let cy = v_cy + dcy;
                    let dist_chunks = (ring as u32) + 1;
                    let bucket = hash_cell2d(cx, cy);

                    let mut p_cur = core.players.grid.head[bucket];
                    while p_cur != EMPTY_SLOT {
                        let ps = p_cur as usize;
                        p_cur = core.players.grid.next[ps];
                        if ps == viewer_slot
                            || core.players.grid.cell_x[ps] != cx
                            || core.players.grid.cell_y[ps] != cy
                        {
                            continue;
                        }
                        let key = 0x8000_0000 | (core.players.id[ps] & 0x7FFF_FFFF);
                        let staleness = client_state
                            .lookup(key, server_tick)
                            .map_or(64, |b| server_tick.saturating_sub(b.sent_tick).min(64));
                        let prio = 10_000 + (staleness * 128) / dist_chunks;
                        self.candidates.push(Candidate {
                            priority: prio,
                            is_player: true,
                            slot: ps as u32,
                        });
                        if self.candidates.len() >= MAX_CANDS {
                            break 'rings;
                        }
                    }

                    let mut z_cur = core.active.grid.head[bucket];
                    while z_cur != EMPTY_SLOT {
                        let zs = z_cur as usize;
                        z_cur = core.active.grid.next[zs];
                        if core.active.grid.cell_x[zs] != cx || core.active.grid.cell_y[zs] != cy {
                            continue;
                        }
                        let key = core.active.id[zs] & 0x7FFF_FFFF;
                        let staleness = client_state
                            .lookup(key, server_tick)
                            .map_or(64, |b| server_tick.saturating_sub(b.sent_tick).min(64));
                        let prio = (staleness * 64) / dist_chunks;
                        self.candidates.push(Candidate {
                            priority: prio,
                            is_player: false,
                            slot: zs as u32,
                        });
                        if self.candidates.len() >= MAX_CANDS {
                            break 'rings;
                        }
                    }
                }
            }
        }

        self.candidates
            .sort_unstable_by_key(|c| std::cmp::Reverse(c.priority));

        begin_packet(out_pkt, PKT_SNAPSHOT);
        out_pkt.extend_from_slice(&server_tick.to_le_bytes());
        out_pkt.extend_from_slice(&baseline_tick.to_le_bytes());
        out_pkt.extend_from_slice(&core.players.last_seq[viewer_slot].to_le_bytes());
        out_pkt.extend_from_slice(&v_qx.to_le_bytes());
        out_pkt.extend_from_slice(&v_qy.to_le_bytes());
        out_pkt.push(vz as u8);
        out_pkt.extend_from_slice(&core.players.hp[viewer_slot].to_le_bytes());
        out_pkt.extend_from_slice(&core.players.stamina[viewer_slot].to_le_bytes());
        out_pkt.extend_from_slice(&core.players.kills[viewer_slot].to_le_bytes());
        let ent_count_pos = out_pkt.len();
        out_pkt.extend_from_slice(&0u16.to_le_bytes());
        let mega_count_pos = out_pkt.len();
        out_pkt.push(0);

        let entity_byte_limit = MTU_SAFE_BYTES - 28;
        let mut written = 0u16;
        let mut suppressed = 0u32;

        for cand in &self.candidates {
            if out_pkt.len() + 12 > entity_byte_limit {
                break;
            }
            if cand.is_player {
                let ps = cand.slot as usize;
                let pid = core.players.id[ps] & 0x7FFF_FFFF;
                if pid == viewer_pid {
                    continue;
                }
                let key = 0x8000_0000 | pid;
                let qx = quantize_coord(core.players.x[ps]);
                let qy = quantize_coord(core.players.y[ps]);
                let z = core.players.z[ps];
                let meta = (core.players.flags[ps] & 0xFF) as u8;
                let hp_pct = core.players.hp[ps].min(100) as u8;

                if let Some(base) = client_state.lookup(key, baseline_tick) {
                    let dqx = qx - base.qx;
                    let dqy = qy - base.qy;
                    if dqx == 0
                        && dqy == 0
                        && z == base.z
                        && meta == base.meta
                        && hp_pct == base.hp_pct
                    {
                        suppressed += 1;
                        continue;
                    }
                    if (-127..=127).contains(&dqx)
                        && (-127..=127).contains(&dqy)
                        && z == base.z
                        && meta == base.meta
                        && hp_pct == base.hp_pct
                    {
                        out_pkt.push(ENT_DELTA_PLAYER);
                        out_pkt.extend_from_slice(&pid.to_le_bytes());
                        out_pkt.push(dqx as i8 as u8);
                        out_pkt.push(dqy as i8 as u8);
                        client_state.record(BaselineEntry {
                            key,
                            qx,
                            qy,
                            z,
                            meta,
                            hp_pct,
                            sent_tick: server_tick,
                        });
                        written += 1;
                        continue;
                    }
                }

                let rel_x = (qx - v_qx).clamp(i16::MIN as i32, i16::MAX as i32) as i16;
                let rel_y = (qy - v_qy).clamp(i16::MIN as i32, i16::MAX as i32) as i16;
                out_pkt.push(ENT_FULL_PLAYER);
                out_pkt.extend_from_slice(&pid.to_le_bytes());
                out_pkt.extend_from_slice(&rel_x.to_le_bytes());
                out_pkt.extend_from_slice(&rel_y.to_le_bytes());
                out_pkt.push(z as u8);
                out_pkt.push(meta);
                out_pkt.push(hp_pct);
                client_state.record(BaselineEntry {
                    key,
                    qx,
                    qy,
                    z,
                    meta,
                    hp_pct,
                    sent_tick: server_tick,
                });
                written += 1;
            } else {
                let zs = cand.slot as usize;
                let zid = core.active.id[zs] & 0x7FFF_FFFF;
                let key = zid;
                let qx = quantize_coord(core.active.x[zs]);
                let qy = quantize_coord(core.active.y[zs]);
                let z = core.active.z[zs];
                let meta = ((core.active.kind[zs] & 0x07) << 5) | (core.active.state[zs] & 0x1F);
                let max_hp = kind_max_hp(core.active.kind[zs]).max(1);
                let hp_pct = ((core.active.hp[zs] as u32 * 100) / max_hp as u32).min(100) as u8;

                if let Some(base) = client_state.lookup(key, baseline_tick) {
                    let dqx = qx - base.qx;
                    let dqy = qy - base.qy;
                    if dqx == 0
                        && dqy == 0
                        && z == base.z
                        && meta == base.meta
                        && hp_pct == base.hp_pct
                    {
                        suppressed += 1;
                        continue;
                    }
                    if (-127..=127).contains(&dqx)
                        && (-127..=127).contains(&dqy)
                        && z == base.z
                        && meta == base.meta
                        && hp_pct == base.hp_pct
                    {
                        out_pkt.push(ENT_DELTA_ZOMBIE);
                        out_pkt.extend_from_slice(&zid.to_le_bytes());
                        out_pkt.push(dqx as i8 as u8);
                        out_pkt.push(dqy as i8 as u8);
                        client_state.record(BaselineEntry {
                            key,
                            qx,
                            qy,
                            z,
                            meta,
                            hp_pct,
                            sent_tick: server_tick,
                        });
                        written += 1;
                        continue;
                    }
                }

                let rel_x = (qx - v_qx).clamp(i16::MIN as i32, i16::MAX as i32) as i16;
                let rel_y = (qy - v_qy).clamp(i16::MIN as i32, i16::MAX as i32) as i16;
                out_pkt.push(ENT_FULL_ZOMBIE);
                out_pkt.extend_from_slice(&zid.to_le_bytes());
                out_pkt.extend_from_slice(&rel_x.to_le_bytes());
                out_pkt.extend_from_slice(&rel_y.to_le_bytes());
                out_pkt.push(z as u8);
                out_pkt.push(meta);
                out_pkt.push(hp_pct);
                client_state.record(BaselineEntry {
                    key,
                    qx,
                    qy,
                    z,
                    meta,
                    hp_pct,
                    sent_tick: server_tick,
                });
                written += 1;
            }
        }

        // Nearby mega-horde warnings cached once per tick from `knox-horde::Sim::megas`
        let mut megas_written = 0u8;
        for m in &self.megas[..self.nmegas] {
            if megas_written >= 2 || out_pkt.len() + 16 > MTU_SAFE_BYTES {
                break;
            }
            let dx = m.x - vx;
            let dy = m.y - vy;
            if dx * dx + dy * dy <= 300.0 * 300.0 {
                out_pkt.extend_from_slice(&m.x.to_le_bytes());
                out_pkt.extend_from_slice(&m.y.to_le_bytes());
                out_pkt.extend_from_slice(&m.count.to_le_bytes());
                megas_written += 1;
            }
        }

        let wb = written.to_le_bytes();
        out_pkt[ent_count_pos] = wb[0];
        out_pkt[ent_count_pos + 1] = wb[1];
        out_pkt[mega_count_pos] = megas_written;
        finish_packet(out_pkt);
        debug_assert!(out_pkt.len() <= MTU_SAFE_BYTES);
        (written as u32, suppressed)
    }
}

struct AoiJob {
    epoch: u64,
    core: Option<Arc<SimCore>>,
    megas: [MegaInfo; 8],
    nmegas: usize,
    stride: usize,
    phase: usize,
    aoi_chunks: i32,
    quit: bool,
}

struct AoiWorkerShard {
    states: Vec<ClientAoiState>,
    scratch: AoiScratch,
    pkt_buf: Vec<u8>,
    bytes_packed: u64,
    packets_packed: u64,
    suppressed: u64,
}

struct AoiShared {
    job: Mutex<AoiJob>,
    wake: Condvar,
    done: Mutex<usize>,
    finished: Condvar,
    shards: Vec<Mutex<AoiWorkerShard>>,
}

/// Zero-allocation multi-threaded AOI snapshot packer across `1..N` worker threads (`#![forbid(unsafe_code)]`).
pub struct ParallelAoiPacker {
    shared: Arc<AoiShared>,
    threads: Vec<JoinHandle<()>>,
    total_clients: usize,
}

#[inline]
fn shard_bounds(total: usize, workers: usize, k: usize) -> (usize, usize) {
    let per = total.div_ceil(workers);
    ((k * per).min(total), ((k + 1) * per).min(total))
}

impl ParallelAoiPacker {
    pub fn new(workers: usize, total_clients: usize) -> Self {
        let workers = workers.max(1);
        let shards = (0..workers)
            .map(|k| {
                let (from, to) = shard_bounds(total_clients, workers, k);
                Mutex::new(AoiWorkerShard {
                    states: (from..to).map(|_| ClientAoiState::default()).collect(),
                    scratch: AoiScratch::new(),
                    pkt_buf: Vec::with_capacity(MTU_SAFE_BYTES + 64),
                    bytes_packed: 0,
                    packets_packed: 0,
                    suppressed: 0,
                })
            })
            .collect();

        let shared = Arc::new(AoiShared {
            job: Mutex::new(AoiJob {
                epoch: 0,
                core: None,
                megas: [MegaInfo::default(); 8],
                nmegas: 0,
                stride: 2,
                phase: 0,
                aoi_chunks: 5,
                quit: false,
            }),
            wake: Condvar::new(),
            done: Mutex::new(0),
            finished: Condvar::new(),
            shards,
        });

        let threads = (0..workers)
            .map(|k| {
                let sh = Arc::clone(&shared);
                std::thread::Builder::new()
                    .name(format!("knox-aoi-{k}"))
                    .spawn(move || aoi_worker_loop(&sh, k, workers, total_clients))
                    .expect("failed to spawn knox-aoi worker")
            })
            .collect();

        Self {
            shared,
            threads,
            total_clients,
        }
    }

    /// Packs staggered AOI snapshots in parallel with **zero heap allocations**!
    /// Returns `(packets_packed, bytes_packed, delta_zero_suppressed)` for this tick.
    pub fn pack_staggered(
        &self,
        core: &Arc<SimCore>,
        horde: &HordeSim,
        stride: usize,
        phase: usize,
        aoi_chunks: i32,
    ) -> (u64, u64, u64) {
        let mut megas = [MegaInfo::default(); 8];
        let nmegas = horde.megas(&mut megas).min(8);
        *self.shared.done.lock().unwrap() = 0;
        {
            let mut job = self.shared.job.lock().unwrap();
            job.epoch = job.epoch.wrapping_add(1);
            job.core = Some(Arc::clone(core));
            job.megas = megas;
            job.nmegas = nmegas;
            job.stride = stride.max(1);
            job.phase = phase;
            job.aoi_chunks = aoi_chunks;
        }
        self.shared.wake.notify_all();
        let mut done = self.shared.done.lock().unwrap();
        while *done < self.threads.len() {
            done = self.shared.finished.wait(done).unwrap();
        }
        drop(done);
        self.shared.job.lock().unwrap().core = None;

        let mut pkts = 0u64;
        let mut bytes = 0u64;
        let mut supp = 0u64;
        for sh in &self.shared.shards {
            let g = sh.lock().unwrap();
            pkts += g.packets_packed;
            bytes += g.bytes_packed;
            supp += g.suppressed;
        }
        let _ = self.total_clients;
        (pkts, bytes, supp)
    }
}

fn aoi_worker_loop(shared: &AoiShared, k: usize, workers: usize, total_clients: usize) {
    let mut seen_epoch = 0u64;
    let (from, to) = shard_bounds(total_clients, workers, k);
    loop {
        let (core, megas, nmegas, stride, phase, aoi_chunks) = {
            let mut job = shared.job.lock().unwrap();
            while job.epoch == seen_epoch && !job.quit {
                job = shared.wake.wait(job).unwrap();
            }
            if job.quit {
                return;
            }
            seen_epoch = job.epoch;
            (
                job.core.as_ref().expect("AOI job carries SimCore").clone(),
                job.megas,
                job.nmegas,
                job.stride,
                job.phase,
                job.aoi_chunks,
            )
        };
        {
            let mut shard = shared.shards[k].lock().unwrap();
            shard.bytes_packed = 0;
            shard.packets_packed = 0;
            shard.suppressed = 0;
            shard.scratch.megas = megas;
            shard.scratch.nmegas = nmegas;
            shard.scratch.megas_tick = core.tick;

            let max_p = core.players.n.min(to);
            if from < max_p {
                for ps in from..max_p {
                    if (ps + phase) % stride == 0 {
                        let local_idx = ps - from;
                        let AoiWorkerShard {
                            states,
                            scratch,
                            pkt_buf,
                            ..
                        } = &mut *shard;
                        // `megas_tick == core.tick`, so `horde` is never queried inside `pack_snapshot_inner`!
                        let (_, s_cnt) = pack_snapshot_cached(
                            scratch,
                            &core,
                            ps,
                            aoi_chunks,
                            &mut states[local_idx],
                            pkt_buf,
                        );
                        states[local_idx].acked_tick = core.tick as u32;
                        shard.bytes_packed += pkt_buf.len() as u64;
                        shard.packets_packed += 1;
                        shard.suppressed += s_cnt as u64;
                    }
                }
            }
        }
        drop(core);
        *shared.done.lock().unwrap() += 1;
        shared.finished.notify_one();
    }
}

impl Drop for ParallelAoiPacker {
    fn drop(&mut self) {
        self.shared.job.lock().unwrap().quit = true;
        self.shared.wake.notify_all();
        for h in self.threads.drain(..) {
            let _ = h.join();
        }
    }
}

fn pack_snapshot_cached(
    scratch: &mut AoiScratch,
    core: &SimCore,
    viewer_slot: usize,
    aoi_chunks: i32,
    client_state: &mut ClientAoiState,
    out_pkt: &mut Vec<u8>,
) -> (u32, u32) {
    scratch.candidates.clear();
    let server_tick = core.tick as u32;
    let baseline_tick = client_state.acked_tick;

    let vx = core.players.x[viewer_slot];
    let vy = core.players.y[viewer_slot];
    let vz = core.players.z[viewer_slot];
    let v_qx = quantize_coord(vx);
    let v_qy = quantize_coord(vy);
    let v_cx = (vx.floor() as i32) >> 3;
    let v_cy = (vy.floor() as i32) >> 3;
    let viewer_pid = core.players.id[viewer_slot];

    const MAX_CANDS: usize = 144;
    let rad = aoi_chunks.clamp(1, 8);
    'rings: for ring in 0..=rad {
        for dcy in -ring..=ring {
            for dcx in -ring..=ring {
                if dcx.abs().max(dcy.abs()) != ring {
                    continue;
                }
                let cx = v_cx + dcx;
                let cy = v_cy + dcy;
                let dist_chunks = (ring as u32) + 1;
                let bucket = hash_cell2d(cx, cy);

                let mut p_cur = core.players.grid.head[bucket];
                while p_cur != EMPTY_SLOT {
                    let ps = p_cur as usize;
                    p_cur = core.players.grid.next[ps];
                    if ps == viewer_slot
                        || core.players.grid.cell_x[ps] != cx
                        || core.players.grid.cell_y[ps] != cy
                    {
                        continue;
                    }
                    let key = 0x8000_0000 | (core.players.id[ps] & 0x7FFF_FFFF);
                    let staleness = client_state
                        .lookup(key, server_tick)
                        .map_or(64, |b| server_tick.saturating_sub(b.sent_tick).min(64));
                    let prio = 10_000 + (staleness * 128) / dist_chunks;
                    scratch.candidates.push(Candidate {
                        priority: prio,
                        is_player: true,
                        slot: ps as u32,
                    });
                    if scratch.candidates.len() >= MAX_CANDS {
                        break 'rings;
                    }
                }

                let mut z_cur = core.active.grid.head[bucket];
                while z_cur != EMPTY_SLOT {
                    let zs = z_cur as usize;
                    z_cur = core.active.grid.next[zs];
                    if core.active.grid.cell_x[zs] != cx || core.active.grid.cell_y[zs] != cy {
                        continue;
                    }
                    let key = core.active.id[zs] & 0x7FFF_FFFF;
                    let staleness = client_state
                        .lookup(key, server_tick)
                        .map_or(64, |b| server_tick.saturating_sub(b.sent_tick).min(64));
                    let prio = (staleness * 64) / dist_chunks;
                    scratch.candidates.push(Candidate {
                        priority: prio,
                        is_player: false,
                        slot: zs as u32,
                    });
                    if scratch.candidates.len() >= MAX_CANDS {
                        break 'rings;
                    }
                }
            }
        }
    }

    scratch
        .candidates
        .sort_unstable_by_key(|c| std::cmp::Reverse(c.priority));

    begin_packet(out_pkt, PKT_SNAPSHOT);
    out_pkt.extend_from_slice(&server_tick.to_le_bytes());
    out_pkt.extend_from_slice(&baseline_tick.to_le_bytes());
    out_pkt.extend_from_slice(&core.players.last_seq[viewer_slot].to_le_bytes());
    out_pkt.extend_from_slice(&v_qx.to_le_bytes());
    out_pkt.extend_from_slice(&v_qy.to_le_bytes());
    out_pkt.push(vz as u8);
    out_pkt.extend_from_slice(&core.players.hp[viewer_slot].to_le_bytes());
    out_pkt.extend_from_slice(&core.players.stamina[viewer_slot].to_le_bytes());
    out_pkt.extend_from_slice(&core.players.kills[viewer_slot].to_le_bytes());
    let ent_count_pos = out_pkt.len();
    out_pkt.extend_from_slice(&0u16.to_le_bytes());
    let mega_count_pos = out_pkt.len();
    out_pkt.push(0);

    let entity_byte_limit = MTU_SAFE_BYTES - 28;
    let mut written = 0u16;
    let mut suppressed = 0u32;

    for cand in &scratch.candidates {
        if out_pkt.len() + 12 > entity_byte_limit {
            break;
        }
        if cand.is_player {
            let ps = cand.slot as usize;
            let pid = core.players.id[ps] & 0x7FFF_FFFF;
            if pid == viewer_pid {
                continue;
            }
            let key = 0x8000_0000 | pid;
            let qx = quantize_coord(core.players.x[ps]);
            let qy = quantize_coord(core.players.y[ps]);
            let z = core.players.z[ps];
            let meta = (core.players.flags[ps] & 0xFF) as u8;
            let hp_pct = core.players.hp[ps].min(100) as u8;

            if let Some(base) = client_state.lookup(key, baseline_tick) {
                let dqx = qx - base.qx;
                let dqy = qy - base.qy;
                if dqx == 0 && dqy == 0 && z == base.z && meta == base.meta && hp_pct == base.hp_pct {
                    suppressed += 1;
                    continue;
                }
                if (-127..=127).contains(&dqx)
                    && (-127..=127).contains(&dqy)
                    && z == base.z
                    && meta == base.meta
                    && hp_pct == base.hp_pct
                {
                    out_pkt.push(ENT_DELTA_PLAYER);
                    out_pkt.extend_from_slice(&pid.to_le_bytes());
                    out_pkt.push(dqx as i8 as u8);
                    out_pkt.push(dqy as i8 as u8);
                    client_state.record(BaselineEntry {
                        key,
                        qx,
                        qy,
                        z,
                        meta,
                        hp_pct,
                        sent_tick: server_tick,
                    });
                    written += 1;
                    continue;
                }
            }

            let rel_x = (qx - v_qx).clamp(i16::MIN as i32, i16::MAX as i32) as i16;
            let rel_y = (qy - v_qy).clamp(i16::MIN as i32, i16::MAX as i32) as i16;
            out_pkt.push(ENT_FULL_PLAYER);
            out_pkt.extend_from_slice(&pid.to_le_bytes());
            out_pkt.extend_from_slice(&rel_x.to_le_bytes());
            out_pkt.extend_from_slice(&rel_y.to_le_bytes());
            out_pkt.push(z as u8);
            out_pkt.push(meta);
            out_pkt.push(hp_pct);
            client_state.record(BaselineEntry {
                key,
                qx,
                qy,
                z,
                meta,
                hp_pct,
                sent_tick: server_tick,
            });
            written += 1;
        } else {
            let zs = cand.slot as usize;
            let zid = core.active.id[zs] & 0x7FFF_FFFF;
            let key = zid;
            let qx = quantize_coord(core.active.x[zs]);
            let qy = quantize_coord(core.active.y[zs]);
            let z = core.active.z[zs];
            let meta = ((core.active.kind[zs] & 0x07) << 5) | (core.active.state[zs] & 0x1F);
            let max_hp = kind_max_hp(core.active.kind[zs]).max(1);
            let hp_pct = ((core.active.hp[zs] as u32 * 100) / max_hp as u32).min(100) as u8;

            if let Some(base) = client_state.lookup(key, baseline_tick) {
                let dqx = qx - base.qx;
                let dqy = qy - base.qy;
                if dqx == 0 && dqy == 0 && z == base.z && meta == base.meta && hp_pct == base.hp_pct {
                    suppressed += 1;
                    continue;
                }
                if (-127..=127).contains(&dqx)
                    && (-127..=127).contains(&dqy)
                    && z == base.z
                    && meta == base.meta
                    && hp_pct == base.hp_pct
                {
                    out_pkt.push(ENT_DELTA_ZOMBIE);
                    out_pkt.extend_from_slice(&zid.to_le_bytes());
                    out_pkt.push(dqx as i8 as u8);
                    out_pkt.push(dqy as i8 as u8);
                    client_state.record(BaselineEntry {
                        key,
                        qx,
                        qy,
                        z,
                        meta,
                        hp_pct,
                        sent_tick: server_tick,
                    });
                    written += 1;
                    continue;
                }
            }

            let rel_x = (qx - v_qx).clamp(i16::MIN as i32, i16::MAX as i32) as i16;
            let rel_y = (qy - v_qy).clamp(i16::MIN as i32, i16::MAX as i32) as i16;
            out_pkt.push(ENT_FULL_ZOMBIE);
            out_pkt.extend_from_slice(&zid.to_le_bytes());
            out_pkt.extend_from_slice(&rel_x.to_le_bytes());
            out_pkt.extend_from_slice(&rel_y.to_le_bytes());
            out_pkt.push(z as u8);
            out_pkt.push(meta);
            out_pkt.push(hp_pct);
            client_state.record(BaselineEntry {
                key,
                qx,
                qy,
                z,
                meta,
                hp_pct,
                sent_tick: server_tick,
            });
            written += 1;
        }
    }

    let mut megas_written = 0u8;
    for m in &scratch.megas[..scratch.nmegas] {
        if megas_written >= 2 || out_pkt.len() + 16 > MTU_SAFE_BYTES {
            break;
        }
        let dx = m.x - vx;
        let dy = m.y - vy;
        if dx * dx + dy * dy <= 300.0 * 300.0 {
            out_pkt.extend_from_slice(&m.x.to_le_bytes());
            out_pkt.extend_from_slice(&m.y.to_le_bytes());
            out_pkt.extend_from_slice(&m.count.to_le_bytes());
            megas_written += 1;
        }
    }

    let wb = written.to_le_bytes();
    out_pkt[ent_count_pos] = wb[0];
    out_pkt[ent_count_pos + 1] = wb[1];
    out_pkt[mega_count_pos] = megas_written;
    finish_packet(out_pkt);
    debug_assert!(out_pkt.len() <= MTU_SAFE_BYTES);
    (written as u32, suppressed)
}
