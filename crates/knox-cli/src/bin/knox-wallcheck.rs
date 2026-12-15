//! `knox-wallcheck`: did Knox's zombies walk through the real map's walls?
//!
//!   knox-wallcheck <map dir> <tile_definitions dir> <knox_zombies.log>
//!
//! Reads knox-ferric's Knox-zombie log (`seq unix_ms id x y z state`, game tile coordinates),
//! loads the real map's chunks around every logged position (`.lotheader`/`.lotpack`, read only),
//! and follows each zombie from one snapshot to the next. A step into another tile that Knox's
//! own movement rule refuses (`ChunkStore::can_step_tile`: a wall, closed door or window edge, or
//! a tile that is not walkable) is a crossing. Crossings through a door or window edge are counted
//! apart: Knox's zombies thump those and may break them (the game's own map files have them
//! closed). A position on a solid or unwalkable tile is counted too. Prints the counts and the
//! first examples; exit 0 when there is no crossing through a wall or solid tile and no position
//! on an unwalkable tile.

use std::collections::BTreeMap;
use std::path::Path;

use knox_world::ChunkStore;
use knox_world::formats::{TileCatalog, load_map_window};

/// What lies on the edge a step crosses: walls are on a tile's north (`_N`) or west (`_W`) edge.
fn edge_kind(from: u16, to: u16, dx: i32, dy: i32) -> String {
    use knox_world::{TILE_DOOR_N, TILE_DOOR_W, TILE_SOLID, TILE_WALL_N, TILE_WALL_W, TILE_WIN_N, TILE_WIN_W};
    // Moving east or south, the crossed edge belongs to the destination tile; west or north, to the source.
    let (w, n) = (if dx > 0 { to } else { from }, if dy > 0 { to } else { from });
    let mut k = Vec::new();
    if dx != 0 {
        if w & TILE_DOOR_W != 0 { k.push("door W") } else if w & TILE_WIN_W != 0 { k.push("window W") } else if w & TILE_WALL_W != 0 { k.push("wall W") }
    }
    if dy != 0 {
        if n & TILE_DOOR_N != 0 { k.push("door N") } else if n & TILE_WIN_N != 0 { k.push("window N") } else if n & TILE_WALL_N != 0 { k.push("wall N") }
    }
    if to & TILE_SOLID != 0 { k.push("solid tile") }
    if k.is_empty() { "nothing on the edge: unwalkable tile".into() } else { k.join(", ") }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() != 4 {
        eprintln!("usage: knox-wallcheck <map dir> <tile_definitions dir> <knox_zombies.log>");
        std::process::exit(2);
    }
    let text = std::fs::read_to_string(&args[3]).unwrap_or_else(|e| panic!("{}: {e}", args[3]));
    // id -> (seq, x, y, z)
    let mut paths: BTreeMap<u32, Vec<(u32, f32, f32, i32)>> = BTreeMap::new();
    let (mut x0, mut y0, mut x1, mut y1) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
    for line in text.lines() {
        let p: Vec<&str> = line.split_whitespace().collect();
        if p.len() != 7 {
            continue;
        }
        let (Ok(seq), Ok(id), Ok(x), Ok(y), Ok(z)) = (p[0].parse::<u32>(), p[2].parse::<u32>(), p[3].parse::<f32>(), p[4].parse::<f32>(), p[5].parse::<i32>()) else {
            continue;
        };
        paths.entry(id).or_default().push((seq, x, y, z));
        (x0, y0, x1, y1) = (x0.min(x), y0.min(y), x1.max(x), y1.max(y));
    }
    if paths.is_empty() {
        eprintln!("no positions in {}", args[3]);
        std::process::exit(2);
    }
    let t = std::time::Instant::now();
    let catalog = TileCatalog::load_dir(Path::new(&args[2])).unwrap_or_else(|e| panic!("tile definitions: {e}"));
    let (tx0, ty0) = (x0.floor() as i32 - 16, y0.floor() as i32 - 16);
    let (w, h) = (x1.ceil() as i32 + 16 - tx0, y1.ceil() as i32 + 16 - ty0);
    let chunks = load_map_window(Path::new(&args[1]), &catalog, tx0, ty0, w, h).unwrap_or_else(|e| panic!("map: {e}"));
    let n_chunks = chunks.len();
    let mut store = ChunkStore::new(true);
    for c in chunks {
        store.insert(c);
    }
    println!("map window {w}x{h} tiles at ({tx0},{ty0}): {n_chunks} chunks, loaded in {:.0} ms", t.elapsed().as_secs_f64() * 1000.0);
    let (mut steps, mut tile_changes, mut crossings, mut openings, mut bad_tiles, mut positions) = (0u64, 0u64, 0u64, 0u64, 0u64, 0u64);
    let mut examples = Vec::new();
    for (id, path) in &paths {
        for (k, &(seq, x, y, z)) in path.iter().enumerate() {
            positions += 1;
            let (tx, ty) = (x.floor() as i32, y.floor() as i32);
            if !knox_world::tile_walkable(store.tile_flags(tx, ty, z)) {
                bad_tiles += 1;
            }
            if k == 0 || path[k - 1].0 + 1 != seq {
                continue;
            }
            steps += 1;
            let (_, px, py, pz) = path[k - 1];
            let (ptx, pty) = (px.floor() as i32, py.floor() as i32);
            if (ptx, pty) != (tx, ty) && pz == z {
                tile_changes += 1;
                if (tx - ptx).abs() > 1 || (ty - pty).abs() > 1 || !store.can_step_tile(ptx, pty, tx, ty, z) {
                    let kind = edge_kind(store.tile_flags(ptx, pty, z), store.tile_flags(tx, ty, z), tx - ptx, ty - pty);
                    if (kind.starts_with("door") || kind.starts_with("window")) && !kind.contains("wall") && !kind.contains("solid") {
                        openings += 1;
                    } else {
                        crossings += 1;
                    }
                    if examples.len() < 8 {
                        examples.push(format!(
                            "zombie {id} seq {seq}: ({px:.2},{py:.2}) -> ({x:.2},{y:.2}) z {z}; tile flags {:#06x} -> {:#06x} ({})",
                            store.tile_flags(ptx, pty, z),
                            store.tile_flags(tx, ty, z),
                            edge_kind(store.tile_flags(ptx, pty, z), store.tile_flags(tx, ty, z), tx - ptx, ty - pty)
                        ));
                    }
                }
            }
        }
    }
    println!("zombies {}, positions {positions}, consecutive steps {steps}, tile changes {tile_changes}", paths.len());
    println!("wall crossings {crossings}, through doors or windows {openings}, positions on unwalkable tiles {bad_tiles}");
    for e in &examples {
        println!("  {e}");
    }
    std::process::exit(if crossings == 0 && bad_tiles == 0 { 0 } else { 1 });
}
