//! Map-wide `WorldAtlas`: 4-tile ground patches, road & bridge graph, nibble-packed shortest
//! road routes to POIs, 16-tile building acoustic occlusion grid, and checksummed serialization.

use std::collections::VecDeque;
use std::path::Path;

use crate::formats::{self, MapFeature};
use crate::math;

pub const PATCH_SIZE: f32 = 4.0;
pub const MAX_STATIC_POIS: usize = 48;
pub const MAX_ENTRIES: usize = 64;

// Ground patch classes (low 3 bits of ground cell)
pub const PATCH_VOID: u8 = 0;
pub const PATCH_WATER: u8 = 1;
pub const PATCH_BUILDING: u8 = 2;
pub const PATCH_FOREST: u8 = 3;
pub const PATCH_OPEN: u8 = 4;
pub const PATCH_TRACK: u8 = 5;
pub const PATCH_ROAD: u8 = 6;
pub const PATCH_BRIDGE: u8 = 7;

pub const DIR_NONE: u8 = 15;
pub const ROUTE_GOAL: u8 = 8;
pub const ROUTE_UNREACHABLE: u8 = 15;

pub const DIRS8: [(i32, i32); 8] = [
    (1, 0),
    (1, 1),
    (0, 1),
    (-1, 1),
    (-1, 0),
    (-1, -1),
    (0, -1),
    (1, -1),
];

// District origin tags
pub const DISTRICT_WILD: u8 = 0;
pub const DISTRICT_FOREST: u8 = 1;
pub const DISTRICT_FARM: u8 = 2;
pub const DISTRICT_TOWN: u8 = 3;
pub const DISTRICT_TRAILERS: u8 = 4;
pub const DISTRICT_INSTITUTION: u8 = 5;

#[inline]
pub const fn patch_walkable(class: u8) -> bool {
    matches!(
        class & 7,
        PATCH_FOREST | PATCH_OPEN | PATCH_TRACK | PATCH_ROAD | PATCH_BRIDGE
    )
}

#[inline]
pub const fn patch_roadlike(class: u8) -> bool {
    matches!(class & 7, PATCH_TRACK | PATCH_ROAD | PATCH_BRIDGE)
}

#[inline]
pub const fn patch_speed_factor(class: u8) -> f32 {
    match class & 7 {
        PATCH_ROAD | PATCH_BRIDGE => 1.0,
        PATCH_TRACK => 0.95,
        PATCH_OPEN => 0.90,
        PATCH_FOREST => 0.78,
        _ => 0.0,
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Poi {
    pub x: f32,
    pub y: f32,
    pub weight: f32,
    pub radius: f32,
    pub district: u8,
}

#[derive(Clone, Debug, Default)]
pub struct BakeReport {
    pub cells_wide: i32,
    pub cells_high: i32,
    pub cell_files: u32,
    pub water_squares: u64,
    pub room_squares: u64,
    pub border_squares: u64,
    pub road_patches: u64,
    pub bridge_patches: u64,
    pub pois: usize,
    pub entries: usize,
}

/// Complete static map representation shared read-only across all server threads (`Arc<WorldAtlas>`).
#[derive(Clone, Debug)]
pub struct WorldAtlas {
    /// Width and height in 4-tile patches.
    pub pw: usize,
    pub ph: usize,
    /// Low 3 bits: `PATCH_*` class. Bits 3..7: direction (`0..8`, or `DIR_NONE` = 15) toward nearest road network.
    pub patches: Vec<u8>,
    /// For every patch `i`, `road_idx[i]` is its dense road node index or `u32::MAX`.
    pub road_idx: Vec<u32>,
    /// Patch index for each dense road node `0..road_nodes`.
    pub road_patch: Vec<u32>,
    /// Width and height of 16-tile acoustic occlusion grid (`0..=255` indoor fraction).
    pub ow: usize,
    pub oh: usize,
    pub occlusion: Vec<u8>,
    /// Width and height of 64-tile district density grid.
    pub dw: usize,
    pub dh: usize,
    pub density: Vec<u8>,
    pub district: Vec<u8>,
    /// Static points of interest anchored on the road network.
    pub pois: Vec<Poi>,
    /// Nibble-packed next-hop direction (`0..8`, `ROUTE_GOAL`, or `ROUTE_UNREACHABLE`) per road node per POI.
    pub routes: Vec<Vec<u8>>,
    /// Map border road entry points for horde replenishment.
    pub entries: Vec<(f32, f32)>,
}

impl WorldAtlas {
    /// Builds a synthetic `WorldAtlas` for tests and standalone runs without needing the Steam folder:
    /// features a river with bridges, road network, towns/buildings, forests, POIs, and border entries.
    pub fn synthetic(tiles_w: usize, tiles_h: usize) -> Self {
        let pw = (tiles_w / 4).max(32);
        let ph = (tiles_h / 4).max(32);
        let mut patches = vec![PATCH_OPEN | (DIR_NONE << 3); pw * ph];

        let river_y = ph / 2;
        let bridge1_x = pw / 4;
        let bridge2_x = (pw * 3) / 4;

        // Carve river across the map with two bridges
        for x in 0..pw {
            for dy in 0..3 {
                let y = (river_y + dy).min(ph - 1);
                patches[y * pw + x] = PATCH_WATER | (DIR_NONE << 3);
            }
        }
        // Arterial grid of roads (every 32 patches = 128 tiles, plus bridge arterials)
        for y in 0..ph {
            for &rx in &[bridge1_x, pw / 2, bridge2_x] {
                if rx < pw {
                    let cur = patches[y * pw + rx] & 7;
                    let cls = if cur == PATCH_WATER {
                        if rx == bridge1_x || rx == bridge2_x {
                            PATCH_BRIDGE
                        } else {
                            PATCH_WATER
                        }
                    } else {
                        PATCH_ROAD
                    };
                    patches[y * pw + rx] = cls | (DIR_NONE << 3);
                }
            }
        }
        for x in 0..pw {
            for &ry in &[ph / 4, (ph * 3) / 4] {
                if ry < ph && (patches[ry * pw + x] & 7) != PATCH_WATER {
                    patches[ry * pw + x] = PATCH_ROAD | (DIR_NONE << 3);
                }
            }
        }

        let ow = tiles_w.div_ceil(16).max(1);
        let oh = tiles_h.div_ceil(16).max(1);
        let mut occlusion = vec![0u8; ow * oh];

        // Stamp city blocks of buildings near road intersections
        for &(cx, cy) in &[
            (bridge1_x, ph / 4),
            (pw / 2, ph / 4),
            (bridge2_x, ph / 4),
            (bridge1_x, (ph * 3) / 4),
            (pw / 2, (ph * 3) / 4),
            (bridge2_x, (ph * 3) / 4),
        ] {
            for dy in -6i32..=6 {
                for dx in -6i32..=6 {
                    if dx.abs() <= 1 || dy.abs() <= 1 {
                        continue; // leave roads open
                    }
                    let px = cx as i32 + dx;
                    let py = cy as i32 + dy;
                    if px >= 1 && py >= 1 && (px as usize) < pw - 1 && (py as usize) < ph - 1 {
                        let idx = py as usize * pw + px as usize;
                        if (patches[idx] & 7) == PATCH_OPEN && (dx + dy) % 2 == 0 {
                            patches[idx] = PATCH_BUILDING | (DIR_NONE << 3);
                            let oi = (py as usize / 4) * ow + (px as usize / 4);
                            if oi < occlusion.len() {
                                occlusion[oi] = occlusion[oi].saturating_add(48);
                            }
                        }
                    }
                }
            }
        }

        let dw = tiles_w.div_ceil(64).max(1);
        let dh = tiles_h.div_ceil(64).max(1);
        let mut density = vec![64u8; dw * dh];
        let mut district = vec![DISTRICT_TOWN; dw * dh];
        for i in 0..dw * dh {
            if i % 5 == 0 {
                district[i] = DISTRICT_FOREST;
                density[i] = 24;
            } else if i % 7 == 0 {
                district[i] = DISTRICT_INSTITUTION;
                density[i] = 220;
            }
        }

        let pois = vec![
            Poi {
                x: (bridge1_x as f32 + 0.5) * 4.0,
                y: ((ph / 4) as f32 + 0.5) * 4.0,
                weight: 1.0,
                radius: 96.0,
                district: DISTRICT_TOWN,
            },
            Poi {
                x: (bridge2_x as f32 + 0.5) * 4.0,
                y: ((ph / 4) as f32 + 0.5) * 4.0,
                weight: 0.85,
                radius: 96.0,
                district: DISTRICT_INSTITUTION,
            },
            Poi {
                x: (bridge1_x as f32 + 0.5) * 4.0,
                y: (((ph * 3) / 4) as f32 + 0.5) * 4.0,
                weight: 0.90,
                radius: 96.0,
                district: DISTRICT_TOWN,
            },
            Poi {
                x: (bridge2_x as f32 + 0.5) * 4.0,
                y: (((ph * 3) / 4) as f32 + 0.5) * 4.0,
                weight: 0.95,
                radius: 96.0,
                district: DISTRICT_TRAILERS,
            },
        ];
        let entries = vec![
            ((bridge1_x as f32 + 0.5) * 4.0, 2.0),
            ((bridge2_x as f32 + 0.5) * 4.0, 2.0),
            ((bridge1_x as f32 + 0.5) * 4.0, (ph as f32 - 0.5) * 4.0),
            ((bridge2_x as f32 + 0.5) * 4.0, (ph as f32 - 0.5) * 4.0),
        ];

        Self::finalize(pw, ph, patches, ow, oh, occlusion, dw, dh, density, district, pois, entries)
    }

    /// Compiles PZ 42.22.2's real map folder (`media/maps/Muldraugh, KY`) into a `WorldAtlas`.
    pub fn bake_from_pz_map(map_dir: &Path) -> Result<(Self, BakeReport), String> {
        let mut rep = BakeReport::default();
        let ((cw, ch), features) = formats::read_worldmap(&map_dir.join("worldmap.xml.bin"))?;
        rep.cells_wide = cw;
        rep.cells_high = ch;
        let (tiles_w, tiles_h) = (cw * 256, ch * 256);
        let (pw, ph) = ((cw * 64) as usize, (ch * 64) as usize);
        let (ow, oh) = ((cw * 16) as usize, (ch * 16) as usize);

        let mut water = vec![0u8; pw * ph];
        let mut room = vec![0u8; pw * ph];
        let mut void = vec![true; pw * ph];
        let mut built16 = vec![0u16; ow * oh];

        for cy in 0..ch {
            for cx in 0..cw {
                let Some(sq) = formats::read_chunkdata(map_dir, cx, cy)? else {
                    continue;
                };
                rep.cell_files += 1;
                for ly in 0..256usize {
                    let py = cy as usize * 64 + ly / 4;
                    let oy = cy as usize * 16 + ly / 16;
                    for lx in 0..256usize {
                        let p = py * pw + cx as usize * 64 + lx / 4;
                        if lx % 4 == 0 && ly % 4 == 0 {
                            void[p] = false;
                        }
                        let v = sq[ly * 256 + lx];
                        if v == 0 {
                            continue;
                        }
                        if v & formats::SQ_WATER != 0 {
                            water[p] = water[p].saturating_add(1);
                            rep.water_squares += 1;
                        }
                        if v & formats::SQ_ROOM != 0 {
                            room[p] = room[p].saturating_add(1);
                            built16[oy * ow + cx as usize * 16 + lx / 16] += 1;
                            rep.room_squares += 1;
                        }
                        if v & formats::SQ_BORDER != 0 {
                            water[p] |= 0x80;
                            rep.border_squares += 1;
                        }
                    }
                }
            }
        }

        let mut road = vec![0u8; pw * ph];
        let mut track = vec![0u8; pw * ph];
        let mut shape_water = vec![false; pw * ph];
        let mut forest = vec![false; pw * ph];
        let mut xs = Vec::new();

        let add_span = |grid: &mut [u8], row: i32, c0: i32, c1: i32| {
            let base = (row / 4) as usize * pw;
            for p in c0 / 4..=c1 / 4 {
                let n = ((p * 4 + 3).min(c1) - (p * 4).max(c0) + 1) as u8;
                grid[base + p as usize] = grid[base + p as usize].saturating_add(n);
            }
        };
        let stamp_line = |grid: &mut [u8], f: &MapFeature| {
            for ring in &f.rings {
                for seg in ring.windows(2) {
                    let (a, b) = (seg[0], seg[1]);
                    let steps = ((b.0 - a.0).hypot(b.1 - a.1) * 2.0).ceil().max(1.0) as i32;
                    for k in 0..=steps {
                        let t = k as f32 / steps as f32;
                        let (x, y) = (a.0 + (b.0 - a.0) * t, a.1 + (b.1 - a.1) * t);
                        for (ox, oy) in [(0.0, 0.0), (1.0, 0.0), (-1.0, 0.0), (0.0, 1.0), (0.0, -1.0)] {
                            let px = ((x + ox) / 4.0).floor() as i32;
                            let py = ((y + oy) / 4.0).floor() as i32;
                            if px >= 0 && py >= 0 && px < pw as i32 && py < ph as i32 {
                                grid[py as usize * pw + px as usize] = 16;
                            }
                        }
                    }
                }
            }
        };

        for f in &features {
            if let Some(rank) = f.prop("highway").or(f.prop("railway").map(|_| "trail")) {
                let grid = if rank == "trail" { &mut track } else { &mut road };
                if f.geometry == "Polygon" {
                    formats::fill_polygon(&f.rings, 1.0, tiles_w, tiles_h, &mut xs, |r, c0, c1| {
                        add_span(grid, r, c0, c1);
                    });
                } else if f.geometry == "LineString" {
                    stamp_line(grid, f);
                }
            } else if f.prop("water").is_some() && f.geometry == "Polygon" {
                formats::fill_polygon(&f.rings, 1.0, tiles_w, tiles_h, &mut xs, |r, c0, c1| {
                    for c in c0 / 4..=c1 / 4 {
                        shape_water[(r / 4) as usize * pw + c as usize] = true;
                    }
                });
            } else if f.geometry == "Polygon"
                && matches!(f.prop("natural"), Some("forest") | Some("wood"))
            {
                formats::fill_polygon(&f.rings, 4.0, pw as i32, ph as i32, &mut xs, |r, c0, c1| {
                    forest[r as usize * pw + c0 as usize..=r as usize * pw + c1 as usize].fill(true);
                });
            }
        }

        let forest_bin = map_dir.join("worldmap-forest.xml.bin");
        if forest_bin.exists() {
            for f in &formats::read_worldmap(&forest_bin)?.1 {
                if f.geometry == "Polygon"
                    && matches!(f.prop("natural"), Some("forest") | Some("wood"))
                {
                    formats::fill_polygon(
                        &f.rings,
                        4.0,
                        pw as i32,
                        ph as i32,
                        &mut xs,
                        |r, c0, c1| {
                            forest[r as usize * pw + c0 as usize..=r as usize * pw + c1 as usize]
                                .fill(true);
                        },
                    );
                }
            }
        }

        const INSTITUTIONS: [&str; 9] = [
            "Army",
            "Prison",
            "Police",
            "SecretLab",
            "FireDept",
            "Doctor",
            "School",
            "University",
            "Survivalist",
        ];
        let mut ztag = vec![0u8; pw * ph];
        let zones_lua = map_dir.join("objects.lua");
        if zones_lua.exists() {
            for z in formats::read_zones(&zones_lua)? {
                let t = match z.kind.as_str() {
                    "Forest" | "DeepForest" => DISTRICT_FOREST,
                    "FarmLand" | "Farm" | "Ranch" => DISTRICT_FARM,
                    "TownZone" => DISTRICT_TOWN,
                    "TrailerPark" => DISTRICT_TRAILERS,
                    "ZombiesType" if INSTITUTIONS.contains(&z.name.as_str()) => DISTRICT_INSTITUTION,
                    _ => continue,
                };
                formats::fill_polygon(
                    std::slice::from_ref(&z.ring),
                    4.0,
                    pw as i32,
                    ph as i32,
                    &mut xs,
                    |r, c0, c1| {
                        for slot in &mut ztag[r as usize * pw + c0 as usize..=r as usize * pw + c1 as usize] {
                            *slot = (*slot).max(t);
                        }
                    },
                );
            }
        }

        let mut patches = vec![0u8; pw * ph];
        for i in 0..pw * ph {
            let wet = (water[i] & 0x7F) > 0;
            let cls = if void[i] || (water[i] & 0x80) != 0 {
                PATCH_VOID
            } else if road[i] >= 3 || track[i] >= 3 {
                if wet || shape_water[i] {
                    PATCH_BRIDGE
                } else if road[i] >= 3 {
                    PATCH_ROAD
                } else {
                    PATCH_TRACK
                }
            } else if wet {
                PATCH_WATER
            } else if room[i] >= 8 {
                PATCH_BUILDING
            } else if forest[i] || ztag[i] == DISTRICT_FOREST {
                PATCH_FOREST
            } else {
                PATCH_OPEN
            };
            patches[i] = cls | (DIR_NONE << 3);
        }

        // Promote road decks spanning water within 8 patches on both sides into bridges
        let mut decks = Vec::new();
        for i in 0..pw * ph {
            if !matches!(patches[i] & 7, PATCH_ROAD | PATCH_TRACK) {
                continue;
            }
            let (cx, cy) = ((i % pw) as i32, (i / pw) as i32);
            let water_side = |sx: i32, sy: i32| -> bool {
                for k in 1..=8 {
                    let (x, y) = (cx + sx * k, cy + sy * k);
                    if x < 0 || y < 0 || x >= pw as i32 || y >= ph as i32 {
                        return false;
                    }
                    let c = patches[y as usize * pw + x as usize] & 7;
                    if c == PATCH_WATER {
                        return true;
                    }
                    if !patch_roadlike(c) {
                        return false;
                    }
                }
                false
            };
            if [(1, 0), (0, 1), (1, 1), (1, -1)]
                .iter()
                .any(|&(dx, dy)| water_side(dx, dy) && water_side(-dx, -dy))
            {
                decks.push(i);
            }
        }
        for i in decks {
            patches[i] = (patches[i] & !7) | PATCH_BRIDGE;
        }

        // Connect diagonal road gaps blocked by corners
        Self::join_diagonal_roads(pw, ph, &mut patches);

        let occlusion: Vec<u8> = built16
            .iter()
            .map(|&b| ((b.min(256) as f32 / 256.0) * 255.0).round() as u8)
            .collect();

        let (dw, dh) = ((cw * 4) as usize, (ch * 4) as usize);
        let mut mass = vec![0f32; dw * dh];
        let mut val = vec![0f32; dw * dh];
        let mut district = vec![DISTRICT_WILD; dw * dh];
        for by in 0..dh {
            for bx in 0..dw {
                let mut rsum = 0f32;
                let mut asum = 0f32;
                let mut walk = 0u32;
                let mut best_tag = DISTRICT_WILD;
                for fy in by * 16..by * 16 + 16 {
                    for fx in bx * 16..bx * 16 + 16 {
                        let i = fy * pw + fx;
                        best_tag = best_tag.max(ztag[i]);
                        let mul = if ztag[i] == DISTRICT_INSTITUTION { 2.0 } else { 1.0 };
                        rsum += room[i] as f32 * mul;
                        if patch_walkable(patches[i]) {
                            walk += 1;
                            asum += match ztag[i] {
                                DISTRICT_INSTITUTION | DISTRICT_TRAILERS => 3.0,
                                DISTRICT_TOWN => 2.0,
                                DISTRICT_FARM => 0.2,
                                DISTRICT_FOREST => 0.04,
                                _ => 0.1,
                            };
                        }
                    }
                }
                let bi = by * dw + bx;
                mass[bi] = rsum;
                val[bi] = if walk == 0 { 0.0 } else { rsum + asum };
                district[bi] = if rsum >= 400.0 && best_tag < DISTRICT_TOWN {
                    DISTRICT_TOWN
                } else {
                    best_tag
                };
            }
        }
        let max_val = val.iter().copied().fold(1.0f32, f32::max);
        let density: Vec<u8> = val
            .iter()
            .map(|&v| {
                if v <= 0.0 {
                    0
                } else {
                    ((v / max_val).sqrt() * 255.0).round().clamp(1.0, 255.0) as u8
                }
            })
            .collect();

        // Extract top 48 POIs spaced >= 320 tiles apart, anchored on nearest road patch
        let mut score: Vec<f32> = (0..dw * dh)
            .map(|b| {
                let (bx, by) = (b % dw, b / dw);
                let mut s = 0.0;
                for y in by.saturating_sub(1)..(by + 2).min(dh) {
                    for x in bx.saturating_sub(1)..(bx + 2).min(dw) {
                        s += mass[y * dw + x];
                    }
                }
                s
            })
            .collect();
        let top_score = score.iter().copied().fold(1.0f32, f32::max);
        let mut pois = Vec::new();
        while pois.len() < MAX_STATIC_POIS {
            let (mut best_i, mut best_s) = (0usize, 0.0f32);
            for (i, &s) in score.iter().enumerate() {
                if s > best_s {
                    best_i = i;
                    best_s = s;
                }
            }
            if best_s < 600.0 {
                break;
            }
            let (bx, by) = (best_i % dw, best_i / dw);
            for y in by.saturating_sub(5)..(by + 6).min(dh) {
                for x in bx.saturating_sub(5)..(bx + 6).min(dw) {
                    score[y * dw + x] = 0.0;
                }
            }
            let (tx, ty) = ((bx as f32 + 0.5) * 64.0, (by as f32 + 0.5) * 64.0);
            if let Some(p_idx) = Self::nearest_matching(pw, ph, &patches, tx, ty, 40, patch_roadlike)
                .or_else(|| Self::nearest_matching(pw, ph, &patches, tx, ty, 40, patch_walkable))
            {
                let (ax, ay) = (((p_idx % pw) as f32 + 0.5) * 4.0, ((p_idx / pw) as f32 + 0.5) * 4.0);
                pois.push(Poi {
                    x: ax,
                    y: ay,
                    weight: (best_s / top_score).sqrt(),
                    radius: 128.0,
                    district: district[best_i],
                });
            }
        }

        // Border road entry points
        let mut entries: Vec<(f32, f32)> = Vec::new();
        for i in 0..pw * ph {
            if !matches!(patches[i] & 7, PATCH_ROAD | PATCH_BRIDGE) {
                continue;
            }
            let (px, py) = (i % pw, i / pw);
            let near_void = DIRS8.iter().any(|&(dx, dy)| {
                let nx = px as i32 + dx;
                let ny = py as i32 + dy;
                nx < 0
                    || ny < 0
                    || nx >= pw as i32
                    || ny >= ph as i32
                    || (patches[ny as usize * pw + nx as usize] & 7) == PATCH_VOID
            });
            if near_void {
                let (wx, wy) = ((px as f32 + 0.5) * 4.0, (py as f32 + 0.5) * 4.0);
                if entries
                    .iter()
                    .all(|&(ex, ey)| (wx - ex).hypot(wy - ey) >= 200.0)
                    && entries.len() < MAX_ENTRIES
                {
                    entries.push((wx, wy));
                }
            }
        }

        let atlas = Self::finalize(
            pw, ph, patches, ow, oh, occlusion, dw, dh, density, district, pois, entries,
        );
        rep.road_patches = atlas.road_patch.len() as u64;
        rep.bridge_patches = atlas
            .patches
            .iter()
            .filter(|&&c| (c & 7) == PATCH_BRIDGE)
            .count() as u64;
        rep.pois = atlas.pois.len();
        rep.entries = atlas.entries.len();
        Ok((atlas, rep))
    }

    fn join_diagonal_roads(pw: usize, ph: usize, patches: &mut [u8]) {
        let mut promote = Vec::new();
        for y in 0..ph.saturating_sub(1) {
            for x in 0..pw.saturating_sub(1) {
                let a = patches[y * pw + x] & 7;
                let b = patches[y * pw + x + 1] & 7;
                let c = patches[(y + 1) * pw + x] & 7;
                let d = patches[(y + 1) * pw + x + 1] & 7;
                if patch_roadlike(a) && patch_roadlike(d) && !patch_roadlike(b) && !patch_roadlike(c) {
                    if patch_walkable(b) {
                        promote.push(y * pw + x + 1);
                    } else if patch_walkable(c) {
                        promote.push((y + 1) * pw + x);
                    }
                }
                if patch_roadlike(b) && patch_roadlike(c) && !patch_roadlike(a) && !patch_roadlike(d) {
                    if patch_walkable(a) {
                        promote.push(y * pw + x);
                    } else if patch_walkable(d) {
                        promote.push((y + 1) * pw + x + 1);
                    }
                }
            }
        }
        for idx in promote {
            patches[idx] = PATCH_ROAD | (DIR_NONE << 3);
        }
    }

    fn nearest_matching(
        pw: usize,
        ph: usize,
        patches: &[u8],
        wx: f32,
        wy: f32,
        max_r: i32,
        pred: fn(u8) -> bool,
    ) -> Option<usize> {
        let cx = (wx / 4.0).floor() as i32;
        let cy = (wy / 4.0).floor() as i32;
        let mut best: Option<(i32, usize)> = None;
        for r in 0..=max_r {
            for dy in -r..=r {
                for dx in -r..=r {
                    if dx.abs().max(dy.abs()) != r {
                        continue;
                    }
                    let (x, y) = (cx + dx, cy + dy);
                    if x < 0 || y < 0 || x >= pw as i32 || y >= ph as i32 {
                        continue;
                    }
                    let idx = y as usize * pw + x as usize;
                    if pred(patches[idx]) {
                        let d2 = dx * dx + dy * dy;
                        if best.is_none_or(|(bd, _)| d2 < bd) {
                            best = Some((d2, idx));
                        }
                    }
                }
            }
            if best.is_some() {
                break;
            }
        }
        best.map(|(_, idx)| idx)
    }

    #[allow(clippy::too_many_arguments)]
    fn finalize(
        pw: usize,
        ph: usize,
        mut patches: Vec<u8>,
        ow: usize,
        oh: usize,
        occlusion: Vec<u8>,
        dw: usize,
        dh: usize,
        density: Vec<u8>,
        district: Vec<u8>,
        pois: Vec<Poi>,
        entries: Vec<(f32, f32)>,
    ) -> Self {
        let can_step = |patches: &[u8], from: usize, dir: usize| -> Option<usize> {
            let (fx, fy) = ((from % pw) as i32, (from / pw) as i32);
            let (dx, dy) = DIRS8[dir];
            let (nx, ny) = (fx + dx, fy + dy);
            if nx < 0 || ny < 0 || nx >= pw as i32 || ny >= ph as i32 {
                return None;
            }
            let to = ny as usize * pw + nx as usize;
            if !patch_walkable(patches[to]) {
                return None;
            }
            if dx != 0 && dy != 0 {
                let s1 = fy as usize * pw + nx as usize;
                let s2 = ny as usize * pw + fx as usize;
                if !patch_walkable(patches[s1]) || !patch_walkable(patches[s2]) {
                    return None;
                }
            }
            Some(to)
        };

        // 1. Multi-source BFS from all roadlike patches so every walkable off-road patch knows
        //    its 3-bit step direction toward the nearest road!
        let mut q = VecDeque::new();
        let mut seen = vec![false; pw * ph];
        let mut road_idx = vec![u32::MAX; pw * ph];
        let mut road_patch = Vec::new();
        for i in 0..pw * ph {
            if patch_roadlike(patches[i]) {
                road_idx[i] = road_patch.len() as u32;
                road_patch.push(i as u32);
                seen[i] = true;
                q.push_back(i);
            }
        }
        while let Some(cur) = q.pop_front() {
            for (d, &(dx, dy)) in DIRS8.iter().enumerate() {
                let (cx, cy) = ((cur % pw) as i32, (cur / pw) as i32);
                let (px, py) = (cx - dx, cy - dy);
                if px < 0 || py < 0 || px >= pw as i32 || py >= ph as i32 {
                    continue;
                }
                let prev = py as usize * pw + px as usize;
                if seen[prev] || !patch_walkable(patches[prev]) {
                    continue;
                }
                if can_step(&patches, prev, d) == Some(cur) {
                    seen[prev] = true;
                    patches[prev] = (patches[prev] & 7) | ((d as u8) << 3);
                    q.push_back(prev);
                }
            }
        }

        // 2. Reverse BFS along the road graph for each POI, packing next-hop directions into nibbles!
        let n_roads = road_patch.len();
        let route_bytes = n_roads.div_ceil(2);
        let mut routes = Vec::with_capacity(pois.len());
        let mut rqueue = VecDeque::new();

        for poi in &pois {
            let mut rbuf = vec![0xFFu8; route_bytes]; // both nibbles = 15 (ROUTE_UNREACHABLE)
            let set_nibble = |buf: &mut [u8], r: usize, val: u8| {
                let byte = &mut buf[r >> 1];
                if r & 1 == 0 {
                    *byte = (*byte & 0xF0) | (val & 0x0F);
                } else {
                    *byte = (*byte & 0x0F) | ((val & 0x0F) << 4);
                }
            };
            let get_nibble = |buf: &[u8], r: usize| -> u8 {
                let byte = buf[r >> 1];
                if r & 1 == 0 { byte & 0x0F } else { byte >> 4 }
            };

            if let Some(goal_patch) =
                Self::nearest_matching(pw, ph, &patches, poi.x, poi.y, 16, patch_roadlike)
            {
                let goal_r = road_idx[goal_patch] as usize;
                if goal_r < n_roads {
                    set_nibble(&mut rbuf, goal_r, ROUTE_GOAL);
                    rqueue.clear();
                    rqueue.push_back(goal_r);
                    while let Some(cur_r) = rqueue.pop_front() {
                        let cur_p = road_patch[cur_r] as usize;
                        let (cx, cy) = ((cur_p % pw) as i32, (cur_p / pw) as i32);
                        for (d, &(dx, dy)) in DIRS8.iter().enumerate() {
                            let (px, py) = (cx - dx, cy - dy);
                            if px < 0 || py < 0 || px >= pw as i32 || py >= ph as i32 {
                                continue;
                            }
                            let prev_p = py as usize * pw + px as usize;
                            let prev_r = road_idx[prev_p];
                            if prev_r == u32::MAX {
                                continue;
                            }
                            let pr = prev_r as usize;
                            if get_nibble(&rbuf, pr) != ROUTE_UNREACHABLE {
                                continue;
                            }
                            if can_step(&patches, prev_p, d) == Some(cur_p) {
                                set_nibble(&mut rbuf, pr, d as u8);
                                rqueue.push_back(pr);
                            }
                        }
                    }
                }
            }
            routes.push(rbuf);
        }

        WorldAtlas {
            pw,
            ph,
            patches,
            road_idx,
            road_patch,
            ow,
            oh,
            occlusion,
            dw,
            dh,
            density,
            district,
            pois,
            routes,
            entries,
        }
    }

    #[inline]
    pub fn extent_tiles(&self) -> (f32, f32) {
        (self.pw as f32 * PATCH_SIZE, self.ph as f32 * PATCH_SIZE)
    }

    #[inline]
    pub fn patch_of(&self, x: f32, y: f32) -> Option<usize> {
        if !(x >= 0.0 && y >= 0.0) {
            return None;
        }
        let px = (x * 0.25) as usize;
        let py = (y * 0.25) as usize;
        if px < self.pw && py < self.ph {
            Some(py * self.pw + px)
        } else {
            None
        }
    }

    #[inline]
    pub fn patch_class_at(&self, x: f32, y: f32) -> u8 {
        self.patch_of(x, y).map_or(PATCH_VOID, |i| self.patches[i] & 7)
    }

    #[inline]
    pub fn patch_walkable_at(&self, x: f32, y: f32) -> bool {
        patch_walkable(self.patch_class_at(x, y))
    }

    #[inline]
    pub fn step_patch_ok(&self, from: usize, to: usize) -> bool {
        if !patch_walkable(self.patches[to]) {
            return false;
        }
        let (fx, fy) = ((from % self.pw) as i32, (from / self.pw) as i32);
        let (tx, ty) = ((to % self.pw) as i32, (to / self.pw) as i32);
        let (dx, dy) = (tx - fx, ty - fy);
        if dx.abs() > 1 || dy.abs() > 1 {
            return false;
        }
        if dx != 0 && dy != 0 {
            let s1 = fy as usize * self.pw + tx as usize;
            let s2 = ty as usize * self.pw + fx as usize;
            if !patch_walkable(self.patches[s1]) || !patch_walkable(self.patches[s2]) {
                return false;
            }
        }
        true
    }

    #[inline]
    pub fn route_dir(&self, poi_idx: usize, road_node: usize) -> u8 {
        let Some(buf) = self.routes.get(poi_idx) else {
            return ROUTE_UNREACHABLE;
        };
        let Some(&byte) = buf.get(road_node >> 1) else {
            return ROUTE_UNREACHABLE;
        };
        if road_node & 1 == 0 {
            byte & 0x0F
        } else {
            byte >> 4
        }
    }

    ///Nearest standable patch center `(x, y)` within `max_r` patches.
    pub fn nearest_walkable(&self, x: f32, y: f32, max_r: i32) -> Option<(f32, f32)> {
        Self::nearest_matching(self.pw, self.ph, &self.patches, x, y, max_r, patch_walkable)
            .map(|i| (((i % self.pw) as f32 + 0.5) * 4.0, ((i / self.pw) as f32 + 0.5) * 4.0))
    }

    /// Coarse 16-tile building-density occlusion sum between `(ax, ay)` and `(bx, by)`.
    pub fn building_occlusion(&self, ax: f32, ay: f32, bx: f32, by: f32) -> f32 {
        let dist = math::length2(bx - ax, by - ay);
        if dist < 16.0 {
            return 0.0;
        }
        let steps = (dist * (1.0 / 16.0)).ceil().min(256.0) as i32;
        let step_len = dist / (steps as f32 * 16.0);
        let mut sum = 0.0f32;
        for k in 1..steps {
            let t = k as f32 / steps as f32;
            let ox = ((ax + (bx - ax) * t) * (1.0 / 16.0)) as isize;
            let oy = ((ay + (by - ay) * t) * (1.0 / 16.0)) as isize;
            if ox >= 0 && oy >= 0 && (ox as usize) < self.ow && (oy as usize) < self.oh {
                sum += self.occlusion[oy as usize * self.ow + ox as usize] as f32 * (1.0 / 255.0);
            }
        }
        sum * step_len
    }

    /// Serializes `WorldAtlas` to a versioned, CRC32-verified binary file (`KNOXWLD1`).
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.patches.len() * 2 + 4096);
        out.extend_from_slice(b"KNOXWLD1");
        let push_u32 = |b: &mut Vec<u8>, v: u32| b.extend_from_slice(&v.to_le_bytes());
        push_u32(&mut out, self.pw as u32);
        push_u32(&mut out, self.ph as u32);
        push_u32(&mut out, self.ow as u32);
        push_u32(&mut out, self.oh as u32);
        push_u32(&mut out, self.dw as u32);
        push_u32(&mut out, self.dh as u32);
        push_u32(&mut out, self.road_patch.len() as u32);
        push_u32(&mut out, self.pois.len() as u32);
        push_u32(&mut out, self.entries.len() as u32);
        out.extend_from_slice(&self.patches);
        for &rp in &self.road_patch {
            push_u32(&mut out, rp);
        }
        out.extend_from_slice(&self.occlusion);
        out.extend_from_slice(&self.density);
        out.extend_from_slice(&self.district);
        for p in &self.pois {
            out.extend_from_slice(&p.x.to_le_bytes());
            out.extend_from_slice(&p.y.to_le_bytes());
            out.extend_from_slice(&p.weight.to_le_bytes());
            out.extend_from_slice(&p.radius.to_le_bytes());
            out.push(p.district);
        }
        let rbytes = self.road_patch.len().div_ceil(2);
        for r in &self.routes {
            debug_assert_eq!(r.len(), rbytes);
            out.extend_from_slice(r);
        }
        for &(ex, ey) in &self.entries {
            out.extend_from_slice(&ex.to_le_bytes());
            out.extend_from_slice(&ey.to_le_bytes());
        }
        let crc = math::crc32(&out);
        out.extend_from_slice(&crc.to_le_bytes());
        out
    }

    pub fn from_bytes(b: &[u8]) -> Result<Self, String> {
        if b.len() < 48 || &b[..8] != b"KNOXWLD1" {
            return Err("not a KNOXWLD1 world cache".into());
        }
        let payload = &b[..b.len() - 4];
        let want_crc = u32::from_le_bytes([
            b[b.len() - 4],
            b[b.len() - 3],
            b[b.len() - 2],
            b[b.len() - 1],
        ]);
        if math::crc32(payload) != want_crc {
            return Err("KNOXWLD1 checksum mismatch".into());
        }
        let mut p = 8usize;
        let rd_u32 = |p: &mut usize| -> Result<u32, String> {
            let s = payload.get(*p..*p + 4).ok_or("truncated KNOXWLD1")?;
            *p += 4;
            Ok(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
        };
        let rd_f32 = |p: &mut usize| -> Result<f32, String> { Ok(f32::from_bits(rd_u32(p)?)) };

        let pw = rd_u32(&mut p)? as usize;
        let ph = rd_u32(&mut p)? as usize;
        let ow = rd_u32(&mut p)? as usize;
        let oh = rd_u32(&mut p)? as usize;
        let dw = rd_u32(&mut p)? as usize;
        let dh = rd_u32(&mut p)? as usize;
        let nroads = rd_u32(&mut p)? as usize;
        let npois = rd_u32(&mut p)? as usize;
        let nentries = rd_u32(&mut p)? as usize;

        let take = |p: &mut usize, n: usize| -> Result<&[u8], String> {
            let s = payload.get(*p..*p + n).ok_or("truncated KNOXWLD1 slice")?;
            *p += n;
            Ok(s)
        };

        let patches = take(&mut p, pw * ph)?.to_vec();
        let mut road_idx = vec![u32::MAX; pw * ph];
        let mut road_patch = Vec::with_capacity(nroads);
        for i in 0..nroads {
            let rp = rd_u32(&mut p)?;
            if (rp as usize) >= pw * ph {
                return Err("road_patch out of bounds".into());
            }
            road_idx[rp as usize] = i as u32;
            road_patch.push(rp);
        }
        let occlusion = take(&mut p, ow * oh)?.to_vec();
        let density = take(&mut p, dw * dh)?.to_vec();
        let district = take(&mut p, dw * dh)?.to_vec();

        let mut pois = Vec::with_capacity(npois);
        for _ in 0..npois {
            let x = rd_f32(&mut p)?;
            let y = rd_f32(&mut p)?;
            let weight = rd_f32(&mut p)?;
            let radius = rd_f32(&mut p)?;
            let d = *take(&mut p, 1)?.first().unwrap();
            pois.push(Poi {
                x,
                y,
                weight,
                radius,
                district: d,
            });
        }
        let rbytes = nroads.div_ceil(2);
        let mut routes = Vec::with_capacity(npois);
        for _ in 0..npois {
            routes.push(take(&mut p, rbytes)?.to_vec());
        }
        let mut entries = Vec::with_capacity(nentries);
        for _ in 0..nentries {
            entries.push((rd_f32(&mut p)?, rd_f32(&mut p)?));
        }
        if p != payload.len() {
            return Err("trailing bytes in KNOXWLD1".into());
        }
        Ok(WorldAtlas {
            pw,
            ph,
            patches,
            road_idx,
            road_patch,
            ow,
            oh,
            occlusion,
            dw,
            dh,
            density,
            district,
            pois,
            routes,
            entries,
        })
    }
}
