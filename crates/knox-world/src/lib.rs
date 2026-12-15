//! `knox-world`: Project Zomboid 42.22.2 map readers, offline map compiler (`WorldAtlas`),
//! cache-aligned multi-storey `8x8` chunks (`ChunkStore`), and exact DDA raycasting (`los`).

#![forbid(unsafe_code)]

pub mod acoustics;
pub mod atlas;
pub mod chunk;
pub mod formats;
pub mod los;
pub mod math;

pub use acoustics::{AcousticRoute, CORNER_CLEARANCE, DiffractionGraph, SPEED_OF_SOUND_MPS};

pub use atlas::{
    BakeReport, DIRS8, DISTRICT_FARM, DISTRICT_FOREST, DISTRICT_INSTITUTION, DISTRICT_TOWN,
    DISTRICT_TRAILERS, DISTRICT_WILD, PATCH_BRIDGE, PATCH_BUILDING, PATCH_FOREST, PATCH_OPEN,
    PATCH_ROAD, PATCH_SIZE, PATCH_TRACK, PATCH_VOID, PATCH_WATER, Poi, ROUTE_GOAL,
    ROUTE_UNREACHABLE, WorldAtlas, patch_roadlike, patch_speed_factor, patch_walkable,
};
pub use chunk::{
    CELL_DIM, CHUNK_DIM, CHUNK_TILES, CHUNKS_PER_CELL, Chunk, ChunkLevel, ChunkStore, EdgeHealth,
    EdgeKey, TILE_BREACHED_N, TILE_BREACHED_W, TILE_DOOR_N, TILE_DOOR_OPEN_N, TILE_DOOR_OPEN_W,
    TILE_DOOR_W, TILE_FLOOR, TILE_INDOOR, TILE_ROOF, TILE_SOLID, TILE_STAIRS, TILE_WALL_N,
    TILE_WALL_W, TILE_WATER, TILE_WIN_N, TILE_WIN_W, edge_blocks_move_n, edge_blocks_move_w,
    edge_blocks_sight_n, edge_blocks_sight_w, pack_chunk_key, tile_walkable, unpack_chunk_key,
};
pub use los::{RayMode, has_line_of_sight, ray_crossings};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunk_rle_round_trips_and_detects_corruption() {
        let mut ch = Chunk::new(-12, 34, -1, 2);
        ch.level_mut(0).unwrap().set(3, 4, TILE_FLOOR | TILE_WALL_N | TILE_DOOR_W);
        ch.level_mut(1).unwrap().set(7, 7, TILE_FLOOR | TILE_STAIRS | TILE_INDOOR);

        let mut buf = Vec::new();
        ChunkStore::encode_chunk_rle(&ch, &mut buf);
        let (decoded, used) = ChunkStore::decode_chunk_rle(&buf).unwrap();
        assert_eq!(used, buf.len());
        assert_eq!(decoded, ch);

        // Negative control: truncating 1 byte must fail decoding
        assert!(ChunkStore::decode_chunk_rle(&buf[..buf.len() - 1]).is_err());
    }

    #[test]
    fn los_respects_walls_doors_windows_and_corner_grazing() {
        let mut store = ChunkStore::new(true);
        // Wall on North edge of (5, 5, 0): separates (5, 4) from (5, 5)
        store.set_tile_flags(5, 5, 0, TILE_FLOOR | TILE_WALL_N);
        assert!(!has_line_of_sight(&store, (5.5, 4.5), (5.5, 5.5), 0));
        // Control: parallel ray next to the wall is clear
        assert!(has_line_of_sight(&store, (4.5, 4.5), (4.5, 5.5), 0));
        // Corner grazing past tip (5.0, 5.0) from (4.5, 4.5) to (5.5, 5.5) takes open side
        assert!(has_line_of_sight(&store, (4.5, 4.5), (5.5, 5.5), 0));

        // Window blocks physical movement, but allows visual sight!
        store.set_tile_flags(8, 8, 0, TILE_FLOOR | TILE_WIN_N);
        assert!(has_line_of_sight(&store, (8.5, 7.5), (8.5, 8.5), 0));
        assert!(!store.can_step_tile(8, 7, 8, 8, 0));

        // Thumping the window until breached opens physical passage
        assert!(!store.damage_edge(8, 8, 0, true, 50));
        assert!(store.damage_edge(8, 8, 0, true, 50));
        assert!(store.can_step_tile(8, 7, 8, 8, 0));
    }

    #[test]
    fn synthetic_atlas_routes_across_bridges_and_round_trips_crc() {
        let atlas = WorldAtlas::synthetic(1024, 1024);
        assert!(!atlas.pois.is_empty());
        assert!(!atlas.road_patch.is_empty());
        let bytes = atlas.to_bytes();
        let loaded = WorldAtlas::from_bytes(&bytes).unwrap();
        assert_eq!(loaded.patches, atlas.patches);
        assert_eq!(loaded.routes, atlas.routes);

        // Negative control: flipping 1 bit must fail CRC check
        let mut bad = bytes.clone();
        bad[20] ^= 1;
        assert!(WorldAtlas::from_bytes(&bad).is_err());
    }

    #[test]
    fn corner_diffraction_routes_through_open_doorway_and_rejects_sealed_room() {
        let mut store = ChunkStore::new(true);
        // Build a 6x6 room [10..16, 10..16] with ONE open doorway on the East wall at (16, 14)
        // `set_tile_flags` replaces a tile's flags, so walls are OR-ed onto what is already there:
        // the corner tile (10, 10) carries both its north and its west wall.
        let add = |store: &mut ChunkStore, x: i32, y: i32, bits: u16| {
            let f = store.tile_flags(x, y, 0);
            store.set_tile_flags(x, y, 0, f | bits);
        };
        for x in 10..16 {
            add(&mut store, x, 10, TILE_FLOOR | TILE_WALL_N);
            add(&mut store, x, 16, TILE_FLOOR | TILE_WALL_N);
        }
        for y in 10..16 {
            add(&mut store, 10, y, TILE_FLOOR | TILE_WALL_W);
            let east_bits = if y == 14 {
                TILE_FLOOR | TILE_DOOR_W // closed door initially!
            } else {
                TILE_FLOOR | TILE_WALL_W
            };
            add(&mut store, 16, y, east_bits);
        }
        assert_eq!(store.tile_flags(10, 10, 0) & (TILE_WALL_N | TILE_WALL_W), TILE_WALL_N | TILE_WALL_W);

        // Negative control: while East door at (16, 14) is CLOSED, room is sealed (`query` == None)!
        let mut closed_graph = DiffractionGraph::build(&store, 8, 8, 12, 12, 0, 24.0);
        assert!(closed_graph.query(&store, (12.5, 12.5), (17.5, 11.5), 500.0).is_none());

        // Open the door at (16, 14) -> sound diffracts out the East doorway around to (17.5, 11.5)!
        assert!(store.toggle_door(16, 14, 0, false));
        let mut open_graph = DiffractionGraph::build(&store, 8, 8, 12, 12, 0, 24.0);
        let route = open_graph
            .query(&store, (12.5, 12.5), (17.5, 11.5), 500.0)
            .expect("open doorway must carry diffracted sound");
        assert!(route.bends >= 1);
        assert!(route.true_length > route.straight_length);
        assert!(route.diffraction_loss_db > 5.0);
        // Listener at (17.5, 11.5) hears sound arriving from South-West (+Y towards doorway y=14), NOT straight West!
        assert!(route.arrival_xy.1 > 0.5, "arrival must point toward doorway y=14: {:?}", route.arrival_xy);
    }

    #[test]
    fn kurze_anderson_ratio_is_exact_and_the_old_approximation_is_not() {
        use crate::acoustics::x_over_tanh;
        for k in 0..400 {
            let x = k as f64 * 0.025;
            let exact = if x == 0.0 { 1.0 } else { x / x.tanh() };
            let got = x_over_tanh(x as f32) as f64;
            assert!((got - exact).abs() / exact < 2e-5, "x={x}: {got} vs {exact}");
        }
        // Control: the approximation it replaced, sqrt(1 + x^2), is 7.7% off at x = 1 (0.64 dB).
        let old = (1.0f64 + 1.0).sqrt();
        let exact = 1.0 / 1.0f64.tanh();
        assert!((old - exact).abs() / exact > 0.07);
    }

    #[test]
    fn chunk_store_matches_a_reference_map_through_growth_and_rehash() {
        use std::collections::HashMap;
        // Same operations on the open-addressed store and on a std HashMap model.
        let mut store = ChunkStore::new(false);
        let mut model: HashMap<(i32, i32, i32), u16> = HashMap::new();
        let mut s = 0xC0FFEE_u64;
        for step in 0..20_000u32 {
            s = math::mix64(s);
            let tx = (s % 4096) as i32 - 2048;
            let ty = ((s >> 16) % 4096) as i32 - 2048;
            let z = ((s >> 32) % 3) as i32;
            let f = (s >> 40) as u16 | TILE_FLOOR;
            store.set_tile_flags(tx, ty, z, f);
            model.insert((tx, ty, z), f);
            if step % 997 == 0 {
                for (&(x, y, zz), &v) in &model {
                    assert_eq!(store.tile_flags(x, y, zz), v, "after {step} writes at ({x},{y},{zz})");
                }
            }
        }
        assert!(store.len() > 10_000, "grew well past the initial 64-chunk table: {}", store.len());
        for (&(x, y, zz), &v) in &model {
            assert_eq!(store.tile_flags(x, y, zz), v);
        }
        // Unwritten tiles read as nothing (default ground closed), as the derived default did.
        assert_eq!(ChunkStore::default().tile_flags(5, 5, 0), 0);
        assert!(!ChunkStore::default().default_ground_open());
        assert_eq!(ChunkStore::new(true).tile_flags(5, 5, 0), TILE_FLOOR);
        // Iteration order is insertion order: two stores built the same way list chunks identically.
        let mut a = ChunkStore::new(true);
        let mut b = ChunkStore::new(true);
        for k in 0..500 {
            a.set_tile_flags(k * 37 % 800, k * 91 % 800, 0, TILE_FLOOR);
            b.set_tile_flags(k * 37 % 800, k * 91 % 800, 0, TILE_FLOOR);
        }
        let ka: Vec<(i32, i32)> = a.chunks_iter().map(|c| (c.cx, c.cy)).collect();
        let kb: Vec<(i32, i32)> = b.chunks_iter().map(|c| (c.cx, c.cy)).collect();
        assert_eq!(ka, kb);
        // Control: the same comparison catches one planted difference.
        let (&(px, py, pz), &pv) = model.iter().next().unwrap();
        store.set_tile_flags(px, py, pz, pv ^ TILE_WALL_N);
        let mismatches = model.iter().filter(|&(&(x, y, zz), &v)| store.tile_flags(x, y, zz) != v).count();
        assert_eq!(mismatches, 1, "[control] the comparison sees the planted change");
    }

    #[test]
    fn damaged_edges_are_listed_in_key_order() {
        let mut store = ChunkStore::new(true);
        for &(x, y) in &[(9, 3), (1, 7), (5, 5), (2, 2), (8, 1)] {
            store.set_tile_flags(x, y, 0, TILE_FLOOR | TILE_WALL_N);
            assert!(!store.damage_edge(x, y, 0, true, 1));
        }
        let keys: Vec<_> = store.edges_iter().map(|(k, _)| *k).collect();
        let mut sorted = keys.clone();
        sorted.sort();
        assert_eq!(keys, sorted, "snapshot order is deterministic");
        assert_eq!(keys.len(), 5);
    }

    #[test]
    fn exp2_det_is_accurate_to_f32() {
        let mut worst = 0.0f64;
        for k in -20_000..20_000 {
            let x = k as f32 * 0.003_1;
            let got = math::exp2_det(x) as f64;
            let exact = (x as f64).exp2();
            worst = worst.max((got - exact).abs() / exact);
        }
        assert!(worst < 1e-6, "max relative error {worst:e}");
        // Control: the series it replaced (Taylor on [0, 1)) was 7.5e-4 off at f -> 1.
        let f = 0.999f64;
        // The old coefficients, kept exactly (0.693_147_2 is the old series' own, not f64 LN_2).
        #[allow(clippy::approx_constant)]
        let old = 1.0 + f * (0.693_147_2 + f * (0.240_226_5 + f * (0.055_504_11 + f * 0.009_618_129)));
        assert!((old - f.exp2()).abs() / f.exp2() > 5e-4);
    }
}
