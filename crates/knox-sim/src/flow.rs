//! Per-player flow fields for chasing zombies (the crowd technique large-horde games such as
//! World War Z are known for: one shortest-path field per target shared by every agent chasing
//! it, instead of one path search per agent).
//!
//! A field covers an `FLOW_W x FLOW_W` tile window centred on a player on one storey. Each tile
//! holds the octile path cost (2 per straight step, 3 per diagonal) to the player's tile around
//! walls, and the direction of its next step (the Dijkstra predecessor), so steering reads one
//! byte and touches no map data. A cardinal step through a closed door or unbroken window is
//! allowed at `FLOW_DOOR_COST` extra (the zombie goes there and thumps it). Walls, solid tiles,
//! water and missing floors are impassable.
//!
//! A zombie walks straight at its goal (smooth, as before) while the field's direction is within
//! 45 degrees of the straight one; when they disagree by more (a wall is in the way), or when
//! its straight step is blocked, it takes the field's step instead.
//!
//! **When a field is rebuilt**: its player moved `FLOW_GOAL_SLACK` tiles from the field's goal,
//! changed storey, or a chunk inside the window changed (per-window revision, so a door opening
//! elsewhere rebuilds nothing). Every needed rebuild happens in the same tick (no budget), so the
//! field contents are always a pure function of (goal, storey, current walls).
//!
//! **Resume**: the goals are history, so `encode_state` / `decode_state` carry them in the
//! snapshot; a resumed server rebuilds the same fields from the same walls.
//!
//! **Threads**: `plan` (main thread) decides which fields to rebuild; the builds run on the
//! worker pool (`build_slice`), each field behind its own uncontended `Mutex`.

use std::sync::Mutex;

use knox_horde::World as HordeWorld;
use knox_world::ChunkStore;
use knox_world::chunk::{
    CHUNK_DIM, TILE_DOOR_N, TILE_DOOR_W, TILE_WIN_N, TILE_WIN_W, edge_blocks_move_n,
    edge_blocks_move_w, tile_walkable,
};
use knox_world::math::mix64;

use crate::active::world_walkable_at;
use crate::entities::{PFLAG_ALIVE, PlayerSoA};

pub const FLOW_W: i32 = 64;
pub const FLOW_HALF: i32 = FLOW_W / 2;
const FLOW_TILES: usize = (FLOW_W * FLOW_W) as usize;
/// The flags copy has a 1-tile border so edges on the far side of border tiles are known.
const FW: i32 = FLOW_W + 2;
pub const FLOW_DOOR_COST: u16 = 12;
pub const FLOW_UNREACHED: u16 = u16::MAX;
/// The player must move this many tiles (Chebyshev) from a field's goal before it is rebuilt.
pub const FLOW_GOAL_SLACK: i32 = 3;
const NO_FIELD: u16 = u16::MAX;
const NO_DIR: u8 = u8::MAX;
/// In the private flags copy only (bit 15 means BREACHED_W in real tiles; it is re-derived).
const WALKABLE_BIT: u16 = 1 << 15;

const DIRS8: [(i32, i32); 8] = [(1, 0), (-1, 0), (0, 1), (0, -1), (1, 1), (1, -1), (-1, 1), (-1, -1)];
const OPPOSITE: [u8; 8] = [1, 0, 3, 2, 7, 6, 5, 4];

#[derive(Clone, Debug)]
pub struct FlowField {
    pub in_use: bool,
    pub player_id: u32,
    pub z: i8,
    pub goal_tx: i32,
    pub goal_ty: i32,
    pub x0: i32,
    pub y0: i32,
    /// Fingerprint of the chunks under the window when it was built.
    pub window_rev: u64,
    /// No blocking edge or impassable tile anywhere in the window: straight lines are shortest.
    pub trivial: bool,
    cost: Vec<u16>,
    dir: Vec<u8>,
}

impl FlowField {
    fn new() -> Self {
        Self {
            in_use: false,
            player_id: 0,
            z: 0,
            goal_tx: 0,
            goal_ty: 0,
            x0: 0,
            y0: 0,
            window_rev: 0,
            trivial: true,
            cost: vec![FLOW_UNREACHED; FLOW_TILES],
            dir: vec![NO_DIR; FLOW_TILES],
        }
    }

    #[inline]
    fn local(&self, tx: i32, ty: i32) -> Option<usize> {
        let lx = tx - self.x0;
        let ly = ty - self.y0;
        if lx < 0 || ly < 0 || lx >= FLOW_W || ly >= FLOW_W {
            None
        } else {
            Some((ly * FLOW_W + lx) as usize)
        }
    }

    /// Path cost from tile `(tx, ty)` to the goal (`FLOW_UNREACHED` outside or unreachable;
    /// a trivial field was never searched and reports `FLOW_UNREACHED` everywhere).
    #[inline]
    pub fn cost_at(&self, tx: i32, ty: i32) -> u16 {
        self.local(tx, ty).map_or(FLOW_UNREACHED, |i| self.cost[i])
    }
}

/// Per-thread build scratch (window flags copy and Dijkstra heap).
#[derive(Clone, Debug)]
pub struct FlowScratch {
    flags: Vec<u16>,
    heap: Vec<(u32, u32)>,
}

impl Default for FlowScratch {
    fn default() -> Self {
        Self {
            flags: vec![0; (FW * FW) as usize],
            heap: Vec::with_capacity(FLOW_TILES * 8 + 16),
        }
    }
}

/// The step rule shared by every build. `at(x, y)` returns a tile's flags with `WALKABLE_BIT`
/// set when it can be stood on. Returns the cost of stepping from `(ax, ay)` by `(dx, dy)`, or
/// `None` when the step is impossible.
#[inline]
fn step_rule(at: impl Fn(i32, i32) -> u16, ax: i32, ay: i32, dx: i32, dy: i32) -> Option<u16> {
    let walk = |x: i32, y: i32| at(x, y) & WALKABLE_BIT != 0;
    // Edge between (x, y) and its cardinal neighbour: (blocked, breakable door/window).
    let edge = |x: i32, y: i32, ddx: i32, ddy: i32| -> (bool, bool) {
        let (f, north) = match (ddx, ddy) {
            (1, 0) => (at(x + 1, y), false),
            (-1, 0) => (at(x, y), false),
            (0, 1) => (at(x, y + 1), true),
            _ => (at(x, y), true),
        };
        let f = f & !WALKABLE_BIT;
        if north {
            (edge_blocks_move_n(f), f & (TILE_DOOR_N | TILE_WIN_N) != 0)
        } else {
            (edge_blocks_move_w(f), f & (TILE_DOOR_W | TILE_WIN_W) != 0)
        }
    };
    let (bx, by) = (ax + dx, ay + dy);
    if !walk(bx, by) {
        return None;
    }
    if dx == 0 || dy == 0 {
        return match edge(ax, ay, dx, dy) {
            (false, _) => Some(2),
            (true, true) => Some(2 + FLOW_DOOR_COST),
            (true, false) => None,
        };
    }
    // Diagonal: both two-step corners must be open (same rule as `ChunkStore::can_step_tile`).
    let via_x = walk(bx, ay) && !edge(ax, ay, dx, 0).0 && !edge(bx, ay, 0, dy).0;
    let via_y = walk(ax, by) && !edge(ax, ay, 0, dy).0 && !edge(ax, by, dx, 0).0;
    if via_x && via_y { Some(3) } else { None }
}

#[inline]
fn tile_code(chunks: &ChunkStore, world: &HordeWorld, x: i32, y: i32, z: i8) -> u16 {
    let f = chunks.tile_flags(x, y, z as i32);
    let ground_ok = z != 0 || world_walkable_at(world, x as f32 + 0.5, y as f32 + 0.5);
    (f & !WALKABLE_BIT) | if tile_walkable(f) && ground_ok { WALKABLE_BIT } else { 0 }
}

/// Fingerprint of every chunk under the tile window `[x0-1, x0+FLOW_W] x [y0-1, y0+FLOW_W]`.
/// Any wall/door/window change bumps that chunk's revision and so changes the fingerprint.
fn window_revision(chunks: &ChunkStore, x0: i32, y0: i32) -> u64 {
    let (cx0, cy0) = ((x0 - 1).div_euclid(CHUNK_DIM), (y0 - 1).div_euclid(CHUNK_DIM));
    let (cx1, cy1) = ((x0 + FLOW_W).div_euclid(CHUNK_DIM), (y0 + FLOW_W).div_euclid(CHUNK_DIM));
    let mut h = 0x5157_u64;
    for cy in cy0..=cy1 {
        for cx in cx0..=cx1 {
            if let Some(ch) = chunks.chunk(cx, cy) {
                let key = ((cx as u32 as u64) << 32) | cy as u32 as u64;
                h = h.wrapping_add(mix64(key ^ ((ch.revision as u64) << 17) ^ ch.levels.len() as u64));
            }
        }
    }
    h
}

/// Builds `field` (whose goal, storey and window origin are already set). Pure: the result
/// depends only on those and on `chunks` / `world`.
fn build_field(field: &mut FlowField, scratch: &mut FlowScratch, chunks: &ChunkStore, world: &HordeWorld) {
    let (x0, y0, z) = (field.x0, field.y0, field.z);
    let (wx0, wy0) = (x0 - 1, y0 - 1);
    let mut trivial = true;
    for ly in 0..FW {
        for lx in 0..FW {
            let code = tile_code(chunks, world, wx0 + lx, wy0 + ly, z);
            let f = code & !WALKABLE_BIT;
            if code & WALKABLE_BIT == 0 || edge_blocks_move_n(f) || edge_blocks_move_w(f) {
                trivial = false;
            }
            scratch.flags[(ly * FW + lx) as usize] = code;
        }
    }
    field.trivial = trivial;
    field.window_rev = window_revision(chunks, x0, y0);
    if trivial {
        return; // straight lines are shortest; nothing to search
    }
    field.cost.fill(FLOW_UNREACHED);
    field.dir.fill(NO_DIR);
    let flags = &scratch.flags;
    let at = |x: i32, y: i32| -> u16 {
        let (lx, ly) = (x - wx0, y - wy0);
        if lx < 0 || ly < 0 || lx >= FW || ly >= FW { 0 } else { flags[(ly * FW + lx) as usize] }
    };
    // Dijkstra from the goal outward.
    let heap = &mut scratch.heap;
    heap.clear();
    let gi = ((field.goal_ty - y0) * FLOW_W + (field.goal_tx - x0)) as usize;
    field.cost[gi] = 0;
    heap_push(heap, (0, gi as u32));
    while let Some((c, idx)) = heap_pop(heap) {
        if c > field.cost[idx as usize] as u32 {
            continue;
        }
        let lx = idx as i32 % FLOW_W;
        let ly = idx as i32 / FLOW_W;
        let (ax, ay) = (x0 + lx, y0 + ly);
        for (k, &(dx, dy)) in DIRS8.iter().enumerate() {
            let (nlx, nly) = (lx + dx, ly + dy);
            if nlx < 0 || nly < 0 || nlx >= FLOW_W || nly >= FLOW_W {
                continue;
            }
            // Cost of the step a zombie standing on the neighbour would take toward this tile.
            let Some(sc) = step_rule(at, ax + dx, ay + dy, -dx, -dy) else {
                continue;
            };
            let nc = c + sc as u32;
            let ni = (nly * FLOW_W + nlx) as usize;
            if nc < field.cost[ni] as u32 && nc < FLOW_UNREACHED as u32 && heap.len() < heap.capacity() {
                field.cost[ni] = nc as u16;
                field.dir[ni] = OPPOSITE[k];
                heap_push(heap, (nc, ni as u32));
            }
        }
    }
}

#[derive(Debug)]
pub struct FlowFields {
    pub enabled: bool,
    fields: Vec<Mutex<FlowField>>,
    /// Field index per player slot (`u16::MAX` = none), valid for the current tick.
    by_slot: Vec<u16>,
    want: Vec<bool>,
    /// Field indices to rebuild this tick (filled by `plan`).
    pending: Vec<u16>,
    serial_scratch: FlowScratch,
    last_global_rev: u64,
    pub builds_last_tick: u32,
    /// Wall-clock nanoseconds spent building in the last tick (not part of the state).
    pub build_ns_last_tick: u64,
    pub builds_total: u64,
    pub fields_in_use: u32,
    pub fields_denied: u32,
    /// Most goal rebuilds (new fields, moved players) per tick; see `plan`.
    pub max_builds_per_tick: usize,
    /// Goal rebuilds `plan` postponed this tick because the budget was spent.
    pub builds_deferred: u32,
}

impl FlowFields {
    pub fn new(max_fields: usize, max_players: usize) -> Self {
        let max_fields = max_fields.min(NO_FIELD as usize - 1);
        Self {
            enabled: true,
            fields: (0..max_fields).map(|_| Mutex::new(FlowField::new())).collect(),
            by_slot: vec![NO_FIELD; max_players],
            want: vec![false; max_players],
            pending: Vec::with_capacity(max_fields),
            serial_scratch: FlowScratch::default(),
            last_global_rev: u64::MAX,
            builds_last_tick: 0,
            build_ns_last_tick: 0,
            builds_total: 0,
            fields_in_use: 0,
            fields_denied: 0,
            max_builds_per_tick: usize::MAX,
            builds_deferred: 0,
        }
    }

    #[inline]
    fn field_mut(&mut self, i: usize) -> &mut FlowField {
        self.fields[i].get_mut().expect("flow field lock")
    }

    /// Marks that player slot `p` is the target of some chasing zombie this tick.
    #[inline]
    pub fn request(&mut self, p: usize) {
        if p < self.want.len() {
            self.want[p] = true;
        }
    }

    /// Assigns fields to requested players and lists the ones that must be rebuilt (main thread,
    /// no allocation). The builds themselves are `build_serial` or `build_slice`.
    pub fn plan(&mut self, players: &PlayerSoA, chunks: &ChunkStore, tick: u64) {
        self.builds_last_tick = 0;
        self.builds_deferred = 0;
        self.build_ns_last_tick = 0;
        self.fields_denied = 0;
        self.pending.clear();
        let np = players.n.min(self.by_slot.len());
        self.by_slot[..np].fill(NO_FIELD);
        if !self.enabled {
            self.want[..np].fill(false);
            for i in 0..self.fields.len() {
                self.field_mut(i).in_use = false;
            }
            self.fields_in_use = 0;
            return;
        }
        let global_rev = chunks.structural_revision();
        let walls_changed = global_rev != self.last_global_rev;
        self.last_global_rev = global_rev;
        // Release fields whose player no longer wants one (or left).
        for i in 0..self.fields.len() {
            let (in_use, pid) = {
                let f = self.field_mut(i);
                (f.in_use, f.player_id)
            };
            if !in_use {
                continue;
            }
            match players.slot_of(pid) {
                Some(p) if p < np && self.want[p] && players.flags[p] & PFLAG_ALIVE != 0 => {
                    self.by_slot[p] = i as u16;
                }
                _ => self.field_mut(i).in_use = false,
            }
        }
        // New fields take the lowest free index; assigned fields only become busy, so one cursor
        // walking forward finds each next free field (O(players + fields), not their product).
        let mut free_cursor = 0usize;
        // Goal rebuilds (new fields, moved players) are capped per tick so a crowd of moving
        // players cannot stall a tick; the rest keep their last field (or steer straight) and are
        // served first next time, because the scan starts `budget` slots further on each tick.
        // Rebuilds for changed walls are never deferred: a resumed server rebuilds every field from
        // the current walls, and a deferred one would make it differ from the original.
        let budget = self.max_builds_per_tick.max(1);
        let mut budget_left = budget;
        let offset = if np == 0 { 0 } else { (tick as usize).wrapping_mul(budget) % np };
        for k in 0..np {
            let p = if offset + k >= np { offset + k - np } else { offset + k };
            if !self.want[p] || players.flags[p] & PFLAG_ALIVE == 0 {
                continue;
            }
            let pid = players.id[p];
            let mut fi = self.by_slot[p] as usize;
            let fresh = self.by_slot[p] == NO_FIELD;
            if fresh {
                while free_cursor < self.fields.len() && self.field_mut(free_cursor).in_use {
                    free_cursor += 1;
                }
                if free_cursor == self.fields.len() {
                    self.fields_denied += 1;
                    continue;
                }
                if budget_left == 0 {
                    self.builds_deferred += 1;
                    continue;
                }
                fi = free_cursor;
            }
            self.by_slot[p] = fi as u16;
            let gtx = players.x[p].floor() as i32;
            let gty = players.y[p].floor() as i32;
            let z = players.z[p];
            let f = self.fields[fi].get_mut().expect("flow field lock");
            let mut regoal = fresh || f.z != z || (f.goal_tx - gtx).abs().max((f.goal_ty - gty).abs()) >= FLOW_GOAL_SLACK;
            if regoal && budget_left == 0 {
                regoal = false;
                self.builds_deferred += 1;
            }
            let rebuild = regoal || (walls_changed && window_revision(chunks, f.x0, f.y0) != f.window_rev);
            if fresh {
                f.in_use = true;
                f.player_id = pid;
            }
            if regoal {
                budget_left -= 1;
                f.goal_tx = gtx;
                f.goal_ty = gty;
                f.z = z;
                f.x0 = gtx - FLOW_HALF;
                f.y0 = gty - FLOW_HALF;
            }
            if rebuild {
                self.pending.push(fi as u16);
            }
        }
        self.want[..np].fill(false);
        self.fields_in_use = self.fields.iter_mut().filter_map(|m| m.get_mut().ok()).filter(|f| f.in_use).count() as u32;
        self.builds_last_tick = self.pending.len() as u32;
        self.builds_total += self.pending.len() as u64;
    }

    #[inline]
    pub fn pending_len(&self) -> usize {
        self.pending.len()
    }

    /// Builds every pending field on this thread.
    pub fn build_serial(&mut self, chunks: &ChunkStore, world: &HordeWorld) {
        let t0 = std::time::Instant::now();
        let mut scratch = core::mem::take(&mut self.serial_scratch);
        for k in 0..self.pending.len() {
            let fi = self.pending[k] as usize;
            let f = self.fields[fi].get_mut().expect("flow field lock");
            build_field(f, &mut scratch, chunks, world);
        }
        self.serial_scratch = scratch;
        self.build_ns_last_tick = t0.elapsed().as_nanos() as u64;
    }

    /// Builds pending fields `[from, to)` (one worker's share; fields are disjoint, so the locks
    /// never contend).
    pub fn build_slice(&self, from: usize, to: usize, scratch: &mut FlowScratch, chunks: &ChunkStore, world: &HordeWorld) {
        for k in from..to.min(self.pending.len()) {
            let fi = self.pending[k] as usize;
            let mut f = self.fields[fi].lock().expect("flow field lock");
            build_field(&mut f, scratch, chunks, world);
        }
    }

    /// Field direction for a zombie at `(x, y, z)` heading for player slot `p`: toward the next
    /// tile on a shortest path. `None` when there is no usable field (none, trivial, other
    /// storey, outside the window, unreachable) or the zombie is on the goal tile.
    pub fn steer(&self, p: usize, x: f32, y: f32, z: i8) -> Option<(f32, f32)> {
        let fi = *self.by_slot.get(p)?;
        if fi == NO_FIELD {
            return None;
        }
        let f = self.fields.get(fi as usize)?.lock().ok()?;
        if f.trivial || f.z != z {
            return None;
        }
        let tx = x.floor() as i32;
        let ty = y.floor() as i32;
        let d = f.dir[f.local(tx, ty)?];
        if d == NO_DIR {
            return None; // goal tile, or not reachable from here
        }
        let (dx, dy) = DIRS8[d as usize];
        let gx = (tx + dx) as f32 + 0.5 - x;
        let gy = (ty + dy) as f32 + 0.5 - y;
        let l = (gx * gx + gy * gy).sqrt();
        if l < 1e-4 { None } else { Some((gx / l, gy / l)) }
    }

    /// For tests and tools: `(field cost at tile, field is trivial)` for player slot `p`.
    pub fn probe(&self, p: usize, tx: i32, ty: i32) -> Option<(u16, bool)> {
        let fi = *self.by_slot.get(p)?;
        if fi == NO_FIELD {
            return None;
        }
        let f = self.fields.get(fi as usize)?.lock().ok()?;
        Some((f.cost_at(tx, ty), f.trivial))
    }

    /// Appends the routing history a resumed server needs (which player each field follows and
    /// the goal it was built for). Field contents are rebuilt from the walls on load.
    pub fn encode_state(&self, out: &mut Vec<u8>) {
        out.push(self.enabled as u8);
        out.extend_from_slice(&(self.fields.len() as u32).to_le_bytes());
        for m in &self.fields {
            let f = m.lock().expect("flow field lock");
            out.push(f.in_use as u8);
            out.extend_from_slice(&f.player_id.to_le_bytes());
            out.extend_from_slice(&f.goal_tx.to_le_bytes());
            out.extend_from_slice(&f.goal_ty.to_le_bytes());
            out.push(f.z as u8);
        }
    }

    /// Reads `encode_state` output and rebuilds every in-use field from `chunks`.
    /// Returns the number of bytes consumed.
    pub fn decode_state(&mut self, bytes: &[u8], chunks: &ChunkStore, world: &HordeWorld) -> Result<usize, String> {
        if bytes.len() < 5 {
            return Err("truncated flow-field section".into());
        }
        self.enabled = bytes[0] != 0;
        let n = u32::from_le_bytes([bytes[1], bytes[2], bytes[3], bytes[4]]) as usize;
        if n != self.fields.len() {
            return Err(format!("snapshot has {n} flow fields, this server is configured for {}", self.fields.len()));
        }
        if bytes.len() < 5 + n * 14 {
            return Err("truncated flow-field section".into());
        }
        let rd = |at: usize| u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]]);
        let mut p = 5usize;
        let mut scratch = core::mem::take(&mut self.serial_scratch);
        for i in 0..n {
            let (in_use, pid, gx, gy, z) = (bytes[p] != 0, rd(p + 1), rd(p + 5) as i32, rd(p + 9) as i32, bytes[p + 13] as i8);
            p += 14;
            let f = self.field_mut(i);
            f.in_use = in_use;
            f.player_id = pid;
            f.goal_tx = gx;
            f.goal_ty = gy;
            f.z = z;
            f.x0 = gx - FLOW_HALF;
            f.y0 = gy - FLOW_HALF;
            if in_use {
                build_field(f, &mut scratch, chunks, world);
            }
        }
        self.serial_scratch = scratch;
        self.last_global_rev = chunks.structural_revision();
        Ok(p)
    }
}

fn heap_push(heap: &mut Vec<(u32, u32)>, item: (u32, u32)) {
    heap.push(item);
    let mut i = heap.len() - 1;
    while i > 0 {
        let p = (i - 1) / 2;
        if heap[p] <= heap[i] {
            break;
        }
        heap.swap(p, i);
        i = p;
    }
}

fn heap_pop(heap: &mut Vec<(u32, u32)>) -> Option<(u32, u32)> {
    let top = *heap.first()?;
    let last = heap.pop()?;
    if !heap.is_empty() {
        heap[0] = last;
        let mut i = 0;
        loop {
            let (l, r) = (2 * i + 1, 2 * i + 2);
            let mut m = i;
            if l < heap.len() && heap[l] < heap[m] {
                m = l;
            }
            if r < heap.len() && heap[r] < heap[m] {
                m = r;
            }
            if m == i {
                break;
            }
            heap.swap(m, i);
            i = m;
        }
    }
    Some(top)
}

#[cfg(test)]
mod tests {
    use super::*;
    use knox_world::chunk::{TILE_FLOOR, TILE_WALL_N};

    const N: usize = 40;
    const BUDGET: usize = 4;

    fn setup(budget: usize) -> (FlowFields, PlayerSoA, ChunkStore, HordeWorld) {
        let mut ff = FlowFields::new(64, N);
        ff.max_builds_per_tick = budget;
        let mut players = PlayerSoA::new(N);
        for i in 0..N {
            players.upsert(i as u32 + 1, 40.5 + 200.0 * i as f32, 40.5, 0).unwrap();
        }
        (ff, players, ChunkStore::new(true), HordeWorld::open(1024))
    }

    fn tick(ff: &mut FlowFields, players: &PlayerSoA, chunks: &ChunkStore, world: &HordeWorld, t: u64) {
        for p in 0..N {
            ff.request(p);
        }
        ff.plan(players, chunks, t);
        ff.build_serial(chunks, world);
    }

    fn goal_of(ff: &mut FlowFields, p: usize) -> Option<(i32, i32)> {
        let fi = ff.by_slot[p];
        if fi == NO_FIELD {
            return None;
        }
        let f = ff.field_mut(fi as usize);
        Some((f.goal_tx, f.goal_ty))
    }

    #[test]
    fn goal_rebuilds_are_capped_per_tick_served_in_rotation_and_wall_rebuilds_are_never_deferred() {
        // 1. Forty new fields with a budget of four: never more than four builds in a tick, and
        //    every player has a field after ten ticks.
        let (mut ff, mut players, mut chunks, world) = setup(BUDGET);
        for t in 0..10u64 {
            tick(&mut ff, &players, &chunks, &world, t);
            assert!(ff.builds_last_tick as usize <= BUDGET, "tick {t}: {} builds", ff.builds_last_tick);
            if t == 0 {
                assert_eq!(ff.builds_deferred as usize, N - BUDGET);
            }
        }
        assert_eq!(ff.fields_in_use as usize, N, "all {N} players served after {} ticks", N / BUDGET);
        assert_eq!(ff.fields_denied, 0);

        // 2. Every player moves four tiles every tick, so every field always wants a rebuild.
        //    Rotation still reaches each of them within N / BUDGET ticks.
        let mut last_served = [0u64; N];
        let mut t = 10u64;
        for _ in 0..30 {
            for p in 0..N {
                let (x, y) = (players.x[p], players.y[p] + 4.0);
                players.upsert(p as u32 + 1, x, y, 0).unwrap();
            }
            tick(&mut ff, &players, &chunks, &world, t);
            assert!(ff.builds_last_tick as usize <= BUDGET);
            for (p, served) in last_served.iter_mut().enumerate() {
                let goal = goal_of(&mut ff, p).expect("player keeps its field while deferred");
                if goal == (players.x[p].floor() as i32, players.y[p].floor() as i32) {
                    *served = t;
                }
            }
            t += 1;
        }
        for (p, &s) in last_served.iter().enumerate() {
            assert!(t - 1 - s < (N / BUDGET) as u64, "player {p} last rebuilt at tick {s} (now {})", t - 1);
        }

        // 3. Everyone stops until every field has caught up. Then the budget is spent by moving
        //    players while a wall changes in player 0's window: that rebuild still happens.
        for _ in 0..N / BUDGET {
            tick(&mut ff, &players, &chunks, &world, t);
            t += 1;
        }
        assert_eq!(ff.builds_last_tick, 0, "all fields up to date");
        for p in 1..N {
            let (x, y) = (players.x[p], players.y[p] + 4.0);
            players.upsert(p as u32 + 1, x, y, 0).unwrap();
        }
        let (gx, gy) = goal_of(&mut ff, 0).unwrap();
        chunks.set_tile_flags(gx, gy - 3, 0, TILE_FLOOR | TILE_WALL_N);
        // Pick a tick whose scan starts at slot 20, so player 0 comes after the budget is spent.
        while (t as usize * BUDGET) % N != 20 {
            t += 1;
        }
        tick(&mut ff, &players, &chunks, &world, t);
        assert_eq!(ff.builds_last_tick as usize, BUDGET + 1, "four goal rebuilds plus the wall rebuild");
        assert!(ff.builds_deferred > 0);

        // Control: with no budget the first tick builds all forty, so the cap check above can fail.
        let (mut ff, players, chunks, world) = setup(usize::MAX);
        tick(&mut ff, &players, &chunks, &world, 0);
        assert_eq!(ff.builds_last_tick as usize, N);
        assert_eq!(ff.builds_deferred, 0);
    }
}
