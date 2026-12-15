//! Bullet's raycast-vehicle suspension form (`BulletSuspension`, 2026-11-30): the whole chassis mass on
//! each wheel, compression and relaxation damping apart, the travel stop, the force cap. The game's
//! CarNormal dropped 0.5 m bottoms out (its chassis 0.006 above its centre's floor at the lowest, the
//! car probe's series 20261130T0835Z), which knox's corner spring never did (0.18). Each claim with
//! its control.

use knox_box3d::*;
use knox_world::ChunkStore;

const DT: f32 = 0.01;
const MASS: f32 = 1107.0;

fn car(world: &mut Box3dWorld, bullet: Option<BulletSuspension>) -> usize {
    let body = world
        .spawn_body(Vec3::new(0.0, 0.0, 0.32), Quat::from_yaw(0.0), MASS, Shape3d::Box { half_extents: Vec3::new(1.0, 0.5, 0.04) })
        .expect("body") as usize;
    let full = Shape3d::Box { half_extents: Vec3::new(2.37, 0.81, 0.59) }.inertia(MASS);
    world.inv_inertia_local[body] = Vec3::new(1.0 / full.x, 1.0 / full.y, 1.0 / full.z);
    let mut v = RaycastVehicle::sedan(1, body as u32);
    for (w, (fwd, left, front)) in [(1.55, 0.66, true), (1.55, -0.66, true), (-1.11, 0.66, false), (-1.11, -0.66, false)].into_iter().enumerate() {
        v.wheels[w] = WheelSpec {
            mount_local: Vec3::new(fwd, left, 0.3039),
            rest_length: 0.364,
            wheel_radius: 0.273,
            suspension_hertz: 2.01,
            suspension_zeta: 0.53,
            steerable: front,
            driven: !front,
            bullet,
        };
    }
    v.control(0.0, 0.0, 1.0);
    world.vehicles.push(v);
    body
}

/// Settles 3 s, drops it from 0.5 m above where it rests, and returns (rest height, lowest after).
fn drop(bullet: Option<BulletSuspension>) -> (f32, f32) {
    let store = ChunkStore::new(true);
    let mut world = Box3dWorld::with_terrain(8, 2, Terrain::flat(0.0));
    let b = car(&mut world, bullet);
    for _ in 0..300 {
        world.step(DT, &store);
    }
    let rest = world.pos[b].z;
    let p = world.pos[b];
    world.pos[b] = Vec3::new(p.x, p.y, p.z + 0.5);
    world.rot[b] = Quat::from_yaw(0.0);
    world.set_velocity(b, Vec3::ZERO, Vec3::ZERO);
    let mut lowest = f32::INFINITY;
    for _ in 0..300 {
        world.step(DT, &store);
        lowest = lowest.min(world.pos[b].z);
    }
    (rest, lowest)
}

const GAME: BulletSuspension = BulletSuspension { stiffness: 40.0, damping_compression: 3.83, damping_relaxation: 2.88, max_travel_m: 0.10, max_force_n: 6000.0 };

/// Bullet's static compression is g / (4 k) (6.1 cm at k 40), the same rest as knox's 2.01 Hz corner
/// spring; but dropped, the 6000 N cap and the 10 cm stop let it bottom out, where knox's spring
/// holds it high. Control: the same Bullet form with no cap and no stop stays high too.
#[test]
fn bullet_suspension_rests_where_knoxs_does_and_bottoms_out_when_dropped() {
    let (rest_b, low_b) = drop(Some(GAME));
    let (rest_k, low_k) = drop(None);
    let (rest_u, low_u) = drop(Some(BulletSuspension { max_travel_m: 1.0, max_force_n: f32::INFINITY, ..GAME }));
    println!("rest / lowest: Bullet {rest_b:.3} / {low_b:.3}, knox's spring {rest_k:.3} / {low_k:.3}, Bullet uncapped {rest_u:.3} / {low_u:.3}");
    assert!((rest_b - rest_k).abs() < 0.01, "both rest at the same height: {rest_b:.3} against {rest_k:.3}");
    assert!(low_b < low_k - 0.08, "Bullet's form should bottom out ({low_b:.3}) below knox's spring ({low_k:.3})");
    assert!(low_u > low_b + 0.05, "control: uncapped and unstopped it should stay higher ({low_u:.3}) than capped ({low_b:.3})");
}
