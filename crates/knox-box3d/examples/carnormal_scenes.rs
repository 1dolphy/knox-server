//! Diagnostic (not a test): knox-box3d's side of `NOTE-box3d-vs-game.md` (2026-11-30). The game's
//! stock `CarNormal` built in knox-box3d from the values the game sends to Bullet (the car probe's
//! table headers, `KnoxCarProbe_*`, series 20261130T0835Z: `VehicleScript.toBullet` and the
//! controls read with javap), on flat ground, in the probe's four scenes:
//!
//! - `drop`: settled, then put level 0.5 above its rest height and let go (no driver: parked);
//! - `push`: settled and parked; at 0 s 5 m/s worth along its forward at the centre of mass, at 3 s
//!   2 m/s worth along its left at the chassis's front (a yaw kick);
//! - `drive`, `circle`: the game's own control columns replayed tick by tick from its table (engine
//!   force per rear wheel, brake per rear wheel, the front wheels' angle): the game's gearbox and
//!   steering ramp are inputs, not physics.
//!
//! The mapping (each from the probe's headers): mass 1107 (`getFudgedMass`); inertia of the 4.74 x
//! 1.62 x 1.18 chassis box (Bullet takes it from the box's extents); the wheels at 0.66 aside, 1.55
//! ahead and 1.11 behind, 0.3039 above the centre of mass, rest length 0.364, radius 0.273; Bullet's
//! per-wheel spring k x M (k 40) is knox's corner spring at 2.01 Hz, its damping 3.83 / 2.88 is knox's
//! one zeta 0.53; tyre friction 1.4, roll influence 1; the rears driven, the fronts steered. Bullet's
//! brake is an impulse cap per 0.01 s step on the rear wheels (the fronts get `stoppingMovementForce`
//! 4 while the engine is off); knox brakes all four wheels with one force, so it gets their sum /
//! 0.01 s. A car with no driver is parked every frame: brake 80 on the rears.
//!
//! The chassis box sits 0.55 above the centre of mass in the game; knox-box3d's box has no offset,
//! so the collision shape here is a small box clear of the ground at rest (the scenes never touch
//! the chassis down) and the inertia is set to the full box's by hand.
//!
//! `bullet`, `bullet-stiff`, `bullet-slip` (2026-11-30): the suspension in Bullet's own form
//! (`BulletSuspension`: the whole mass on each wheel, compression and relaxation damping apart, the
//! 10 cm travel stop, the 6000 N force cap), with its two controls.
//!
//! Variants: `base`; `stiff` (suspension x2, hertz x sqrt 2) and `slip` (tyre mu x 0.5): the two
//! controls a judge must tell apart; `nodamp` (base, no linear damping) is a diagnostic. Writes one row a tick (0.01 s, Bullet's step) in the judge's
//! columns: `cargo run --release --example carnormal_scenes -- <scene> <variant> [GAME_TABLE]`.
use knox_box3d::*;
use knox_world::ChunkStore;
use std::ops::Add;

const DT: f32 = 0.01;
const MASS: f32 = 1107.0;
/// Bullet's step, over which its brake caps are impulses (s).
const BULLET_STEP: f32 = 0.01;
const PARK_BRAKE: f32 = 80.0;
const STOPPING: f32 = 4.0;

/// The game's controls, a row a tick: (t_s, engine force per rear wheel, brake cap per rear wheel,
/// the front wheels' angle).
fn game_controls(path: &str) -> Vec<(f32, f32, f32, f32)> {
    let text = std::fs::read_to_string(path).expect("game table");
    let mut head: Option<Vec<String>> = None;
    let mut out = Vec::new();
    for line in text.lines().filter(|l| !l.starts_with('#') && !l.trim().is_empty()) {
        let f: Vec<&str> = line.split('\t').collect();
        let Some(h) = &head else {
            head = Some(f.iter().map(|s| s.to_string()).collect());
            continue;
        };
        let col = |name: &str| f[h.iter().position(|c| c == name).expect(name)].parse::<f32>().expect(name);
        out.push((col("t_s"), col("engine_force"), col("braking_force"), col("wheel_steer")));
    }
    out
}

fn carnormal(world: &mut Box3dWorld, variant: &str) -> usize {
    let rest_z = 0.269;
    let bullet = variant.starts_with("bullet");
    // A small collision box (see the module note); the inertia is the full box's. With Bullet's
    // suspension the chassis can bottom out, so its box reaches as low as the game's: the game's box
    // sits 0.55 above the centre of mass with half-height 0.59, its bottom 0.04 below the centre.
    let half_z = if bullet { 0.04 } else { 0.1 };
    let body = world
        .spawn_body(Vec3::new(0.0, 0.0, rest_z + 0.05), Quat::from_yaw(0.0), MASS, Shape3d::Box { half_extents: Vec3::new(1.0, 0.5, half_z) })
        .expect("body") as usize;
    let full = Shape3d::Box { half_extents: Vec3::new(4.74 * 0.5, 1.62 * 0.5, 1.18 * 0.5) }.inertia(MASS);
    world.inv_inertia_local[body] = Vec3::new(1.0 / full.x, 1.0 / full.y, 1.0 / full.z);
    world.friction[body] = 0.4;
    let mut v = RaycastVehicle::sedan(1, body as u32);
    let stiff = if variant.ends_with("stiff") { 2.0f32.sqrt() } else { 1.0 };
    let mu = if variant.ends_with("slip") { 0.5 } else { 1.0 };
    for (w, (fwd, left, front)) in [(1.5499, 0.6599, true), (1.5499, -0.6599, true), (-1.11, 0.6599, false), (-1.11, -0.6599, false)].into_iter().enumerate() {
        v.wheels[w] = WheelSpec {
            mount_local: Vec3::new(fwd, left, 0.3039),
            rest_length: 0.364,
            wheel_radius: 0.273,
            suspension_hertz: 2.01 * stiff,
            suspension_zeta: 0.53,
            steerable: front,
            driven: !front,
            // `bullet*`: the game's values in Bullet's own suspension form (k 40, compression 3.83,
            // relaxation 2.88, travel 10 cm, Bullet's default force cap 6000).
            bullet: bullet.then_some(BulletSuspension {
                stiffness: 40.0 * stiff * stiff,
                damping_compression: 3.83,
                damping_relaxation: 2.88,
                max_travel_m: 0.10,
                max_force_n: 6000.0,
            }),
        };
    }
    v.tire_mu = 1.4 * mu;
    v.roll_influence = 1.0;
    v.rolling_resistance = 0.0;
    v.max_speed_mps = 90.0 / 3.6;
    world.vehicles.push(v);
    world.vehicles.len() - 1
}

/// knox's controls for the game's: engine per rear wheel and brake caps per rear wheel (plus the
/// fronts' stopping force while the engine is off) to knox's total forces.
fn apply(v: &mut RaycastVehicle, engine: f32, brake_cap: f32, steer: f32) {
    let front = if engine == 0.0 { 2.0 * STOPPING } else { 0.0 };
    v.engine_force_n = 2.0 * engine;
    v.brake_force_n = (2.0 * brake_cap + front) / BULLET_STEP;
    v.control(if engine > 0.0 { 1.0 } else { 0.0 }, steer, if v.brake_force_n > 0.0 { 1.0 } else { 0.0 });
}

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let (scene, variant) = (a.get(1).map_or("drop", |s| s.as_str()), a.get(2).map_or("base", |s| s.as_str()));
    let controls = a.get(3).map(|p| game_controls(p));
    let store = ChunkStore::new(true);
    let mut world = Box3dWorld::with_terrain(8, 2, Terrain::flat(0.0));
    // `nodamp`: base without knox's world-wide linear damping (0.05 /s): a diagnostic, since the
    // game's drive accelerates at exactly its engine force over its mass.
    if variant == "nodamp" {
        world.linear_damping = 0.0;
    }
    let car = carnormal(&mut world, variant);
    let b = world.vehicles[car].body_idx as usize;
    let settle = 300; // 3 s parked
    let ticks = settle
        + match scene {
            "circle" => 600,
            "drive" => 2000,
            _ => 1000,
        };
    println!("# knox-box3d CarNormal (the game's sent values), scene {scene}, variant {variant}; t from the end of settling; units as Bullet's (taken as metres)");
    println!("tick\tt_s\tx\ty\tz\tyaw\tpitch\troll\tvx\tvy\tvz\tspeed_kmh");
    let mut stopped = 0;
    for k in 0..ticks {
        let t = (k as f32 - settle as f32) * DT;
        if matches!(scene, "drive" | "circle") && k >= settle {
            let (eng, brk, st) = match &controls {
                Some(c) => {
                    let r = c.iter().rev().find(|r| r.0 <= t + 1e-4).copied().unwrap_or(c[0]);
                    (r.1, r.2, r.3)
                }
                // With no table: the game's typical values (about 1950 N, 1040 to brake, 0.3 rad).
                None if scene == "drive" => {
                    if t < 4.0 {
                        (1950.0, 0.0, 0.0)
                    } else {
                        (0.0, 1040.0, 0.0)
                    }
                }
                None => (1950.0, 0.0, 0.3),
            };
            apply(&mut world.vehicles[car], eng, brk, st);
        } else {
            apply(&mut world.vehicles[car], 0.0, PARK_BRAKE, 0.0);
        }
        match scene {
            "drop" if k == settle => {
                let p = world.pos[b];
                let f = world.rot[b].rotate_vec(Vec3::new(1.0, 0.0, 0.0));
                world.pos[b] = Vec3::new(p.x, p.y, p.z + 0.5);
                world.rot[b] = Quat::from_yaw(f.y.atan2(f.x));
                world.set_velocity(b, Vec3::ZERO, Vec3::ZERO);
            }
            "push" if k == settle => {
                let f = world.rot[b].rotate_vec(Vec3::new(1.0, 0.0, 0.0));
                let lin = world.lin_vel[b].add(f.scale(5.0));
                world.set_velocity(b, lin, world.ang_vel[b]);
            }
            "push" if k == settle + 300 => {
                let j = world.rot[b].rotate_vec(Vec3::new(0.0, 2.0 * MASS, 0.0));
                let r = world.rot[b].rotate_vec(Vec3::new(2.37, 0.0, 0.0186));
                let lin = world.lin_vel[b].add(j.scale(world.inv_mass[b]));
                let ang = world.ang_vel[b].add(world.inv_inertia_world[b].mul_vec(r.cross(j)));
                world.set_velocity(b, lin, ang);
            }
            _ => {}
        }
        world.step(DT, &store);
        if k >= settle {
            let (p, q, v) = (world.pos[b], world.rot[b], world.lin_vel[b]);
            let f = q.rotate_vec(Vec3::new(1.0, 0.0, 0.0));
            let l = q.rotate_vec(Vec3::new(0.0, 1.0, 0.0));
            let (yaw, pitch, roll) = (f.y.atan2(f.x), f.z.clamp(-1.0, 1.0).asin(), l.z.clamp(-1.0, 1.0).asin());
            let speed = v.x.hypot(v.y) * 3.6;
            println!(
                "{}\t{t:.4}\t{:.5}\t{:.5}\t{:.5}\t{yaw:.5}\t{pitch:.5}\t{roll:.5}\t{:.5}\t{:.5}\t{:.5}\t{speed:.4}",
                k - settle,
                p.x,
                p.y,
                p.z,
                v.x,
                v.y,
                v.z
            );
            // The drive ends once stopped after the brake, as the game's does.
            if scene == "drive" && t > 4.0 {
                stopped = if speed < 0.5 && v.x.hypot(v.y) < 0.05 { stopped + 1 } else { 0 };
                if stopped >= 10 {
                    break;
                }
            }
        }
    }
}
