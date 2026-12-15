//! Turns the game's map files into a [`World`]: ground at 4 tiles, the road network, places,
//! districts. Offline, in a few seconds. Nothing of the game is stored in this repository: the
//! result is written wherever the caller says (the checks put it under `target/`).
//!
//! What each class of ground is decided from:
//!
//! - **off-limits** where the cell has no file or any square carries the border flag;
//! - **road / track** where a `highway` shape of the map screen covers at least 3 of the
//!   patch's 16 tile centres (primary, secondary and tertiary are roads; trails and railways
//!   are tracks);
//! - **bridge** where that is so and the patch also holds water (a water square, or the map
//!   screen's water shape), or has water within 32 tiles on both sides of the road;
//! - **water** where any square of the patch is water (so a bank is never walked on);
//! - **building** where at least half the squares are indoors;
//! - **forest** from the map screen's forest shapes and the Forest zones;
//! - otherwise open ground.

use std::path::Path;

use crate::ground::{self, Ground};
use crate::mapread::{self, Feature};
use crate::terrain::Terrain;
use crate::world::{self, Density, Poi, World};

#[derive(Debug, Default, Clone)]
pub struct BakeStats {
    pub cells_wide: i32,
    pub cells_high: i32,
    pub cell_files: u32,
    pub water_squares: u64,
    pub room_squares: u64,
    pub border_squares: u64,
    pub road_shapes: u32,
    pub track_shapes: u32,
    pub forest_shapes: u32,
    pub zones: u32,
    pub bridge_patches: u64,
    pub road_patches: u64,
    pub joined_corners: usize,
    pub class_share: [f64; 8],
}

const TAG_FOREST: u8 = 1;
const TAG_DEEP: u8 = 2;
const TAG_FARM: u8 = 3;
const TAG_TOWN: u8 = 4;
const TAG_TRAILERS: u8 = 5;
const TAG_INSTITUTION: u8 = 6;

/// Zombie-zone names of the game that mark an institution: a place the game itself fills
/// more densely than a street of houses.
const INSTITUTIONS: [&str; 9] = ["Army", "Prison", "Police", "SecretLab", "FireDept", "Doctor", "School", "University", "Survivalist"];

pub fn bake(map_dir: &Path, mut log: impl FnMut(&str)) -> Result<(World, BakeStats), String> {
    let mut st = BakeStats::default();
    let ((cw, ch), features) = mapread::read_worldmap(&map_dir.join("worldmap.xml.bin"))?;
    (st.cells_wide, st.cells_high) = (cw, ch);
    let (tiles_w, tiles_h) = (cw * 256, ch * 256);
    let (fw, fh) = ((cw * 64) as usize, (ch * 64) as usize);
    log(&format!("map of {cw} x {ch} cells, {} shapes on the map screen", features.len()));

    // 1. squares: water, indoors, border, per patch of 4 x 4; and indoors per 16 x 16 for sound
    let mut water = vec![0u8; fw * fh];
    let mut room = vec![0u8; fw * fh];
    let mut void = vec![true; fw * fh];
    let (tw, th) = ((cw * 16) as usize, (ch * 16) as usize);
    let mut built = vec![0u16; tw * th];
    for cy in 0..ch {
        for cx in 0..cw {
            let Some(sq) = mapread::read_chunkdata(map_dir, cx, cy)? else { continue };
            st.cell_files += 1;
            for ly in 0..256usize {
                let (fy, ty) = (cy as usize * 64 + ly / 4, cy as usize * 16 + ly / 16);
                for lx in 0..256usize {
                    let v = sq[ly * 256 + lx];
                    let f = fy * fw + cx as usize * 64 + lx / 4;
                    if lx % 4 == 0 && ly % 4 == 0 {
                        void[f] = false;
                    }
                    if v == 0 {
                        continue;
                    }
                    if v & mapread::SQ_WATER != 0 {
                        water[f] += 1;
                        st.water_squares += 1;
                    }
                    if v & mapread::SQ_ROOM != 0 {
                        room[f] += 1;
                        built[ty * tw + cx as usize * 16 + lx / 16] += 1;
                        st.room_squares += 1;
                    }
                    if v & mapread::SQ_BORDER != 0 {
                        water[f] |= 0x80; // marks the patch off-limits below
                        st.border_squares += 1;
                    }
                }
            }
        }
    }
    log(&format!("{} cell files: {} water squares, {} indoor squares", st.cell_files, st.water_squares, st.room_squares));

    // 2. the map screen's shapes: roads, tracks, water
    let mut road = vec![0u8; fw * fh];
    let mut track = vec![0u8; fw * fh];
    let mut shape_water = vec![false; fw * fh];
    let mut xs = Vec::new();
    let add = |grid: &mut [u8], row: i32, c0: i32, c1: i32| {
        let base = (row / 4) as usize * fw;
        for f in c0 / 4..=c1 / 4 {
            let n = ((f * 4 + 3).min(c1) - (f * 4).max(c0) + 1) as u8;
            grid[base + f as usize] = grid[base + f as usize].saturating_add(n);
        }
    };
    let stamp = |grid: &mut [u8], f: &Feature| {
        // a line: every patch within a tile of it counts as covered
        for ring in &f.rings {
            for seg in ring.windows(2) {
                let (a, b) = (seg[0], seg[1]);
                let steps = ((b.0 - a.0).hypot(b.1 - a.1) * 2.0).ceil().max(1.0) as i32;
                for k in 0..=steps {
                    let t = k as f32 / steps as f32;
                    let (x, y) = (a.0 + (b.0 - a.0) * t, a.1 + (b.1 - a.1) * t);
                    for (ox, oy) in [(0.0, 0.0), (1.0, 0.0), (-1.0, 0.0), (0.0, 1.0), (0.0, -1.0)] {
                        let (px, py) = (((x + ox) / 4.0).floor() as i32, ((y + oy) / 4.0).floor() as i32);
                        if px >= 0 && py >= 0 && px < fw as i32 && py < fh as i32 {
                            grid[py as usize * fw + px as usize] = 16;
                        }
                    }
                }
            }
        }
    };
    for f in &features {
        // a railway is a track too: open, level, and it leads somewhere
        if let Some(rank) = f.prop("highway").or(f.prop("railway").map(|_| "trail")) {
            let grid = if rank == "trail" { &mut track } else { &mut road };
            if rank == "trail" { st.track_shapes += 1 } else { st.road_shapes += 1 }
            if f.geometry == "Polygon" {
                mapread::fill_polygon(&f.rings, 1.0, tiles_w, tiles_h, &mut xs, |row, c0, c1| add(grid, row, c0, c1));
            } else if f.geometry == "LineString" {
                stamp(grid, f);
            }
        } else if f.prop("water").is_some() && f.geometry == "Polygon" {
            mapread::fill_polygon(&f.rings, 1.0, tiles_w, tiles_h, &mut xs, |row, c0, c1| {
                for c in c0 / 4..=c1 / 4 {
                    shape_water[(row / 4) as usize * fw + c as usize] = true;
                }
            });
        }
    }
    log(&format!("{} road shapes, {} track shapes", st.road_shapes, st.track_shapes));

    // 3. forest: the map screen's forest file, and the map's Forest zones
    let mut tag = vec![0u8; fw * fh];
    let mut forest = vec![false; fw * fh];
    let mut mark_forest = |f: &Feature, st: &mut BakeStats, xs: &mut Vec<f32>| {
        if f.geometry == "Polygon" && matches!(f.prop("natural"), Some("forest") | Some("wood")) {
            st.forest_shapes += 1;
            mapread::fill_polygon(&f.rings, 4.0, fw as i32, fh as i32, xs, |row, c0, c1| forest[row as usize * fw + c0 as usize..=row as usize * fw + c1 as usize].fill(true));
        }
    };
    for f in &features {
        mark_forest(f, &mut st, &mut xs);
    }
    let forest_file = map_dir.join("worldmap-forest.xml.bin");
    if forest_file.exists() {
        for f in &mapread::read_worldmap(&forest_file)?.1 {
            mark_forest(f, &mut st, &mut xs);
        }
    }
    let zones_file = map_dir.join("objects.lua");
    if zones_file.exists() {
        for z in mapread::read_zones(&zones_file)? {
            let t = match z.kind.as_str() {
                "Forest" => TAG_FOREST,
                "DeepForest" => TAG_DEEP,
                "FarmLand" | "Farm" | "Ranch" => TAG_FARM,
                "TownZone" => TAG_TOWN,
                "TrailerPark" => TAG_TRAILERS,
                "ZombiesType" if INSTITUTIONS.contains(&z.name.as_str()) => TAG_INSTITUTION,
                _ => continue,
            };
            st.zones += 1;
            mapread::fill_polygon(std::slice::from_ref(&z.ring), 4.0, fw as i32, fh as i32, &mut xs, |row, c0, c1| {
                for v in &mut tag[row as usize * fw + c0 as usize..=row as usize * fw + c1 as usize] {
                    *v = (*v).max(t);
                }
            });
        }
    }
    log(&format!("{} forest shapes, {} zones", st.forest_shapes, st.zones));

    // 4. classes
    let mut g = Ground::new(0, 0, fw, fh, 4.0);
    for i in 0..fw * fh {
        let wet = water[i] & 0x7F > 0;
        let class = if void[i] || water[i] & 0x80 != 0 {
            ground::VOID
        } else if road[i] >= 3 || track[i] >= 3 {
            if wet || shape_water[i] {
                ground::BRIDGE
            } else if road[i] >= 3 {
                ground::ROAD
            } else {
                ground::TRACK
            }
        } else if wet {
            ground::WATER
        } else if room[i] >= 8 {
            ground::BUILDING
        } else if forest[i] || tag[i] == TAG_FOREST || tag[i] == TAG_DEEP {
            ground::FOREST
        } else {
            ground::OPEN
        };
        g.cells[i] = class | ground::NO_DIR << 3;
    }
    // a road with water on both sides of it is a bridge, whatever the squares under its deck say
    let mut decks = Vec::new();
    for i in 0..fw * fh {
        if !matches!(g.cells[i] & 7, ground::ROAD | ground::TRACK) {
            continue;
        }
        let (cx, cy) = ((i % fw) as i32, (i / fw) as i32);
        let water_beyond = |sx: i32, sy: i32| -> bool {
            for k in 1..=8 {
                let (x, y) = (cx + sx * k, cy + sy * k);
                if x < 0 || y < 0 || x >= fw as i32 || y >= fh as i32 {
                    return false;
                }
                let class = g.cells[y as usize * fw + x as usize] & 7;
                if class == ground::WATER {
                    return true;
                }
                if !ground::roadlike(class) {
                    return false;
                }
            }
            false
        };
        if [(1, 0), (0, 1), (1, 1), (1, -1)].iter().any(|(dx, dy)| water_beyond(*dx, *dy) && water_beyond(-dx, -dy)) {
            decks.push(i);
        }
    }
    for i in decks {
        g.cells[i] = g.cells[i] & !7 | ground::BRIDGE;
    }
    st.joined_corners = g.connect_roads();
    g.finish();
    st.class_share = g.census();
    st.bridge_patches = g.cells.iter().filter(|c| *c & 7 == ground::BRIDGE).count() as u64;
    st.road_patches = g.cells.iter().filter(|c| ground::roadlike(*c & 7)).count() as u64;
    log(&format!("ground: {} road patches of which {} bridge, {} corners joined", st.road_patches, st.bridge_patches, st.joined_corners));

    // 5. sound terrain: share of each 16 x 16 tiles that is indoors
    let terrain = Terrain { x0: 0, y0: 0, w: tw, h: th, cell: 16.0, cells: built.iter().map(|b| ((*b).min(256) as f32 / 256.0 * 255.0).round() as u8).collect() };

    // 6. districts of 64 tiles: how inhabited, and what kind
    let (bw, bh) = ((cw * 4) as usize, (ch * 4) as usize);
    let mut value = vec![0f32; bw * bh];
    let mut mass = vec![0f32; bw * bh];
    let mut kind = vec![world::KIND_WILD; bw * bh];
    for by in 0..bh {
        for bx in 0..bw {
            let (mut rooms, mut area, mut tags, mut walk) = (0f32, 0f32, [0u32; 7], 0u32);
            for fy in by * 16..by * 16 + 16 {
                for fx in bx * 16..bx * 16 + 16 {
                    let i = fy * fw + fx;
                    let class = g.cells[i] & 7;
                    tags[tag[i] as usize] += 1;
                    rooms += room[i] as f32 * if tag[i] == TAG_INSTITUTION { 2.0 } else { 1.0 };
                    if ground::walkable(class) {
                        walk += 1;
                        area += match tag[i] {
                            TAG_TOWN => 2.0,
                            TAG_TRAILERS => 3.0,
                            TAG_INSTITUTION => 3.0,
                            TAG_FARM => 0.15,
                            TAG_DEEP => 0.01,
                            TAG_FOREST => 0.03,
                            _ if class == ground::FOREST => 0.03,
                            _ => 0.1,
                        };
                    }
                }
            }
            let b = by * bw + bx;
            mass[b] = rooms;
            value[b] = if walk == 0 { 0.0 } else { rooms + area };
            kind[b] = if tags[TAG_INSTITUTION as usize] > 0 && rooms > 0.0 {
                world::KIND_INSTITUTION
            } else if tags[TAG_TRAILERS as usize] >= 32 {
                world::KIND_TRAILERS
            } else if tags[TAG_TOWN as usize] >= 64 || rooms >= 400.0 {
                world::KIND_TOWN
            } else if tags[TAG_FARM as usize] >= 128 {
                world::KIND_FARM
            } else if tags[TAG_FOREST as usize] + tags[TAG_DEEP as usize] >= 128 {
                world::KIND_FOREST
            } else {
                world::KIND_WILD
            };
        }
    }
    let top = value.iter().cloned().fold(1.0f32, f32::max);
    // stored as a square root so a byte spans city blocks and empty fields alike
    let density = Density { bw, bh, cell: 64.0, weight: value.iter().map(|v| if *v <= 0.0 { 0 } else { ((v / top).sqrt() * 255.0).round().clamp(1.0, 255.0) as u8 }).collect(), kind: kind.clone() };

    // 7. places: the densest neighbourhoods, anchored on the nearest road, none closer than
    //    320 tiles to a denser one
    let smooth = |m: &[f32], bx: usize, by: usize| -> f32 {
        let mut s = 0.0;
        for y in by.saturating_sub(1)..(by + 2).min(bh) {
            for x in bx.saturating_sub(1)..(bx + 2).min(bw) {
                s += m[y * bw + x];
            }
        }
        s
    };
    let mut score: Vec<f32> = (0..bw * bh).map(|b| smooth(&mass, b % bw, b / bw)).collect();
    let best = score.iter().cloned().fold(1.0f32, f32::max);
    let mut pois = Vec::new();
    while pois.len() < crate::MAX_STATIC_POIS {
        let (mut at, mut s) = (0, 0.0);
        for (b, v) in score.iter().enumerate() {
            if *v > s {
                (at, s) = (b, *v);
            }
        }
        if s < 600.0 {
            break;
        }
        let (bx, by) = (at % bw, at / bw);
        for y in by.saturating_sub(5)..(by + 6).min(bh) {
            for x in bx.saturating_sub(5)..(bx + 6).min(bw) {
                score[y * bw + x] = 0.0;
            }
        }
        let (px, py) = ((bx as f32 + 0.5) * 64.0, (by as f32 + 0.5) * 64.0);
        let anchor = g.nearest(px, py, 40, |i| ground::roadlike(g.cells[i] & 7)).or_else(|| g.nearest(px, py, 40, |i| ground::walkable(g.cells[i] & 7)));
        let Some(anchor) = anchor else { continue };
        let (ax, ay) = g.centre(anchor);
        pois.push(Poi { x: ax, y: ay, weight: (s / best).sqrt(), radius: 128.0, kind: kind[at] });
    }

    // 8. entries: roads that touch the edge of the map, none within 200 tiles of another
    let mut entries: Vec<(f32, f32)> = Vec::new();
    for i in 0..fw * fh {
        if !matches!(g.cells[i] & 7, ground::ROAD | ground::BRIDGE) {
            continue;
        }
        let (cx, cy) = ((i % fw) as i32, (i / fw) as i32);
        let edge = [(2, 0), (-2, 0), (0, 2), (0, -2)].iter().any(|(dx, dy)| {
            let (x, y) = (cx + dx, cy + dy);
            x < 0 || y < 0 || x >= fw as i32 || y >= fh as i32 || g.cells[y as usize * fw + x as usize] & 7 == ground::VOID
        });
        if edge {
            let p = g.centre(i);
            if entries.len() < crate::MAX_ENTRIES && entries.iter().all(|e| (e.0 - p.0).hypot(e.1 - p.1) >= 200.0) {
                entries.push(p);
            }
        }
    }
    log(&format!("{} places, {} entries", pois.len(), entries.len()));
    Ok((World::assemble(g, terrain, pois, density, entries), st))
}
