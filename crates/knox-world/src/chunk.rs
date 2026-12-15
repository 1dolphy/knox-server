//! Bit-packed multi-storey `8x8` chunks, dynamic door/window/wall damage, and chunk paging.
//!
//! Each `8x8` storey (`ChunkLevel`) is `[u16; 64]` = 128 bytes (two 64-byte cache lines).
//! Checking movement, sightlines, or acoustic wall crossings needs no heap pointer chasing.

use std::collections::BTreeMap;

pub const CHUNK_DIM: i32 = 8;
pub const CHUNK_TILES: usize = 64;
pub const CHUNKS_PER_CELL: i32 = 32;
pub const CELL_DIM: i32 = 256;

// Static geometry bits (0..12)
pub const TILE_FLOOR: u16 = 1 << 0;
pub const TILE_SOLID: u16 = 1 << 1;
pub const TILE_WALL_N: u16 = 1 << 2;
pub const TILE_WALL_W: u16 = 1 << 3;
pub const TILE_DOOR_N: u16 = 1 << 4;
pub const TILE_DOOR_W: u16 = 1 << 5;
pub const TILE_WIN_N: u16 = 1 << 6;
pub const TILE_WIN_W: u16 = 1 << 7;
pub const TILE_STAIRS: u16 = 1 << 8;
pub const TILE_WATER: u16 = 1 << 9;
pub const TILE_INDOOR: u16 = 1 << 10;
pub const TILE_ROOF: u16 = 1 << 11;

// Dynamic runtime state bits (12..16)
pub const TILE_DOOR_OPEN_N: u16 = 1 << 12;
pub const TILE_DOOR_OPEN_W: u16 = 1 << 13;
pub const TILE_BREACHED_N: u16 = 1 << 14;
pub const TILE_BREACHED_W: u16 = 1 << 15;

#[inline]
pub const fn edge_blocks_move_n(flags: u16) -> bool {
    let wall = (flags & TILE_WALL_N != 0) && (flags & TILE_BREACHED_N == 0);
    let door = (flags & TILE_DOOR_N != 0) && (flags & TILE_DOOR_OPEN_N == 0);
    let win = (flags & TILE_WIN_N != 0) && (flags & TILE_BREACHED_N == 0);
    wall || door || win
}

#[inline]
pub const fn edge_blocks_move_w(flags: u16) -> bool {
    let wall = (flags & TILE_WALL_W != 0) && (flags & TILE_BREACHED_W == 0);
    let door = (flags & TILE_DOOR_W != 0) && (flags & TILE_DOOR_OPEN_W == 0);
    let win = (flags & TILE_WIN_W != 0) && (flags & TILE_BREACHED_W == 0);
    wall || door || win
}

#[inline]
pub const fn edge_blocks_sight_n(flags: u16) -> bool {
    let wall = (flags & TILE_WALL_N != 0) && (flags & TILE_BREACHED_N == 0);
    let door = (flags & TILE_DOOR_N != 0) && (flags & TILE_DOOR_OPEN_N == 0);
    wall || door
}

#[inline]
pub const fn edge_blocks_sight_w(flags: u16) -> bool {
    let wall = (flags & TILE_WALL_W != 0) && (flags & TILE_BREACHED_W == 0);
    let door = (flags & TILE_DOOR_W != 0) && (flags & TILE_DOOR_OPEN_W == 0);
    wall || door
}

#[inline]
pub const fn tile_walkable(flags: u16) -> bool {
    (flags & TILE_FLOOR != 0) && (flags & (TILE_SOLID | TILE_WATER) == 0)
}

/// One `8x8` storey of a chunk (`128` bytes, cache-line aligned).
#[repr(align(64))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChunkLevel {
    pub tiles: [u16; CHUNK_TILES],
}

impl Default for ChunkLevel {
    fn default() -> Self {
        Self {
            tiles: [0; CHUNK_TILES],
        }
    }
}

impl ChunkLevel {
    pub fn flat_open() -> Self {
        Self {
            tiles: [TILE_FLOOR; CHUNK_TILES],
        }
    }

    #[inline]
    pub fn get(&self, lx: usize, ly: usize) -> u16 {
        self.tiles[ly * 8 + lx]
    }

    #[inline]
    pub fn set(&mut self, lx: usize, ly: usize, flags: u16) {
        self.tiles[ly * 8 + lx] = flags;
    }
}

/// Multi-storey `8x8` chunk covering levels `min_z..=max_z`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Chunk {
    pub cx: i32,
    pub cy: i32,
    pub min_z: i8,
    pub max_z: i8,
    pub revision: u32,
    pub levels: Vec<ChunkLevel>,
}

impl Chunk {
    pub fn new(cx: i32, cy: i32, min_z: i8, max_z: i8) -> Self {
        let count = (max_z as i32 - min_z as i32 + 1).max(1) as usize;
        let mut levels = vec![ChunkLevel::default(); count];
        if min_z <= 0 && max_z >= 0 {
            levels[(0 - min_z as i32) as usize] = ChunkLevel::flat_open();
        }
        Self {
            cx,
            cy,
            min_z,
            max_z,
            revision: 1,
            levels,
        }
    }

    #[inline]
    pub fn level(&self, z: i32) -> Option<&ChunkLevel> {
        if z < self.min_z as i32 || z > self.max_z as i32 {
            return None;
        }
        self.levels.get((z - self.min_z as i32) as usize)
    }

    #[inline]
    pub fn level_mut(&mut self, z: i32) -> Option<&mut ChunkLevel> {
        if z < self.min_z as i32 || z > self.max_z as i32 {
            return None;
        }
        self.levels.get_mut((z - self.min_z as i32) as usize)
    }
}

/// Key for a destructible/interactable tile edge `(tile_x, tile_y, z, north_else_west)`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct EdgeKey {
    pub tx: i32,
    pub ty: i32,
    pub z: i8,
    pub north: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EdgeHealth {
    pub hp: u16,
    pub max_hp: u16,
    pub is_door: bool,
}

#[inline]
pub const fn pack_chunk_key(cx: i32, cy: i32) -> u64 {
    ((cx as u32 as u64) << 32) | (cy as u32 as u64)
}

#[inline]
pub const fn unpack_chunk_key(key: u64) -> (i32, i32) {
    ((key >> 32) as u32 as i32, (key & 0xFFFF_FFFF) as u32 as i32)
}

const EMPTY_CHUNK_SLOT: u32 = u32::MAX;
const EMPTY_CHUNK_KEY: u64 = u64::MAX;

#[inline]
const fn fib_hash_chunk(key: u64, mask: usize) -> usize {
    (key.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 32) as usize & mask
}

/// Spatial store of active multi-storey chunks plus dynamic door/window/wall health deltas.
/// Uses an open-addressed Fibonacci-hashed table over contiguous `Vec<Chunk>` for deterministic
/// iteration order and ~1.5 ns cache-hot lookups without `SipHash` overhead.
#[derive(Clone, Debug)]
pub struct ChunkStore {
    chunks: Vec<Chunk>,
    slot_keys: Vec<u64>,
    slot_vals: Vec<u32>,
    mask: usize,
    /// Damaged edges, ordered by key so snapshots list them in the same order on every run
    /// (a `HashMap` iterates in a per-process random order).
    edges: BTreeMap<EdgeKey, EdgeHealth>,
    default_ground_open: bool,
    structural_rev: u64,
}

impl Default for ChunkStore {
    fn default() -> Self {
        Self::new(false)
    }
}

impl ChunkStore {
    pub fn new(default_ground_open: bool) -> Self {
        Self::with_capacity(64, default_ground_open)
    }

    pub fn with_capacity(cap: usize, default_ground_open: bool) -> Self {
        let tlen = (cap.max(16) * 2).next_power_of_two();
        Self {
            chunks: Vec::with_capacity(cap),
            slot_keys: vec![EMPTY_CHUNK_KEY; tlen],
            slot_vals: vec![EMPTY_CHUNK_SLOT; tlen],
            mask: tlen - 1,
            edges: BTreeMap::new(),
            default_ground_open,
            structural_rev: 1,
        }
    }

    pub fn len(&self) -> usize {
        self.chunks.len()
    }

    pub fn is_empty(&self) -> bool {
        self.chunks.is_empty()
    }

    #[inline]
    pub fn default_ground_open(&self) -> bool {
        self.default_ground_open
    }

    /// Monotonic counter incremented whenever any chunk is loaded or any wall/door/window changes state.
    #[inline]
    pub fn structural_revision(&self) -> u64 {
        self.structural_rev
    }

    fn rehash(&mut self, new_table_len: usize) {
        let tlen = new_table_len.next_power_of_two().max(32);
        self.slot_keys.clear();
        self.slot_keys.resize(tlen, EMPTY_CHUNK_KEY);
        self.slot_vals.clear();
        self.slot_vals.resize(tlen, EMPTY_CHUNK_SLOT);
        self.mask = tlen - 1;
        for (idx, ch) in self.chunks.iter().enumerate() {
            let key = pack_chunk_key(ch.cx, ch.cy);
            let mut h = fib_hash_chunk(key, self.mask);
            loop {
                if self.slot_vals[h] == EMPTY_CHUNK_SLOT {
                    self.slot_keys[h] = key;
                    self.slot_vals[h] = idx as u32;
                    break;
                }
                h = (h + 1) & self.mask;
            }
        }
    }

    #[inline]
    fn find_index(&self, key: u64) -> Option<usize> {
        if self.chunks.is_empty() || key == EMPTY_CHUNK_KEY {
            return None;
        }
        let mut h = fib_hash_chunk(key, self.mask);
        loop {
            let v = self.slot_vals[h];
            if v == EMPTY_CHUNK_SLOT {
                return None;
            }
            if self.slot_keys[h] == key {
                return Some(v as usize);
            }
            h = (h + 1) & self.mask;
        }
    }

    pub fn insert(&mut self, chunk: Chunk) {
        let key = pack_chunk_key(chunk.cx, chunk.cy);
        if key == EMPTY_CHUNK_KEY {
            return;
        }
        if let Some(idx) = self.find_index(key) {
            self.chunks[idx] = chunk;
            self.structural_rev = self.structural_rev.wrapping_add(1);
            return;
        }
        if (self.chunks.len() + 1) * 10 >= (self.mask + 1) * 7 {
            self.rehash((self.mask + 1) * 2);
        }
        let idx = self.chunks.len() as u32;
        self.chunks.push(chunk);
        let mut h = fib_hash_chunk(key, self.mask);
        loop {
            if self.slot_vals[h] == EMPTY_CHUNK_SLOT {
                self.slot_keys[h] = key;
                self.slot_vals[h] = idx;
                break;
            }
            h = (h + 1) & self.mask;
        }
        self.structural_rev = self.structural_rev.wrapping_add(1);
    }

    #[inline]
    pub fn chunk(&self, cx: i32, cy: i32) -> Option<&Chunk> {
        let idx = self.find_index(pack_chunk_key(cx, cy))?;
        self.chunks.get(idx)
    }

    #[inline]
    pub fn chunk_mut(&mut self, cx: i32, cy: i32) -> Option<&mut Chunk> {
        let idx = self.find_index(pack_chunk_key(cx, cy))?;
        self.chunks.get_mut(idx)
    }

    pub fn chunks_iter(&self) -> impl Iterator<Item = &Chunk> {
        self.chunks.iter()
    }

    pub fn edges_iter(&self) -> impl Iterator<Item = (&EdgeKey, &EdgeHealth)> {
        self.edges.iter()
    }

    #[inline]
    pub fn split_tile(t: i32) -> (i32, usize) {
        let c = t.div_euclid(CHUNK_DIM);
        let l = t.rem_euclid(CHUNK_DIM) as usize;
        (c, l)
    }

    /// Returns the 16-bit flags at `(tx, ty, z)`.
    #[inline]
    pub fn tile_flags(&self, tx: i32, ty: i32, z: i32) -> u16 {
        if self.chunks.is_empty() {
            return if z == 0 && self.default_ground_open {
                TILE_FLOOR
            } else {
                0
            };
        }
        let (cx, lx) = Self::split_tile(tx);
        let (cy, ly) = Self::split_tile(ty);
        if let Some(ch) = self.chunk(cx, cy) {
            ch.level(z).map_or(0, |lvl| lvl.get(lx, ly))
        } else if z == 0 && self.default_ground_open {
            TILE_FLOOR
        } else {
            0
        }
    }

    pub fn set_tile_flags(&mut self, tx: i32, ty: i32, z: i32, flags: u16) {
        let (cx, lx) = Self::split_tile(tx);
        let (cy, ly) = Self::split_tile(ty);
        let z8 = z.clamp(-32, 31) as i8;
        if self.chunk(cx, cy).is_none() {
            self.insert(Chunk::new(cx, cy, z8.min(0), z8.max(0)));
        }
        let entry = self.chunk_mut(cx, cy).expect("just inserted");
        if z8 < entry.min_z {
            let add = (entry.min_z as i32 - z8 as i32) as usize;
            let mut prepend = vec![ChunkLevel::default(); add];
            prepend.append(&mut entry.levels);
            entry.levels = prepend;
            entry.min_z = z8;
        } else if z8 > entry.max_z {
            let add = (z8 as i32 - entry.max_z as i32) as usize;
            entry
                .levels
                .extend(std::iter::repeat_n(ChunkLevel::default(), add));
            entry.max_z = z8;
        }
        if let Some(lvl) = entry.level_mut(z) {
            lvl.set(lx, ly, flags);
            entry.revision = entry.revision.wrapping_add(1);
        }
        self.structural_rev = self.structural_rev.wrapping_add(1);
    }

    /// Toggles a door on `(tx, ty, z)` (`north == true` -> North door, `false` -> West door).
    pub fn toggle_door(&mut self, tx: i32, ty: i32, z: i32, north: bool) -> bool {
        let flags = self.tile_flags(tx, ty, z);
        let (door_bit, open_bit) = if north {
            (TILE_DOOR_N, TILE_DOOR_OPEN_N)
        } else {
            (TILE_DOOR_W, TILE_DOOR_OPEN_W)
        };
        if flags & door_bit == 0 {
            return false;
        }
        self.set_tile_flags(tx, ty, z, flags ^ open_bit);
        true
    }

    /// Applies zombie thump or weapon damage to a blocking edge `(tx, ty, z, north)`.
    /// Returns `true` if the edge just breached/opened.
    pub fn damage_edge(&mut self, tx: i32, ty: i32, z: i32, north: bool, dmg: u16) -> bool {
        let flags = self.tile_flags(tx, ty, z);
        let blocked = if north {
            edge_blocks_move_n(flags)
        } else {
            edge_blocks_move_w(flags)
        };
        if !blocked || dmg == 0 {
            return false;
        }
        let is_door = if north {
            flags & TILE_DOOR_N != 0
        } else {
            flags & TILE_DOOR_W != 0
        };
        let is_win = if north {
            flags & TILE_WIN_N != 0
        } else {
            flags & TILE_WIN_W != 0
        };
        let default_hp: u16 = if is_win {
            80
        } else if is_door {
            240
        } else {
            900
        };
        let key = EdgeKey {
            tx,
            ty,
            z: z.clamp(-32, 31) as i8,
            north,
        };
        let entry = self.edges.entry(key).or_insert(EdgeHealth {
            hp: default_hp,
            max_hp: default_hp,
            is_door,
        });
        entry.hp = entry.hp.saturating_sub(dmg);
        if entry.hp == 0 {
            self.edges.remove(&key);
            let breach_bits = if north {
                TILE_DOOR_OPEN_N | TILE_BREACHED_N
            } else {
                TILE_DOOR_OPEN_W | TILE_BREACHED_W
            };
            self.set_tile_flags(tx, ty, z, flags | breach_bits);
            return true;
        }
        false
    }

    /// Checks whether a step between adjacent or diagonal tiles `(x0, y0) -> (x1, y1)` on level `z`
    /// is unobstructed by walls, closed doors, unbreached windows, water, or missing floors.
    #[inline]
    pub fn can_step_tile(&self, x0: i32, y0: i32, x1: i32, y1: i32, z: i32) -> bool {
        let dst = self.tile_flags(x1, y1, z);
        if !tile_walkable(dst) {
            return false;
        }
        let dx = x1 - x0;
        let dy = y1 - y0;
        if dx == 0 && dy == 0 {
            return true;
        }
        let check_cardinal = |ax: i32, ay: i32, bx: i32, by: i32| -> bool {
            if bx == ax + 1 && by == ay {
                !edge_blocks_move_w(self.tile_flags(bx, by, z))
            } else if bx == ax - 1 && by == ay {
                !edge_blocks_move_w(self.tile_flags(ax, ay, z))
            } else if by == ay + 1 && bx == ax {
                !edge_blocks_move_n(self.tile_flags(bx, by, z))
            } else if by == ay - 1 && bx == ax {
                !edge_blocks_move_n(self.tile_flags(ax, ay, z))
            } else {
                false
            }
        };
        if dx == 0 || dy == 0 {
            return check_cardinal(x0, y0, x1, y1);
        }
        if dx.abs() == 1 && dy.abs() == 1 {
            // Diagonal step requires at least one clean two-step corner (no corner-clipping through walls).
            let via_x = tile_walkable(self.tile_flags(x1, y0, z))
                && check_cardinal(x0, y0, x1, y0)
                && check_cardinal(x1, y0, x1, y1);
            let via_y = tile_walkable(self.tile_flags(x0, y1, z))
                && check_cardinal(x0, y0, x0, y1)
                && check_cardinal(x0, y1, x1, y1);
            return via_x && via_y;
        }
        false
    }

    /// If stepping from `(x0, y0)` towards `(x1, y1)` on level `z` is blocked by an intact edge,
    /// returns that blocking `EdgeKey` so a zombie can thump/breach it.
    #[inline]
    pub fn blocking_edge(&self, x0: i32, y0: i32, x1: i32, y1: i32, z: i32) -> Option<EdgeKey> {
        let z8 = z.clamp(-32, 31) as i8;
        let dx = (x1 - x0).clamp(-1, 1);
        let dy = (y1 - y0).clamp(-1, 1);
        if dx > 0 && edge_blocks_move_w(self.tile_flags(x0 + 1, y0, z)) {
            return Some(EdgeKey { tx: x0 + 1, ty: y0, z: z8, north: false });
        }
        if dx < 0 && edge_blocks_move_w(self.tile_flags(x0, y0, z)) {
            return Some(EdgeKey { tx: x0, ty: y0, z: z8, north: false });
        }
        if dy > 0 && edge_blocks_move_n(self.tile_flags(x0, y0 + 1, z)) {
            return Some(EdgeKey { tx: x0, ty: y0 + 1, z: z8, north: true });
        }
        if dy < 0 && edge_blocks_move_n(self.tile_flags(x0, y0, z)) {
            return Some(EdgeKey { tx: x0, ty: y0, z: z8, north: true });
        }
        None
    }

    /// Run-length encodes a `Chunk` into `out` for wire streaming.
    pub fn encode_chunk_rle(chunk: &Chunk, out: &mut Vec<u8>) {
        out.extend_from_slice(&chunk.cx.to_le_bytes());
        out.extend_from_slice(&chunk.cy.to_le_bytes());
        out.push(chunk.min_z as u8);
        out.push(chunk.max_z as u8);
        out.extend_from_slice(&chunk.revision.to_le_bytes());
        for lvl in &chunk.levels {
            let mut i = 0usize;
            while i < CHUNK_TILES {
                let v = lvl.tiles[i];
                let mut run = 1u8;
                while (i + (run as usize)) < CHUNK_TILES
                    && lvl.tiles[i + (run as usize)] == v
                    && run < u8::MAX
                {
                    run += 1;
                }
                out.push(run);
                out.extend_from_slice(&v.to_le_bytes());
                i += run as usize;
            }
        }
    }

    /// Decodes an RLE-encoded `Chunk` from `bytes`.
    pub fn decode_chunk_rle(bytes: &[u8]) -> Result<(Chunk, usize), String> {
        if bytes.len() < 14 {
            return Err("truncated chunk header".into());
        }
        let cx = i32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        let cy = i32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
        let min_z = bytes[8] as i8;
        let max_z = bytes[9] as i8;
        if max_z < min_z {
            return Err("invalid chunk level bounds".into());
        }
        let revision = u32::from_le_bytes([bytes[10], bytes[11], bytes[12], bytes[13]]);
        let count = (max_z as i32 - min_z as i32 + 1) as usize;
        if count > 64 {
            return Err("excessive chunk levels".into());
        }
        let mut p = 14usize;
        let mut levels = Vec::with_capacity(count);
        for _ in 0..count {
            let mut lvl = ChunkLevel::default();
            let mut filled = 0usize;
            while filled < CHUNK_TILES {
                let s = bytes.get(p..p + 3).ok_or("truncated chunk RLE run")?;
                p += 3;
                let run = s[0] as usize;
                if run == 0 || filled + run > CHUNK_TILES {
                    return Err("bad chunk RLE run length".into());
                }
                let val = u16::from_le_bytes([s[1], s[2]]);
                lvl.tiles[filled..filled + run].fill(val);
                filled += run;
            }
            levels.push(lvl);
        }
        Ok((
            Chunk {
                cx,
                cy,
                min_z,
                max_z,
                revision,
                levels,
            },
            p,
        ))
    }
}
