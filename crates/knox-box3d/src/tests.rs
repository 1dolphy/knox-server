//! Physics laws with negative controls. Every test states the claim, then shows the check can fail.

use super::*;
use knox_world::chunk::{TILE_FLOOR, TILE_WALL_W};
use std::ops::{Add, Sub};

const DT: f32 = 1.0 / 60.0;

fn crate_box() -> Shape3d {
    Shape3d::Box {
        half_extents: Vec3::new(0.5, 0.5, 0.5),
    }
}

#[test]
fn box3d_stacking_graph_coloring_and_island_sleeping_with_negative_control() {
    let chunks = ChunkStore::new(true);
    let mut world = Box3dWorld::with_capacity(64, 8);

    // Stack 5 crates; the 4th is turned 30 degrees so its contacts are true oriented-box contacts.
    for k in 0..5 {
        let q = if k == 3 { Quat::from_yaw(0.52) } else { Quat::IDENTITY };
        world
            .spawn_body(Vec3::new(10.0, 10.0, 0.55 + k as f32 * 1.05), q, 25.0, crate_box())
            .unwrap();
    }

    let mut last = Box3dMetrics::default();
    let mut slept_at = None;
    let mut body_slept = [usize::MAX; 5];
    for t in 0..240 {
        last = world.step(DT, &chunks);
        for (k, s) in body_slept.iter_mut().enumerate() {
            if *s == usize::MAX && !world.awake[k] {
                *s = t;
            }
        }
        world
            .audit_coloring()
            .expect("graph coloring invariant must hold every step");
        assert_eq!(last.dropped_contacts, 0);
        if slept_at.is_none() && last.sleeping_bodies == 5 {
            slept_at = Some(t);
        }
    }
    // Top crate #4 must rest stably around z ~ 4.3..4.7 m (5 crates of height 1.0 m)
    assert!(
        world.pos[4].z > 3.8 && world.pos[4].z < 5.1,
        "top crate z = {}",
        world.pos[4].z
    );
    assert!((world.pos[4].z - 4.5).abs() < 0.03, "settled 2 cm deep at most: {}", world.pos[4].z);
    for (k, pos) in world.pos.iter().enumerate().take(5) {
        let drift = Vec3::new(pos.x - 10.0, pos.y - 10.0, 0.0).len();
        assert!(drift < 0.02, "crate {k} slid {drift} m sideways");
    }
    assert!(last.sleeping_bodies > 0 || world.lin_vel[4].len() < 0.15);
    assert_eq!(last.sleeping_bodies, 5, "the whole stack sleeps");
    assert!(body_slept.iter().all(|&t| t == body_slept[0]), "one island: all five fell asleep in the same step {body_slept:?}");
    assert!(slept_at.is_some_and(|t| t < 200), "slept at {slept_at:?}");
    assert_eq!(last.contacts, 0, "a sleeping island generates no contacts");

    // Negative control on `audit_coloring`: deliberately putting 2 conflicting constraints in color 0 MUST fail!
    let fake_pairs = vec![(0u32, 1u32), (1u32, 2u32)];
    for b in &mut world.colorer.bins {
        b.clear();
    }
    world.colorer.bins[0].push(0);
    world.colorer.bins[0].push(1);
    assert!(
        world.colorer.audit_coloring(4, &fake_pairs).is_err(),
        "[control] audit_coloring must reject shared dynamic body in same parallel color"
    );
    // ...and a bin that refers to a constraint that does not exist (the panic the old test hit).
    world.colorer.bins[0].clear();
    world.colorer.bins[0].push(7);
    assert!(world.colorer.audit_coloring(4, &fake_pairs).is_err());
}

#[test]
fn sleeping_is_per_island_and_a_touch_wakes_a_sleeper() {
    let chunks = ChunkStore::new(true);
    let mut w = Box3dWorld::with_capacity(32, 1);
    let a = w.spawn_body(Vec3::new(0.0, 0.0, 0.5), Quat::IDENTITY, 20.0, crate_box()).unwrap() as usize;
    let b = w.spawn_body(Vec3::new(10.0, 0.0, 0.5), Quat::IDENTITY, 20.0, crate_box()).unwrap() as usize;
    for _ in 0..90 {
        w.step(DT, &chunks);
    }
    assert!(!w.awake[a] && !w.awake[b], "both resting crates sleep");
    // Shove A: B, a separate island, stays asleep.
    w.set_velocity(a, Vec3::new(1.5, 0.0, 0.0), Vec3::ZERO);
    for _ in 0..5 {
        w.step(DT, &chunks);
    }
    assert!(w.awake[a] && !w.awake[b], "waking one island leaves the other asleep");
    // Drop a ball on B: the touch wakes it.
    let ball = w
        .spawn_body(Vec3::new(10.0, 0.0, 1.6), Quat::IDENTITY, 5.0, Shape3d::Sphere { radius: 0.3 })
        .unwrap() as usize;
    let mut woke = false;
    for _ in 0..30 {
        w.step(DT, &chunks);
        woke |= w.awake[b];
    }
    assert!(woke, "a contact from an awake body wakes a sleeper");
    assert!(w.pos[ball].z > 1.0 && w.pos[ball].z < 1.35, "ball rests on the crate: {}", w.pos[ball].z);
    // Control: a body kept moving never sleeps.
    let mut w2 = Box3dWorld::with_capacity(32, 1);
    let c = w2.spawn_body(Vec3::new(0.0, 0.0, 0.5), Quat::IDENTITY, 20.0, crate_box()).unwrap() as usize;
    for _ in 0..120 {
        let v = w2.lin_vel[c];
        w2.set_velocity(c, Vec3::new(0.5, 0.0, v.z), Vec3::ZERO);
        w2.step(DT, &chunks);
        assert!(w2.awake[c]);
    }
}

#[test]
fn tilted_box_falls_flat_on_an_edge_and_settles_on_a_face() {
    let chunks = ChunkStore::new(true);
    let mut w = Box3dWorld::with_capacity(32, 1);
    // Dropped balanced 20 degrees off a face: it must topple onto that face, not hang on its edge.
    let q = Quat::from_axis_angle(Vec3::new(1.0, 0.0, 0.0), 0.35);
    let i = w.spawn_body(Vec3::new(0.0, 0.0, 1.2), q, 30.0, crate_box()).unwrap() as usize;
    for _ in 0..240 {
        w.step(DT, &chunks);
    }
    let up = w.rot[i].rotate_vec(Vec3::UP);
    let flat = up.z.abs().max(w.rot[i].rotate_vec(Vec3::new(0.0, 1.0, 0.0)).z.abs());
    assert!(flat > 0.999, "a face lies on the ground (cos = {flat})");
    assert!((w.pos[i].z - 0.5).abs() < 0.03, "centre at half height: {}", w.pos[i].z);
    // Control: with the ground's contact normal disabled by lifting the terrain out of reach
    // (the box spawned far above it), nothing holds it up: it is still falling.
    let mut w2 = Box3dWorld::with_terrain(32, 1, Terrain::flat(-1000.0));
    let j = w2.spawn_body(Vec3::new(0.0, 0.0, 1.2), q, 30.0, crate_box()).unwrap() as usize;
    for _ in 0..60 {
        w2.step(DT, &chunks);
    }
    assert!(w2.lin_vel[j].z < -5.0, "control: free fall, vz = {}", w2.lin_vel[j].z);
}

#[test]
fn ground_follows_heightfield_slope_and_building_floor_with_controls() {
    let chunks_open = ChunkStore::new(true);
    // 20% slope rising along +x. Friction 0.6 > tan(slope)=0.2: a crate stays put.
    let hf = Heightfield::from_fn(0.0, 0.0, 1.0, 41, 41, |x, _| 0.2 * x).unwrap();
    let terrain = Terrain::with_heightfield(0.0, hf);
    let mut w = Box3dWorld::with_terrain(32, 1, terrain.clone());
    let slope_q = Quat::from_axis_angle(Vec3::new(0.0, 1.0, 0.0), -0.197_396); // atan(0.2)
    let gz = terrain.ground_level(20.0, 20.0).0;
    let i = w.spawn_body(Vec3::new(20.0, 20.0, gz + 0.53), slope_q, 30.0, crate_box()).unwrap() as usize;
    for _ in 0..180 {
        w.step(DT, &chunks_open);
    }
    let slid = (w.pos[i].x - 20.0).abs();
    assert!(slid < 0.05, "crate held by friction on a 20% slope, slid {slid} m");
    let h_now = terrain.ground_level(w.pos[i].x, w.pos[i].y).0;
    assert!(w.pos[i].z > h_now + 0.40 && w.pos[i].z < h_now + 0.56, "rests on the slope, not z=0: z={}", w.pos[i].z);
    // Control: frictionless, the same crate slides downhill (-x).
    let mut w2 = Box3dWorld::with_terrain(32, 1, terrain.clone());
    let j = w2.spawn_body(Vec3::new(20.0, 20.0, gz + 0.53), slope_q, 30.0, crate_box()).unwrap() as usize;
    w2.friction[j] = 0.0;
    for _ in 0..180 {
        w2.step(DT, &chunks_open);
    }
    assert!(w2.pos[j].x < 19.0, "control: frictionless crate slid to x={}", w2.pos[j].x);

    // Building floor at storey 1 (z = 3.0) over tiles x 4..8.
    let mut chunks = ChunkStore::new(true);
    for x in 4..8 {
        for y in 4..8 {
            chunks.set_tile_flags(x, y, 1, TILE_FLOOR);
        }
    }
    let mut w3 = Box3dWorld::with_capacity(32, 1);
    let up = w3.spawn_body(Vec3::new(6.0, 6.0, 4.0), Quat::IDENTITY, 30.0, crate_box()).unwrap() as usize;
    let out = w3.spawn_body(Vec3::new(12.0, 6.0, 4.0), Quat::IDENTITY, 30.0, crate_box()).unwrap() as usize;
    for _ in 0..180 {
        w3.step(DT, &chunks);
    }
    assert!((w3.pos[up].z - 3.5).abs() < 0.03, "lands on the upstairs floor: {}", w3.pos[up].z);
    assert!((w3.pos[out].z - 0.5).abs() < 0.03, "control: no floor there, falls to the ground: {}", w3.pos[out].z);
}

#[test]
fn walls_stop_bodies_and_an_open_doorway_lets_them_through() {
    let mut chunks = ChunkStore::new(true);
    // A wall along x = 10 (west edges of tiles x=10), y in 0..10.
    for y in 0..10 {
        chunks.set_tile_flags(10, y, 0, TILE_FLOOR | TILE_WALL_W);
    }
    let mut w = Box3dWorld::with_capacity(32, 1);
    let i = w.spawn_body(Vec3::new(7.0, 5.0, 0.5), Quat::IDENTITY, 30.0, crate_box()).unwrap() as usize;
    w.friction[i] = 0.05;
    w.set_velocity(i, Vec3::new(6.0, 0.0, 0.0), Vec3::ZERO);
    for _ in 0..120 {
        w.step(DT, &chunks);
    }
    assert!(w.pos[i].x < 9.52 && w.pos[i].x > 9.3, "stopped against the wall at x=10: {}", w.pos[i].x);
    // Control: no wall -> it carries on past x = 10.
    let empty = ChunkStore::new(true);
    let mut w2 = Box3dWorld::with_capacity(32, 1);
    let j = w2.spawn_body(Vec3::new(7.0, 5.0, 0.5), Quat::IDENTITY, 30.0, crate_box()).unwrap() as usize;
    w2.friction[j] = 0.05;
    w2.set_velocity(j, Vec3::new(6.0, 0.0, 0.0), Vec3::ZERO);
    for _ in 0..120 {
        w2.step(DT, &empty);
    }
    assert!(w2.pos[j].x > 11.0, "control: x = {}", w2.pos[j].x);
}

#[test]
fn sedan_suspension_accelerates_steers_and_conserves_zombie_impact_momentum() {
    let chunks = ChunkStore::new(true);
    let mut world = Box3dWorld::with_capacity(32, 8);
    let v_idx = world.spawn_sedan(50.0, 50.0, 0.0, 0.0).unwrap();
    let bi = world.vehicles[v_idx].body_idx as usize;

    world.vehicles[v_idx].control(1.0, 0.12, 0.0);
    for _ in 0..90 {
        world.step(1.0 / 60.0, &chunks);
    }
    let speed_before = world.lin_vel[bi].len();
    assert!(speed_before > 6.0, "sedan must accelerate on driven rear wheels: {speed_before}");
    // Physical ceiling: 8,200 N on 1,450 kg for 1.5 s is 8.48 m/s before any drag.
    assert!(speed_before < 8.49, "no free energy: {speed_before}");
    assert!(world.pos[bi].x > 54.0);
    assert!(world.pos[bi].y > 50.1, "Ackermann front steering must turn vehicle +Y");
    assert!(world.vehicles[v_idx].wheel_contact.iter().all(|&c| c), "all four wheels on the road");

    // Momentum conservation on zombie impact (`1450 kg` car hitting `70 kg` zombie!)
    let car_mass = 1.0 / world.inv_mass[bi];
    let p_initial = world.lin_vel[bi].scale(car_mass);
    let v_before = world.lin_vel[bi];
    let ke_before = 0.5 * car_mass * v_before.len_sq() + 0.5 * world.ang_vel[bi].dot(
        // rotational KE with the world inertia tensor
        {
            let ii = world.inv_inertia_world[bi];
            // I = inverse of ii: solve only along w for the scalar KE via w . I w = w . (ii^-1 w);
            // use the body-frame diagonal instead (exact for this check).
            let q = world.rot[bi];
            let wl = q.conjugate().rotate_vec(world.ang_vel[bi]);
            let il = world.inv_inertia_local[bi];
            let _ = ii;
            q.rotate_vec(Vec3::new(wl.x / il.x, wl.y / il.y, wl.z / il.z))
        },
    );
    let fwd = world.rot[bi].rotate_vec(Vec3::new(1.0, 0.0, 0.0));
    let nose = world.pos[bi].add(fwd.scale(2.45));
    let feet = Vec3::new(nose.x, nose.y, 0.0);
    let hit = world
        .impact_agent(bi, feet, 0.3, 1.8, 70.0, Vec3::ZERO, 0.2)
        .expect("zombie in front of the bumper is hit");
    let v_car = world.lin_vel[bi];
    assert!(hit.closing_speed > 6.0);
    assert!(v_car.dot(fwd) < v_before.dot(fwd), "car must lose forward speed on impact");
    let p_final = v_car.scale(car_mass).add(hit.agent_vel_after.scale(70.0));
    assert!(
        (p_final.x - p_initial.x).abs() < 1e-2 && (p_final.y - p_initial.y).abs() < 1e-2,
        "horizontal linear momentum must be conserved to machine precision!"
    );
    assert!((p_final.z - p_initial.z).abs() < 1e-2);
    let ke_after = 0.5 * car_mass * v_car.len_sq()
        + 0.5 * 70.0 * hit.agent_vel_after.len_sq()
        + 0.5 * world.ang_vel[bi].dot({
            let q = world.rot[bi];
            let wl = q.conjugate().rotate_vec(world.ang_vel[bi]);
            let il = world.inv_inertia_local[bi];
            q.rotate_vec(Vec3::new(wl.x / il.x, wl.y / il.y, wl.z / il.z))
        });
    assert!(ke_after <= ke_before * (1.0 + 1e-5), "an impact with e < 1 cannot add energy");
    // Control: a zombie 2 m to the side of the car is not hit.
    let side = world.pos[bi].add(world.rot[bi].rotate_vec(Vec3::new(0.0, 3.0, 0.0)));
    assert!(world.impact_agent(bi, Vec3::new(side.x, side.y, 0.0), 0.3, 1.8, 70.0, Vec3::ZERO, 0.2).is_none());
}

#[test]
fn sedan_controls_rest_height_and_mirror_steering() {
    let chunks = ChunkStore::new(true);
    // No throttle: parked, standing on four springs at ride height, asleep.
    let mut w = Box3dWorld::with_capacity(32, 2);
    let v = w.spawn_sedan(0.0, 0.0, 0.0, 0.0).unwrap();
    let b = w.vehicles[v].body_idx as usize;
    for _ in 0..240 {
        w.step(DT, &chunks);
    }
    let corner_load: f32 = w.vehicles[v].normal_force_n.iter().sum();
    assert!(w.lin_vel[b].len() < 0.05 && (w.pos[b].x).abs() < 0.05, "parked car stays put");
    assert!(w.pos[b].z > 0.70 && w.pos[b].z < 0.95, "ride height {}", w.pos[b].z);
    assert!((corner_load - 1450.0 * 9.81).abs() < 0.03 * 1450.0 * 9.81, "springs carry the weight: {corner_load}");
    // Steering right mirrors steering left.
    let mut l = Box3dWorld::with_capacity(32, 2);
    let mut r = Box3dWorld::with_capacity(32, 2);
    let vl = l.spawn_sedan(0.0, 0.0, 0.0, 0.0).unwrap();
    let vr = r.spawn_sedan(0.0, 0.0, 0.0, 0.0).unwrap();
    l.vehicles[vl].control(1.0, 0.2, 0.0);
    r.vehicles[vr].control(1.0, -0.2, 0.0);
    for _ in 0..120 {
        l.step(DT, &chunks);
        r.step(DT, &chunks);
    }
    let (bl, br) = (l.vehicles[vl].body_idx as usize, r.vehicles[vr].body_idx as usize);
    assert!(l.pos[bl].y > 1.0 && r.pos[br].y < -1.0, "left {} right {}", l.pos[bl].y, r.pos[br].y);
    assert!((l.pos[bl].y + r.pos[br].y).abs() < 0.05, "mirror image");
    assert!((l.pos[bl].x - r.pos[br].x).abs() < 0.05, "x {} vs {} ; y {} {} ; vl {:?} vr {:?} wl {:?} wr {:?}", l.pos[bl].x, r.pos[br].x, l.pos[bl].y, r.pos[br].y, l.lin_vel[bl], r.lin_vel[br], l.ang_vel[bl], r.ang_vel[br]);
    // Ackermann: the inner front wheel turns more than the outer one.
    let fl = l.vehicles[vl].wheel_heading[0];
    let fr = l.vehicles[vl].wheel_heading[1];
    let chassis = l.rot[bl].rotate_vec(Vec3::new(1.0, 0.0, 0.0));
    assert!(fl.dot(chassis) < fr.dot(chassis), "inner (left) wheel steers further in a left turn");
    // Brakes stop the car; flat tyres slow it down (control for the tyre model).
    let mut fb = Box3dWorld::with_capacity(32, 2);
    let vf = fb.spawn_sedan(0.0, 0.0, 0.0, 0.0).unwrap();
    for wh in 0..4 {
        fb.vehicles[vf].set_tire_inflation(wh, 0.0);
    }
    fb.vehicles[vf].control(1.0, 0.0, 0.0);
    let mut good = Box3dWorld::with_capacity(32, 2);
    let vg = good.spawn_sedan(0.0, 0.0, 0.0, 0.0).unwrap();
    good.vehicles[vg].control(1.0, 0.0, 0.0);
    for _ in 0..90 {
        fb.step(DT, &chunks);
        good.step(DT, &chunks);
    }
    let (bf, bg) = (fb.vehicles[vf].body_idx as usize, good.vehicles[vg].body_idx as usize);
    assert!(fb.lin_vel[bf].x < good.lin_vel[bg].x - 0.3, "flat tyres: {} vs {}", fb.lin_vel[bf].x, good.lin_vel[bg].x);
    good.vehicles[vg].control(0.0, 0.0, 1.0);
    for _ in 0..180 {
        good.step(DT, &chunks);
    }
    assert!(good.lin_vel[bg].len() < 0.1, "brakes stop it: {}", good.lin_vel[bg].len());
}

#[test]
fn sedan_drives_over_a_hill_on_its_wheels() {
    let chunks = ChunkStore::new(true);
    // A 1.5 m high, 40 m long bump across the road starting at x = 20.
    let hf = Heightfield::from_fn(0.0, -20.0, 1.0, 101, 41, |x, _| {
        if (20.0..=60.0).contains(&x) {
            let t = (x - 20.0) / 40.0 * core::f32::consts::PI;
            1.5 * knox_world::math::sin_cos_det(t).0
        } else {
            0.0
        }
    })
    .unwrap();
    let terrain = Terrain::with_heightfield(0.0, hf);
    let mut w = Box3dWorld::with_terrain(32, 1, terrain.clone());
    let v = w.spawn_sedan(5.0, 0.0, 0.0, 0.0).unwrap();
    let b = w.vehicles[v].body_idx as usize;
    w.vehicles[v].control(0.6, 0.0, 0.0);
    let mut max_gap = 0.0f32;
    let mut min_gap = f32::INFINITY;
    let mut peak_z = 0.0f32;
    for _ in 0..900 {
        w.step(DT, &chunks);
        let g = terrain.ground_level(w.pos[b].x, w.pos[b].y).0;
        if w.pos[b].x > 22.0 && w.pos[b].x < 58.0 {
            max_gap = max_gap.max(w.pos[b].z - g);
            min_gap = min_gap.min(w.pos[b].z - g);
        }
        peak_z = peak_z.max(w.pos[b].z);
        if w.pos[b].x > 70.0 {
            break;
        }
    }
    assert!(w.pos[b].x > 70.0, "crossed the hill: x = {}", w.pos[b].x);
    assert!(peak_z > 2.1, "rode up over the crest: peak z = {peak_z}");
    assert!(min_gap > 0.6 && max_gap < 1.1, "chassis followed the ground on its springs: gap {min_gap}..{max_gap}");
    let up = w.rot[b].rotate_vec(Vec3::UP);
    assert!(up.z > 0.95, "upright at the end");
}

#[test]
fn bvh_queries_match_brute_force_after_moves_and_report_truncation() {
    let mut bvh = DynamicBvh::with_capacity(300);
    let mut boxes = Vec::new();
    let mut proxies = Vec::new();
    let mut s = 0x1234_5678_u64;
    let mut rnd = || {
        s = knox_world::math::mix64(s);
        knox_world::math::unit_f32(s)
    };
    for i in 0..300u32 {
        let c = Vec3::new(rnd() * 100.0, rnd() * 100.0, rnd() * 10.0);
        let e = Vec3::new(0.2 + rnd(), 0.2 + rnd(), 0.2 + rnd());
        let bb = Aabb3::new(c.sub(e), c.add(e));
        proxies.push(bvh.insert_proxy(bb, i).unwrap());
        boxes.push(bb);
    }
    for (k, p) in proxies.iter().enumerate().step_by(3) {
        let d = Vec3::new(rnd() * 4.0 - 2.0, rnd() * 4.0 - 2.0, 0.0);
        let nb = Aabb3::new(boxes[k].min.add(d), boxes[k].max.add(d));
        bvh.move_proxy(*p, nb, d);
        boxes[k] = nb;
    }
    bvh.validate(300).unwrap();
    let mut out = Vec::with_capacity(300);
    for q in 0..50 {
        let c = Vec3::new(rnd() * 100.0, rnd() * 100.0, 5.0);
        let qb = Aabb3::new(c.sub(Vec3::new(6.0, 6.0, 6.0)), c.add(Vec3::new(6.0, 6.0, 6.0)));
        out.clear();
        assert!(bvh.query_aabb(qb, &mut out));
        out.sort_unstable();
        for (k, bb) in boxes.iter().enumerate() {
            // the tree's fat boxes contain the tight ones: every true overlap must be reported
            if bb.overlaps(qb) {
                assert!(out.binary_search(&(k as u32)).is_ok(), "query {q} missed body {k}");
            }
        }
    }
    // Control: an output buffer too small to hold the hits reports the truncation.
    let mut tiny = Vec::with_capacity(2);
    let all = Aabb3::new(Vec3::new(-10.0, -10.0, -10.0), Vec3::new(200.0, 200.0, 50.0));
    assert!(!bvh.query_aabb(all, &mut tiny));
    assert_eq!(tiny.len(), 2);
}

#[test]
fn identical_worlds_stay_bit_identical() {
    let chunks = ChunkStore::new(true);
    let build = || {
        let mut w = Box3dWorld::with_capacity(64, 2);
        for k in 0..12 {
            let x = (k % 4) as f32 * 1.1;
            let y = (k / 4) as f32 * 1.1;
            w.spawn_body(Vec3::new(x, y, 0.6 + (k % 3) as f32), Quat::from_yaw(k as f32 * 0.3), 10.0 + k as f32, crate_box());
        }
        let v = w.spawn_sedan(-10.0, 0.0, 0.0, 0.0).unwrap();
        w.vehicles[v].control(1.0, 0.05, 0.0);
        w
    };
    let mut a = build();
    let mut b = build();
    for _ in 0..200 {
        a.step(DT, &chunks);
        b.step(DT, &chunks);
    }
    for i in 0..a.n {
        assert_eq!(a.pos[i], b.pos[i]);
        assert_eq!(a.rot[i], b.rot[i]);
    }
    // Control: a 1e-6 m nudge of one body is visible after the same steps.
    let mut c = build();
    c.pos[5].x += 1e-6;
    for _ in 0..200 {
        c.step(DT, &chunks);
    }
    assert!((0..a.n).any(|i| a.pos[i] != c.pos[i]));
}

#[test]
fn encoded_world_resumes_bit_identically_and_the_contacts_matter() {
    let chunks = ChunkStore::new(true);
    let build = || {
        let mut w = Box3dWorld::with_capacity(64, 2);
        for k in 0..10 {
            w.spawn_body(Vec3::new((k % 3) as f32 * 1.05, 0.0, 0.5 + (k / 3) as f32 * 1.02), Quat::from_yaw(0.1 * k as f32), 12.0, crate_box());
        }
        let v = w.spawn_sedan(-8.0, 0.0, 0.0, 0.0).unwrap();
        w.vehicles[v].control(0.7, 0.1, 0.0);
        w
    };
    let mut a = build();
    for _ in 0..40 {
        a.step(DT, &chunks);
    }
    let mut bytes = Vec::new();
    a.encode_state(&mut bytes);
    let mut b = Box3dWorld::with_capacity(64, 2);
    assert_eq!(b.decode_state(&bytes).unwrap(), bytes.len());
    // Control: the same state without its contact impulses (no warm start).
    let mut c = Box3dWorld::with_capacity(64, 2);
    c.decode_state(&bytes).unwrap();
    for ct in &mut c.contacts {
        for p in &mut ct.points {
            p.normal_impulse = 0.0;
            p.tangent_impulse = [0.0; 2];
        }
    }
    for _ in 0..60 {
        a.step(DT, &chunks);
        b.step(DT, &chunks);
        c.step(DT, &chunks);
    }
    for i in 0..a.n {
        assert_eq!(a.pos[i], b.pos[i], "body {i} after resume");
        assert_eq!(a.rot[i], b.rot[i]);
    }
    assert!((0..a.n).any(|i| a.pos[i] != c.pos[i]), "[control] dropping the warm-start impulses changes the future");
    assert!(b.decode_state(&bytes[..bytes.len() - 3]).is_err(), "truncated input is rejected");
}

#[test]
fn vehicle_linear_damping_override_matches_undamped_acceleration_without_changing_other_bodies() {
    let chunks = ChunkStore::new(true);
    let drive = |veh_damp: Option<f32>| -> (f32, f32) {
        let mut w = Box3dWorld::with_capacity(16, 2);
        w.vehicle_linear_damping = veh_damp;
        let vi = w.spawn_sedan(0.0, 0.0, 0.8, 0.0).unwrap();
        let bi = w.spawn_body(Vec3::new(0.0, 10.0, 2.0), Quat::IDENTITY, 10.0, Shape3d::Box { half_extents: Vec3::new(0.4, 0.4, 0.4) }).unwrap() as usize;
        w.lin_vel[bi] = Vec3::new(10.0, 0.0, 0.0);
        w.vehicles[vi].control(1.0, 0.0, 0.0);
        for _ in 0..180 {
            w.step(DT, &chunks);
        }
        let cb = w.vehicles[vi].body_idx as usize;
        (w.lin_vel[cb].x, w.lin_vel[bi].x)
    };
    let (v_undamped, box_a) = drive(Some(0.0));
    let (v_damped, box_b) = drive(None);
    assert!(v_undamped > v_damped + 0.5, "undamped vehicle ({v_undamped:.2}) should accelerate faster than damped ({v_damped:.2})");
    assert!((box_a - box_b).abs() < 1e-4, "regular body damping must be unchanged ({box_a} vs {box_b})");
}
