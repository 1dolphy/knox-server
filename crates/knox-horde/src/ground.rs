//! The ground a horde walks on: one byte per patch of 4 x 4 tiles, fine enough for a street.
//!
//! Low three bits: what the patch is. Next four bits: which neighbour to step to in order to
//! reach the nearest road by walking (or [`NO_DIR`]). The second is computed once, by
//! [`Ground::finish`], so that a horde anywhere can find the road network without searching.

/// Water. Never walked on.
pub const WATER: u8 = 0;
/// Off the map, or the map's border. Never walked on.
pub const VOID: u8 = 1;
pub const FOREST: u8 = 2;
pub const OPEN: u8 = 3;
/// Mostly indoors. A horde walks round it.
pub const BUILDING: u8 = 4;
/// An unpaved trail.
pub const TRACK: u8 = 5;
pub const ROAD: u8 = 6;
/// A road where it passes over water: the only way across.
pub const BRIDGE: u8 = 7;

/// "No neighbour": already on the road network, or it cannot be reached.
pub const NO_DIR: u8 = 8;

/// Road patches that must hang together to count as part of the road network.
pub const MIN_NETWORK: usize = 64;

/// The eight neighbours, clockwise from east (x grows east, y grows south).
pub const DIRS: [(i32, i32); 8] = [(1, 0), (1, 1), (0, 1), (-1, 1), (-1, 0), (-1, -1), (0, -1), (1, -1)];

#[inline]
pub fn walkable(class: u8) -> bool {
    class >= FOREST && class != BUILDING
}

#[inline]
pub fn roadlike(class: u8) -> bool {
    class >= TRACK
}

/// How fast a horde moves over a class of ground, relative to a road.
#[inline]
pub fn pace(class: u8) -> f32 {
    const PACE: [f32; 8] = [0.0, 0.0, 0.75, 0.9, 0.0, 0.95, 1.0, 1.0];
    PACE[(class & 7) as usize]
}

#[derive(Debug, Clone)]
pub struct Ground {
    /// World tile coordinates of the grid's corner.
    pub x0: i32,
    pub y0: i32,
    pub w: usize,
    pub h: usize,
    /// Tiles per patch side.
    pub cell: f32,
    inv_cell: f32,
    pub cells: Vec<u8>,
}

impl Ground {
    /// All open ground.
    pub fn new(x0: i32, y0: i32, w: usize, h: usize, cell: f32) -> Ground {
        Ground { x0, y0, w, h, cell, inv_cell: 1.0 / cell, cells: vec![OPEN | NO_DIR << 3; w * h] }
    }

    pub fn from_cells(x0: i32, y0: i32, w: usize, h: usize, cell: f32, cells: Vec<u8>) -> Result<Ground, String> {
        if cells.len() != w * h || cell.is_nan() || cell <= 0.0 {
            return Err(format!("{} bytes of ground for a {w} x {h} grid", cells.len()));
        }
        Ok(Ground { x0, y0, w, h, cell, inv_cell: 1.0 / cell, cells })
    }

    /// The patch holding a point, or `None` off the grid.
    #[inline]
    pub fn cell_of(&self, x: f32, y: f32) -> Option<usize> {
        let (fx, fy) = ((x - self.x0 as f32) * self.inv_cell, (y - self.y0 as f32) * self.inv_cell);
        if fx >= 0.0 && fy >= 0.0 && fx < self.w as f32 && fy < self.h as f32 { Some(fy as usize * self.w + fx as usize) } else { None }
    }

    #[inline]
    pub fn class(&self, idx: usize) -> u8 {
        self.cells[idx] & 7
    }

    /// The class at a point; [`VOID`] off the grid.
    #[inline]
    pub fn class_at(&self, x: f32, y: f32) -> u8 {
        self.cell_of(x, y).map_or(VOID, |i| self.cells[i] & 7)
    }

    #[inline]
    pub fn to_road(&self, idx: usize) -> u8 {
        self.cells[idx] >> 3 & 15
    }

    /// The middle of a patch, in world tiles.
    #[inline]
    pub fn centre(&self, idx: usize) -> (f32, f32) {
        let (cx, cy) = (idx % self.w, idx / self.w);
        (self.x0 as f32 + (cx as f32 + 0.5) * self.cell, self.y0 as f32 + (cy as f32 + 0.5) * self.cell)
    }

    pub fn set_class(&mut self, cx: usize, cy: usize, class: u8) {
        let i = cy * self.w + cx;
        self.cells[i] = self.cells[i] & !7 | class & 7;
    }

    /// Paints a rectangle of patches, clipped to the grid. For building maps by hand.
    pub fn paint(&mut self, cx0: usize, cy0: usize, cx1: usize, cy1: usize, class: u8) {
        for cy in cy0..cy1.min(self.h) {
            for cx in cx0..cx1.min(self.w) {
                self.set_class(cx, cy, class);
            }
        }
    }

    /// The neighbour of a patch in a direction, or `None` at the edge.
    #[inline]
    pub fn neighbour(&self, idx: usize, dir: usize) -> Option<usize> {
        let (cx, cy) = ((idx % self.w) as i32 + DIRS[dir].0, (idx / self.w) as i32 + DIRS[dir].1);
        if cx < 0 || cy < 0 || cx >= self.w as i32 || cy >= self.h as i32 { None } else { Some(cy as usize * self.w + cx as usize) }
    }

    /// Whether a walker in patch `a` may be in patch `b` one step later. `b` must be walkable
    /// and next to `a`; a diagonal step needs both patches it squeezes between to be walkable,
    /// so nothing slips through the corner where two blocked patches touch.
    #[inline]
    pub fn step_ok(&self, a: usize, b: usize) -> bool {
        if a == b {
            return true;
        }
        if !walkable(self.cells[b] & 7) {
            return false;
        }
        let (ax, ay, bx, by) = ((a % self.w) as i32, (a / self.w) as i32, (b % self.w) as i32, (b / self.w) as i32);
        let (dx, dy) = (bx - ax, by - ay);
        if dx.abs() > 1 || dy.abs() > 1 {
            return false;
        }
        if dx != 0 && dy != 0 {
            return walkable(self.cells[(ay * self.w as i32 + bx) as usize] & 7) && walkable(self.cells[(by * self.w as i32 + ax) as usize] & 7);
        }
        true
    }

    /// Makes the road network continuous for a walker: wherever two road patches touch only at
    /// a corner and neither patch beside that corner is a road, the first of those that can be
    /// walked on becomes a track. Returns how many patches were changed.
    pub fn connect_roads(&mut self) -> usize {
        let (w, h, mut changed) = (self.w, self.h, 0);
        for cy in 0..h.saturating_sub(1) {
            for cx in 0..w.saturating_sub(1) {
                let (a, b, c, d) = (cy * w + cx, cy * w + cx + 1, (cy + 1) * w + cx, (cy + 1) * w + cx + 1);
                for (p, q, s, t) in [(a, d, b, c), (b, c, a, d)] {
                    let class = |i: usize| self.cells[i] & 7;
                    if roadlike(class(p)) && roadlike(class(q)) && !roadlike(class(s)) && !roadlike(class(t)) {
                        let fix = [s, t].into_iter().find(|i| walkable(class(*i))).or([s, t].into_iter().find(|i| class(*i) == WATER)).or([s, t].into_iter().find(|i| class(*i) == BUILDING));
                        if let Some(fix) = fix {
                            let to = if class(fix) == WATER { BRIDGE } else { TRACK };
                            self.cells[fix] = self.cells[fix] & !7 | to;
                            changed += 1;
                        }
                    }
                }
            }
        }
        changed
    }

    /// Computes, for every walkable patch, the neighbour to step to on the shortest walk to the
    /// road network. Call after the classes are final. A stretch of road of fewer than
    /// [`MIN_NETWORK`] patches joined to nothing else (a driveway, a car park) is not a
    /// network: a horde looking for a road is led past it to a real one.
    pub fn finish(&mut self) {
        let n = self.w * self.h;
        let mut queue: Vec<u32> = Vec::new();
        let mut seen = vec![false; n];
        let mut visited = vec![false; n];
        let mut piece: Vec<u32> = Vec::new();
        for cell in self.cells.iter_mut().take(n) {
            *cell = *cell & 7 | NO_DIR << 3;
        }
        for start in 0..n {
            if visited[start] || !roadlike(self.cells[start] & 7) {
                continue;
            }
            piece.clear();
            piece.push(start as u32);
            visited[start] = true;
            let mut at = 0;
            while at < piece.len() {
                let i = piece[at] as usize;
                at += 1;
                for d in 0..8 {
                    let Some(j) = self.neighbour(i, d) else { continue };
                    if visited[j] || !roadlike(self.cells[j] & 7) {
                        continue;
                    }
                    if d % 2 == 1 {
                        let beside = |k: usize| self.neighbour(i, k).is_some_and(|c| roadlike(self.cells[c] & 7));
                        if !beside((d + 7) % 8) || !beside((d + 1) % 8) {
                            continue;
                        }
                    }
                    visited[j] = true;
                    piece.push(j as u32);
                }
            }
            if piece.len() >= MIN_NETWORK {
                for i in &piece {
                    seen[*i as usize] = true;
                }
                queue.extend(&piece);
            }
        }
        drop(visited);
        // breadth-first, straight neighbours before diagonal ones so paths prefer straight steps
        const ORDER: [usize; 8] = [0, 2, 4, 6, 1, 3, 5, 7];
        let mut head = 0;
        while head < queue.len() {
            let i = queue[head] as usize;
            head += 1;
            for d in ORDER {
                let Some(j) = self.neighbour(i, d) else { continue };
                if seen[j] || !walkable(self.cells[j] & 7) || !self.step_ok(j, i) {
                    continue;
                }
                seen[j] = true;
                // from j, walk back towards i: the opposite direction
                self.cells[j] = self.cells[j] & 7 | (((d + 4) % 8) as u8) << 3;
                queue.push(j as u32);
            }
        }
    }

    /// Fraction of patches of each class.
    pub fn census(&self) -> [f64; 8] {
        let mut c = [0u64; 8];
        for b in &self.cells {
            c[(b & 7) as usize] += 1;
        }
        c.map(|v| v as f64 / self.cells.len().max(1) as f64)
    }

    /// The nearest patch to a point that satisfies `ok`, searching outwards in square rings up
    /// to `rings` patches away. Deterministic: rings in order, each ring row by row.
    pub fn nearest(&self, x: f32, y: f32, rings: i32, ok: impl Fn(usize) -> bool) -> Option<usize> {
        self.nearest_from(x, y, 0, rings, ok)
    }

    /// [`Ground::nearest`], starting at ring `first`: for a caller who knows nothing nearer
    /// can do.
    pub fn nearest_from(&self, x: f32, y: f32, first: i32, rings: i32, ok: impl Fn(usize) -> bool) -> Option<usize> {
        let cx = (((x - self.x0 as f32) * self.inv_cell).floor() as i32).clamp(0, self.w as i32 - 1);
        let cy = (((y - self.y0 as f32) * self.inv_cell).floor() as i32).clamp(0, self.h as i32 - 1);
        for r in first.max(0)..=rings {
            for dy in -r..=r {
                let step = if dy.abs() == r { 1 } else { (2 * r).max(1) };
                let mut dx = -r;
                while dx <= r {
                    let (px, py) = (cx + dx, cy + dy);
                    if px >= 0 && py >= 0 && px < self.w as i32 && py < self.h as i32 {
                        let i = py as usize * self.w + px as usize;
                        if ok(i) {
                            return Some(i);
                        }
                    }
                    dx += step;
                }
            }
        }
        None
    }
}
