//! Fast bodies and thin walls (the physics release gate's row 5, 2026-11-30). Contacts are found once
//! a tick; before, only within `speculative_distance` (8 cm) of a body, so a small body faster than
//! about 8 cm a tick could pass a wall (a tile edge, no thickness) whole, and a car sank into one by
//! as far as it moved in the tick before being pushed back. Now each body's speculative contacts
//! reach as far as it can move toward the surface in the tick. Each with its control
//! (`speculative_motion` off).

use knox_box3d::*;
use knox_world::{ChunkStore, TILE_FLOOR, TILE_WALL_N};

const DT: f32 = 1.0 / 60.0;
const WALL_Y: f32 = 50.0;

/// A wall along y = 50 (the north edges of the tiles x 0 to 39 on row 50).
fn walled() -> ChunkStore {
    let mut chunks = ChunkStore::new(true);
    for x in 0..40 {
        chunks.set_tile_flags(x, 50, 0, TILE_FLOOR | TILE_WALL_N);
    }
    chunks
}

/// Throws a box of `half` extents at `speed` m/s north at the wall, its face `gap` m short of it;
/// returns (where its centre ends after 1 s, the deepest any part of it went past the wall). The gaps
/// below are chosen so that the last tick before the wall starts farther than 8 cm from it (where the
/// old contacts could not see it).
fn throw(half: Vec3, mass: f32, speed: f32, gap: f32, motion: bool) -> (f32, f32) {
    let chunks = walled();
    let mut w = Box3dWorld::with_terrain(4, 0, Terrain::flat(0.0));
    w.speculative_motion = motion;
    let b = w.spawn_body(Vec3::new(20.5, WALL_Y - half.y - gap, half.z + 0.3), Quat::from_yaw(0.0), mass, Shape3d::Box { half_extents: half }).unwrap() as usize;
    w.set_velocity(b, Vec3::new(0.0, speed, 0.0), Vec3::ZERO);
    let mut deepest = f32::NEG_INFINITY;
    for _ in 0..60 {
        w.step(DT, &chunks);
        deepest = deepest.max(w.pos[b].y + half.y - WALL_Y);
        if std::env::var("THIN_WALL_TRACE").is_ok() {
            println!("trace motion {motion} y {:.3} vy {:.2} z {:.3}", w.pos[b].y, w.lin_vel[b].y, w.pos[b].z);
        }
    }
    (w.pos[b].y, deepest)
}

/// A 20 cm box at 30 m/s (50 cm a tick) stops at the wall. Control: without the reach it passes it.
#[test]
fn a_small_fast_box_stops_at_a_thin_wall_and_without_the_reach_passes_it() {
    let half = Vec3::new(0.1, 0.1, 0.1);
    let (with, deep) = throw(half, 5.0, 30.0, 1.25, true);
    let (without, _) = throw(half, 5.0, 30.0, 1.25, false);
    println!("20 cm box at 30 m/s: centre ends at y {with:.3} (deepest past the wall {deep:.3} m); without the reach {without:.3}");
    assert!(with < WALL_Y, "it should stay on its side of the wall, ended at {with:.3}");
    assert!(deep < 0.02, "it should not sink into the wall, went {deep:.3} m past");
    assert!(without > WALL_Y, "the control (no reach) should pass the wall, ended at {without:.3}");
}

/// A car-sized box at 25 m/s (42 cm a tick) stops with its face at the wall. Control: without the
/// reach it sinks in by what is left of its last tick's travel (about 12 cm here) before the wall
/// pushes it back.
#[test]
fn a_car_at_speed_stops_at_the_wall_face_and_without_the_reach_sinks_in() {
    let half = Vec3::new(0.9, 2.3, 0.6);
    let (_, deep) = throw(half, 1100.0, 25.0, 1.13, true);
    let (_, deep_without) = throw(half, 1100.0, 25.0, 1.13, false);
    println!("car box at 25 m/s: deepest past the wall {deep:.3} m; without the reach {deep_without:.3} m");
    assert!(deep < 0.02, "it should stop at the wall's face, went {deep:.3} m past");
    assert!(deep_without > 0.08, "the control (no reach) should sink in, went {deep_without:.3} m");
}

/// The reach changes nothing at rest or moving slowly: a box sliding at 1 m/s along the floor ends
/// where it ends without the reach, to the bit.
#[test]
fn the_reach_changes_nothing_for_a_slow_body() {
    let run = |motion: bool| {
        let chunks = ChunkStore::new(true);
        let mut w = Box3dWorld::with_terrain(4, 0, Terrain::flat(0.0));
        w.speculative_motion = motion;
        let b = w.spawn_body(Vec3::new(10.5, 10.5, 0.25), Quat::from_yaw(0.3), 20.0, Shape3d::Box { half_extents: Vec3::new(0.3, 0.2, 0.25) }).unwrap() as usize;
        for _ in 0..30 {
            w.step(DT, &chunks);
        }
        w.set_velocity(b, Vec3::new(1.0, 0.0, 0.0), Vec3::ZERO);
        for _ in 0..120 {
            w.step(DT, &chunks);
        }
        (w.pos[b].x.to_bits(), w.pos[b].y.to_bits(), w.pos[b].z.to_bits())
    };
    let (a, b) = (run(true), run(false));
    println!("slow box: with {a:?}, without {b:?}");
    assert_eq!(a, b, "a slow body should not change");
}

/// The same for a body against a body: a 20 cm box at 30 m/s against a static plate 4 cm thick stops
/// at it. Control: without the reach it passes it.
#[test]
fn a_small_fast_box_stops_at_a_thin_plate_and_without_the_reach_passes_it() {
    let run = |motion: bool| {
        let chunks = ChunkStore::new(true);
        let mut w = Box3dWorld::with_terrain(4, 0, Terrain::flat(0.0));
        w.speculative_motion = motion;
        w.spawn_body(Vec3::new(20.5, 30.0, 1.0), Quat::from_yaw(0.0), 0.0, Shape3d::Box { half_extents: Vec3::new(2.0, 0.02, 1.0) }).unwrap();
        let half = Vec3::new(0.1, 0.1, 0.1);
        let b = w.spawn_body(Vec3::new(20.5, 30.0 - 0.02 - half.y - 1.25, 0.6), Quat::from_yaw(0.0), 5.0, Shape3d::Box { half_extents: half }).unwrap() as usize;
        w.set_velocity(b, Vec3::new(0.0, 30.0, 0.0), Vec3::ZERO);
        for _ in 0..60 {
            w.step(DT, &chunks);
        }
        w.pos[b].y
    };
    let (with, without) = (run(true), run(false));
    println!("20 cm box at 30 m/s against a 4 cm plate: ends at y {with:.3}; without the reach {without:.3}");
    assert!(with < 30.0, "it should stay on its side of the plate, ended at {with:.3}");
    assert!(without > 30.0, "the control (no reach) should pass the plate, ended at {without:.3}");
}
