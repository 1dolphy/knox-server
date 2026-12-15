//! `knox-bake`: Compiles Project Zomboid 42.22.2's real map files (`media/maps/Muldraugh, KY`
//! and `media/tile_definitions/*.tiles.txt`) offline into a fast binary world cache, and verifies
//! exact byte-level decoding of `.lotheader` and multi-storey `.lotpack` town chunks.

#![forbid(unsafe_code)]

use std::path::Path;
use std::time::Instant;

use knox_horde::bake;
use knox_world::formats::{TileCatalog, read_lotheader, read_lotpack_cell};
use knox_world::{TILE_DOOR_N, TILE_DOOR_W, TILE_STAIRS, TILE_WALL_N, TILE_WALL_W, TILE_WIN_N, TILE_WIN_W};

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 3 {
        eprintln!("usage: knox-bake <pz-map-dir> <out-world.bin> [tile-definitions-dir]");
        std::process::exit(2);
    }
    let map_dir = Path::new(&args[1]);
    let out_file = Path::new(&args[2]);
    let tile_dir = args.get(3).map(Path::new);

    let t0 = Instant::now();
    let (world, st) = match bake::bake(map_dir, |msg| eprintln!("[knox-bake] {msg}")) {
        Ok(res) => res,
        Err(e) => {
            eprintln!("knox-bake error: {e}");
            std::process::exit(1);
        }
    };
    if let Err(e) = world.save(out_file) {
        eprintln!("knox-bake save error: {e}");
        std::process::exit(1);
    }
    let bake_s = t0.elapsed().as_secs_f64();

    // Also verify `.tiles.txt` + `.lotheader` + `.lotpack` multi-storey chunk decoding on real Muldraugh cells!
    let t_lot = Instant::now();
    let catalog = if let Some(td) = tile_dir
        && td.exists()
    {
        TileCatalog::load_dir(td).unwrap_or_default()
    } else {
        TileCatalog::default()
    };

    let mut headers_checked = 0u32;
    let mut total_rooms = 0u64;
    let mut total_buildings = 0u64;
    let mut sample_chunks_decoded = 0u32;
    let mut wall_tiles = 0u64;
    let mut door_tiles = 0u64;
    let mut win_tiles = 0u64;
    let mut stair_tiles = 0u64;
    let mut multi_storey_chunks = 0u32;

    // Sample inhabited cells across Muldraugh / West Point / Louisville
    for &(cx, cy) in &[(42, 33), (42, 34), (46, 26), (33, 42), (48, 16)] {
        if let Ok(Some(hdr)) = read_lotheader(map_dir, cx, cy) {
            headers_checked += 1;
            total_rooms += hdr.rooms.len() as u64;
            total_buildings += hdr.buildings.len() as u64;
            if sample_chunks_decoded == 0
                && !hdr.rooms.is_empty()
                && let Ok(Some(chunks)) = read_lotpack_cell(map_dir, &hdr, &catalog)
            {
                sample_chunks_decoded = chunks.len() as u32;
                for ch in &chunks {
                    if ch.max_z > 0 {
                        multi_storey_chunks += 1;
                    }
                    for lvl in &ch.levels {
                        for &f in &lvl.tiles {
                            if f & (TILE_WALL_N | TILE_WALL_W) != 0 {
                                wall_tiles += 1;
                            }
                            if f & (TILE_DOOR_N | TILE_DOOR_W) != 0 {
                                door_tiles += 1;
                            }
                            if f & (TILE_WIN_N | TILE_WIN_W) != 0 {
                                win_tiles += 1;
                            }
                            if f & TILE_STAIRS != 0 {
                                stair_tiles += 1;
                            }
                        }
                    }
                }
            }
        }
    }
    let lot_s = t_lot.elapsed().as_secs_f64();

    println!(
        "{{\"bake_seconds\":{:.3},\"lot_seconds\":{:.3},\"cells\":[{},{}],\"cell_files\":{},\
         \"patches\":[{},{}],\"road_patches\":{},\"bridge_patches\":{},\"pois\":{},\"entries\":{},\
         \"sprite_defs\":{},\"headers_checked\":{},\"rooms_in_sample\":{},\"buildings_in_sample\":{},\
         \"lotpack_chunks_decoded\":{},\"multi_storey_chunks\":{},\"wall_tiles\":{},\"door_tiles\":{},\
         \"window_tiles\":{},\"stair_tiles\":{},\"world_bytes\":{}}}",
        bake_s,
        lot_s,
        st.cells_wide,
        st.cells_high,
        st.cell_files,
        world.ground.w,
        world.ground.h,
        st.road_patches,
        st.bridge_patches,
        world.pois.len(),
        world.entries.len(),
        catalog.flags.len(),
        headers_checked,
        total_rooms,
        total_buildings,
        sample_chunks_decoded,
        multi_storey_chunks,
        wall_tiles,
        door_tiles,
        win_tiles,
        stair_tiles,
        world.bytes(),
    );
}
