//! Everything about the map that does not change while the simulation runs: the ground, the
//! road network and the way along it to each point of interest, how densely each district was
//! inhabited, and where roads enter the map. Built once, shared by every simulation on that map.

use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::path::Path;

use crate::ground::{self, Ground, DIRS, NO_DIR};
use crate::terrain::Terrain;

/// "No point of interest".
pub const NO_POI: u8 = 255;
/// A horde within this many tiles of a point of interest's anchor has arrived.
pub const ARRIVE: f32 = 24.0;
/// In a route: this road patch is at the destination.
pub const GOAL: u8 = 8;
/// In a route: the destination cannot be reached from this road patch.
pub const UNREACHABLE: u8 = 15;

/// A place that draws hordes and holds them for a while.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Poi {
    /// Anchor, on a road where there is one.
    pub x: f32,
    pub y: f32,
    /// Pull, relative to other places. Zero means "not in use".
    pub weight: f32,
    /// Hordes that belong here stay within this many tiles.
    pub radius: f32,
    /// What kind of place: see [`crate::bake`] for the meaning on the real map.
    pub kind: u8,
}

/// How inhabited each district is, in blocks of `cell` tiles, and what kind of district.
#[derive(Debug, Clone)]
pub struct Density {
    pub bw: usize,
    pub bh: usize,
    pub cell: f32,
    /// Share of the population a block should hold, 0..=255, relative.
    pub weight: Vec<u8>,
    /// District kind, see `KIND_*`.
    pub kind: Vec<u8>,
}

pub const KIND_WILD: u8 = 0;
pub const KIND_FOREST: u8 = 1;
pub const KIND_FARM: u8 = 2;
pub const KIND_TOWN: u8 = 3;
pub const KIND_TRAILERS: u8 = 4;
pub const KIND_INSTITUTION: u8 = 5;

/// The road network: which patches are road, numbered so a route can store four bits each.
#[derive(Debug, Clone)]
pub struct RoadNet {
    words: Vec<u64>,
    rank: Vec<u32>,
    /// The ground patch of each road patch, in increasing order.
    pub cells: Vec<u32>,
}

impl RoadNet {
    pub fn build(g: &Ground) -> RoadNet {
        let n = g.cells.len();
        let mut words = vec![0u64; n.div_ceil(64)];
        let mut cells = Vec::new();
        for i in 0..n {
            if ground::roadlike(g.cells[i] & 7) {
                words[i >> 6] |= 1 << (i & 63);
                cells.push(i as u32);
            }
        }
        let mut rank = Vec::with_capacity(words.len());
        let mut at = 0u32;
        for w in &words {
            rank.push(at);
            at += w.count_ones();
        }
        RoadNet { words, rank, cells }
    }

    pub fn len(&self) -> usize {
        self.cells.len()
    }

    pub fn is_empty(&self) -> bool {
        self.cells.is_empty()
    }

    /// The number of a road patch, or `None` if the ground patch is not road.
    #[inline]
    pub fn index(&self, cell: usize) -> Option<usize> {
        let (w, bit) = (self.words[cell >> 6], 1u64 << (cell & 63));
        if w & bit == 0 { None } else { Some((self.rank[cell >> 6] + (w & (bit - 1)).count_ones()) as usize) }
    }

    /// Bytes a route over this network takes.
    pub fn route_bytes(&self) -> usize {
        self.cells.len().div_ceil(2)
    }

    /// The way to a place from every road patch: for each, the neighbour to step to (0..=7),
    /// [`GOAL`] within [`ARRIVE`] of the place, or [`UNREACHABLE`]. Shortest by length, tracks
    /// counted 30% longer than roads. Patches for which `closed` is true are not used.
    pub fn route(&self, g: &Ground, x: f32, y: f32, out: &mut [u8], closed: impl Fn(usize) -> bool) {
        let n = self.cells.len();
        out.fill(UNREACHABLE | UNREACHABLE << 4);
        let mut dist = vec![u32::MAX; n];
        let mut heap: BinaryHeap<Reverse<(u32, u32)>> = BinaryHeap::new();
        let reach = (ARRIVE / g.cell).ceil() as i32;
        let (pcx, pcy) = ((((x - g.x0 as f32) / g.cell).floor() as i32).clamp(-reach, g.w as i32 + reach), (((y - g.y0 as f32) / g.cell).floor() as i32).clamp(-reach, g.h as i32 + reach));
        for cy in (pcy - reach).max(0)..=(pcy + reach).min(g.h as i32 - 1) {
            for cx in (pcx - reach).max(0)..=(pcx + reach).min(g.w as i32 - 1) {
                let cell = cy as usize * g.w + cx as usize;
                let (mx, my) = g.centre(cell);
                if crate::math::length(mx - x, my - y) > ARRIVE || closed(cell) {
                    continue;
                }
                if let Some(i) = self.index(cell) {
                    dist[i] = 0;
                    set_nibble(out, i, GOAL);
                    heap.push(Reverse((0, i as u32)));
                }
            }
        }
        while let Some(Reverse((d, i))) = heap.pop() {
            let i = i as usize;
            if d > dist[i] {
                continue;
            }
            let cell = self.cells[i] as usize;
            for dir in 0..8 {
                let Some(nb) = g.neighbour(cell, dir) else { continue };
                let class = g.cells[nb] & 7;
                if !ground::roadlike(class) || closed(nb) {
                    continue;
                }
                let diagonal = dir % 2 == 1;
                if diagonal {
                    // both patches beside the corner must be road too, so a horde keeping to
                    // the route never leaves the road
                    let (a, b) = (g.neighbour(cell, (dir + 7) % 8), g.neighbour(cell, (dir + 1) % 8));
                    let road = |c: Option<usize>| c.is_some_and(|c| ground::roadlike(g.cells[c] & 7) && !closed(c));
                    if !road(a) || !road(b) {
                        continue;
                    }
                }
                let base = if class == ground::TRACK { 13 } else { 10 };
                let nd = d + if diagonal { base * 14 / 10 } else { base };
                let j = self.index(nb).expect("a road patch has a number");
                if nd < dist[j] {
                    dist[j] = nd;
                    set_nibble(out, j, ((dir + 4) % 8) as u8);
                    heap.push(Reverse((nd, j as u32)));
                }
            }
        }
    }
}

#[inline]
pub fn nibble(route: &[u8], i: usize) -> u8 {
    route[i >> 1] >> ((i & 1) * 4) & 15
}

#[inline]
fn set_nibble(route: &mut [u8], i: usize, v: u8) {
    let s = (i & 1) * 4;
    route[i >> 1] = route[i >> 1] & !(15 << s) | (v & 15) << s;
}

pub struct World {
    pub ground: Ground,
    /// The ground again, two bits a patch, small enough to stay in the processor's cache: what
    /// a moving horde needs every tick. See [`World::walk`].
    walk: Vec<u8>,
    /// How built-over each 16-tile patch is: what sound has to pass through.
    pub terrain: Terrain,
    pub net: RoadNet,
    /// Places the map itself provides. A simulation can add its own.
    pub pois: Vec<Poi>,
    /// The way to each of `pois`, see [`RoadNet::route`].
    pub routes: Vec<Vec<u8>>,
    pub density: Density,
    /// Where roads enter the map.
    pub entries: Vec<(f32, f32)>,
    /// Identifies the map: a save made on one map is refused on another.
    pub signature: u64,
}

fn fnv(h: &mut u64, bytes: &[u8]) {
    for b in bytes {
        *h = (*h ^ *b as u64).wrapping_mul(0x0000_0100_0000_01B3);
    }
}

impl World {
    /// Puts a world together from its parts. `ground` must have had [`Ground::finish`] called.
    pub fn assemble(ground: Ground, terrain: Terrain, mut pois: Vec<Poi>, density: Density, entries: Vec<(f32, f32)>) -> World {
        pois.truncate(crate::MAX_STATIC_POIS);
        let net = RoadNet::build(&ground);
        let mut routes = Vec::with_capacity(pois.len());
        for p in &pois {
            let mut r = vec![0u8; net.route_bytes()];
            net.route(&ground, p.x, p.y, &mut r, |_| false);
            routes.push(r);
        }
        let mut signature = 0xCBF2_9CE4_8422_2325u64;
        fnv(&mut signature, &ground.cells);
        fnv(&mut signature, &terrain.cells);
        for v in [ground.x0 as i64, ground.y0 as i64, ground.w as i64, ground.h as i64, ground.cell.to_bits() as i64, pois.len() as i64] {
            fnv(&mut signature, &v.to_le_bytes());
        }
        for p in &pois {
            for v in [p.x, p.y, p.weight, p.radius, p.kind as f32] {
                fnv(&mut signature, &v.to_bits().to_le_bytes());
            }
        }
        let mut walk = vec![0u8; ground.cells.len().div_ceil(4)];
        for (i, c) in ground.cells.iter().enumerate() {
            let code = match c & 7 {
                ground::FOREST => 1,
                ground::OPEN => 2,
                ground::TRACK | ground::ROAD | ground::BRIDGE => 3,
                _ => 0,
            };
            walk[i >> 2] |= code << ((i & 3) * 2);
        }
        World { ground, walk, terrain, net, pois, routes, density, entries, signature }
    }

    /// A world from ground alone: no places, no density, sound passes freely unless `terrain`
    /// says otherwise.
    pub fn from_ground(mut ground: Ground, pois: Vec<Poi>) -> World {
        ground.connect_roads();
        ground.finish();
        let (tw, th) = (((ground.w as f32 * ground.cell) / 16.0).ceil() as usize, ((ground.h as f32 * ground.cell) / 16.0).ceil() as usize);
        let mut terrain = Terrain::empty(ground.x0, ground.y0, tw.max(1), th.max(1), 16.0);
        // a 16-tile patch is as built as the share of its ground that is building
        let per = (16.0 / ground.cell).round().max(1.0) as usize;
        for ty in 0..terrain.h {
            for tx in 0..terrain.w {
                let (mut built, mut all) = (0, 0);
                for cy in ty * per..((ty + 1) * per).min(ground.h) {
                    for cx in tx * per..((tx + 1) * per).min(ground.w) {
                        all += 1;
                        built += (ground.cells[cy * ground.w + cx] & 7 == ground::BUILDING) as u32;
                    }
                }
                if all > 0 {
                    terrain.set_built(tx, ty, built as f32 / all as f32);
                }
            }
        }
        let density = Density { bw: 1, bh: 1, cell: (ground.w.max(ground.h) as f32) * ground.cell, weight: vec![1], kind: vec![KIND_WILD] };
        World::assemble(ground, terrain, pois, density, Vec::new())
    }

    /// A world from the coarse built-fraction grid alone, as the first version of this crate
    /// used: patches built over more than `blocked_above` are buildings, the rest open ground.
    pub fn from_terrain(terrain: Terrain, blocked_above: f32) -> World {
        let cell = 4.0f32;
        let per = (terrain.cell / cell).round().max(1.0) as usize;
        let mut g = Ground::new(terrain.x0, terrain.y0, terrain.w * per, terrain.h * per, terrain.cell / per as f32);
        for ty in 0..terrain.h {
            for tx in 0..terrain.w {
                if terrain.cells[ty * terrain.w + tx] as f32 / 255.0 > blocked_above {
                    g.paint(tx * per, ty * per, (tx + 1) * per, (ty + 1) * per, ground::BUILDING);
                }
            }
        }
        g.finish();
        let density = Density { bw: 1, bh: 1, cell: (g.w.max(g.h) as f32) * g.cell, weight: vec![1], kind: vec![KIND_WILD] };
        World::assemble(g, terrain, Vec::new(), density, Vec::new())
    }

    /// Open ground, `tiles` on a side.
    pub fn open(tiles: usize) -> World {
        World::from_terrain(Terrain::empty(0, 0, tiles.div_ceil(16), tiles.div_ceil(16), 16.0), 0.6)
    }

    /// What a patch is to a walker: 0 cannot be walked on, 1 forest, 2 open ground, 3 road
    /// (road, track or bridge).
    #[inline]
    pub fn walk(&self, cell: usize) -> u8 {
        self.walk[cell >> 2] >> ((cell & 3) * 2) & 3
    }

    /// [`Ground::step_ok`], from the compact copy.
    #[inline]
    pub fn step_ok(&self, a: usize, b: usize) -> bool {
        if a == b {
            return true;
        }
        if self.walk(b) == 0 {
            return false;
        }
        let w = self.ground.w as i32;
        let (ax, ay, bx, by) = (a as i32 % w, a as i32 / w, b as i32 % w, b as i32 / w);
        let (dx, dy) = (bx - ax, by - ay);
        if dx.abs() > 1 || dy.abs() > 1 {
            return false;
        }
        if dx != 0 && dy != 0 {
            return self.walk((ay * w + bx) as usize) != 0 && self.walk((by * w + ax) as usize) != 0;
        }
        true
    }

    /// Width and height in tiles.
    pub fn extent(&self) -> (f32, f32) {
        (self.ground.w as f32 * self.ground.cell, self.ground.h as f32 * self.ground.cell)
    }

    /// The density block holding a point.
    #[inline]
    pub fn block_of(&self, x: f32, y: f32) -> usize {
        let d = &self.density;
        let bx = (((x - self.ground.x0 as f32) / d.cell) as isize).clamp(0, d.bw as isize - 1) as usize;
        let by = (((y - self.ground.y0 as f32) / d.cell) as isize).clamp(0, d.bh as isize - 1) as usize;
        by * d.bw + bx
    }

    /// Bytes this world holds in memory.
    pub fn bytes(&self) -> usize {
        self.ground.cells.len() + self.walk.len() + self.terrain.cells.len() + self.net.words.len() * 8 + self.net.rank.len() * 4 + self.net.cells.len() * 4 + self.routes.iter().map(|r| r.len()).sum::<usize>() + self.density.weight.len() * 2
    }

    /// Writes the world as one file: text headers, raw grids.
    pub fn save(&self, path: &Path) -> Result<(), String> {
        let (g, t, d) = (&self.ground, &self.terrain, &self.density);
        let mut out = Vec::with_capacity(g.cells.len() + t.cells.len() + 4096);
        out.extend(format!("KNOXGROUND 1 {} {} {} {} {}\n", g.x0, g.y0, g.w, g.h, g.cell).bytes());
        out.extend(&g.cells);
        out.extend(format!("\nBUILT {} {} {} {} {}\n", t.x0, t.y0, t.w, t.h, t.cell).bytes());
        out.extend(&t.cells);
        out.extend(format!("\nDENSITY {} {} {}\n", d.bw, d.bh, d.cell).bytes());
        out.extend(&d.weight);
        out.extend(&d.kind);
        out.extend(format!("\nPOIS {}\n", self.pois.len()).bytes());
        for p in &self.pois {
            out.extend(format!("{} {} {} {} {}\n", p.x, p.y, p.weight, p.radius, p.kind).bytes());
        }
        out.extend(format!("ENTRIES {}\n", self.entries.len()).bytes());
        for e in &self.entries {
            out.extend(format!("{} {}\n", e.0, e.1).bytes());
        }
        out.extend(b"END\n");
        std::fs::write(path, out).map_err(|e| format!("{}: {e}", path.display()))
    }

    pub fn load(path: &Path) -> Result<World, String> {
        let data = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
        let mut at = 0usize;
        let line = |at: &mut usize| -> Result<Vec<String>, String> {
            while *at < data.len() && data[*at] == b'\n' {
                *at += 1;
            }
            let end = data[*at..].iter().position(|b| *b == b'\n').ok_or("truncated world file")? + *at;
            let l = String::from_utf8_lossy(&data[*at..end]).split_whitespace().map(str::to_string).collect();
            *at = end + 1;
            Ok(l)
        };
        fn num<T: std::str::FromStr>(f: &[String], i: usize) -> Result<T, String> {
            f.get(i).and_then(|s| s.parse().ok()).ok_or_else(|| format!("bad field {i} in {f:?}"))
        }
        let take = |at: &mut usize, n: usize| -> Result<Vec<u8>, String> {
            let s = data.get(*at..*at + n).ok_or("truncated world file")?.to_vec();
            *at += n;
            Ok(s)
        };
        let f = line(&mut at)?;
        if f.len() != 7 || f[0] != "KNOXGROUND" || f[1] != "1" {
            return Err(format!("not a world file: {f:?}"));
        }
        let (w, h): (usize, usize) = (num(&f, 4)?, num(&f, 5)?);
        let ground = Ground::from_cells(num(&f, 2)?, num(&f, 3)?, w, h, num(&f, 6)?, take(&mut at, w * h)?)?;
        let f = line(&mut at)?;
        if f.len() != 6 || f[0] != "BUILT" {
            return Err(format!("expected BUILT, found {f:?}"));
        }
        let (tw, th): (usize, usize) = (num(&f, 3)?, num(&f, 4)?);
        let terrain = Terrain { x0: num(&f, 1)?, y0: num(&f, 2)?, w: tw, h: th, cell: num(&f, 5)?, cells: take(&mut at, tw * th)? };
        let f = line(&mut at)?;
        if f.len() != 4 || f[0] != "DENSITY" {
            return Err(format!("expected DENSITY, found {f:?}"));
        }
        let (bw, bh): (usize, usize) = (num(&f, 1)?, num(&f, 2)?);
        let density = Density { bw, bh, cell: num(&f, 3)?, weight: take(&mut at, bw * bh)?, kind: take(&mut at, bw * bh)? };
        let f = line(&mut at)?;
        if f.len() != 2 || f[0] != "POIS" {
            return Err(format!("expected POIS, found {f:?}"));
        }
        let mut pois = Vec::new();
        for _ in 0..num::<usize>(&f, 1)? {
            let p = line(&mut at)?;
            pois.push(Poi { x: num(&p, 0)?, y: num(&p, 1)?, weight: num(&p, 2)?, radius: num(&p, 3)?, kind: num(&p, 4)? });
        }
        let f = line(&mut at)?;
        if f.len() != 2 || f[0] != "ENTRIES" {
            return Err(format!("expected ENTRIES, found {f:?}"));
        }
        let mut entries = Vec::new();
        for _ in 0..num::<usize>(&f, 1)? {
            let p = line(&mut at)?;
            entries.push((num(&p, 0)?, num(&p, 1)?));
        }
        if line(&mut at)?.first().map(String::as_str) != Some("END") {
            return Err("world file does not end with END".into());
        }
        Ok(World::assemble(ground, terrain, pois, density, entries))
    }
}

/// Used by the ground's to-road field as well: the step from a patch in a direction.
pub fn step_from(g: &Ground, cell: usize, dir: u8) -> Option<usize> {
    if dir >= NO_DIR { None } else { g.neighbour(cell, dir as usize) }
}

/// The unit vector of a direction.
#[inline]
pub fn unit(dir: u8) -> (f32, f32) {
    let (dx, dy) = DIRS[(dir & 7) as usize];
    let l = if dx != 0 && dy != 0 { std::f32::consts::FRAC_1_SQRT_2 } else { 1.0 };
    (dx as f32 * l, dy as f32 * l)
}
