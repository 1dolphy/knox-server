//! Core architectural law tests for `knox-sim`, each paired with a negative control that proves
//! the check detects violations when broken.

use std::sync::Arc;

use knox_horde::World as HordeWorld;
use knox_sim::{
    Call, Record, ACT_FIRE, ACT_KICK, ACT_MELEE, KnoxSim, PlayerInput, SimConfig, SoundEvent,
    ZSTATE_RAGDOLL_DOWN, ZSTATE_THUMPING,
};
use knox_world::{ChunkStore, TILE_DOOR_N, TILE_FLOOR, TILE_WALL_N, TILE_WIN_N};

#[test]
fn law_conservation_across_promotion_combat_and_demotion_with_negative_control() {
    let world = Arc::new(HordeWorld::open(2048));
    let cfg = SimConfig {
        horde_stride: 1,
        per_player_active_cap: 40,
        per_player_promote_budget: 15,
        ..SimConfig::default()
    };
    let mut sim = KnoxSim::new(world, ChunkStore::new(true), 101, 4, cfg);

    let seeded = sim.seed_hordes(20_000, [0.55, 0.25, 0.10, 0.10]);
    assert_eq!(seeded, 20_000);

    // Drop 8 players in the middle of the map, fight, then remove players so zombies demote back!
    for pid in 1..=8 {
        sim.upsert_player(pid, 900.0 + pid as f32 * 12.0, 900.0, 0)
            .unwrap();
    }
    for t in 0..90 {
        for pid in 1..=8 {
            sim.submit_input(PlayerInput {
                player_id: pid,
                seq: t + 1,
                move_x: 0.8,
                move_y: 0.2,
                aim_rad: 0.1,
                aim_pitch: 0.18, // headshot aim!
                actions: if (t + pid) % 12 == 0 {
                    ACT_FIRE
                } else if (t + pid) % 17 == 0 {
                    ACT_MELEE
                } else {
                    0
                },
                door_north: false,
            });
        }
        sim.step();
        sim.audit().unwrap();
    }
    assert!(sim.core().ledger.promoted_total > 0, "must have promoted hordes");

    // Remove all players -> active zombies are now beyond `demote_radius` and must demote cleanly!
    for pid in 1..=8 {
        assert!(sim.remove_player(pid));
    }
    sim.step();
    sim.audit().unwrap();
    assert!(sim.core().ledger.demoted_total > 0, "must have demoted active zombies");
    assert_eq!(sim.core().active.n, 0, "all active zombies must return to hordes when no players remain");

    // Negative control: corrupting ledger by +1 ghost zombie MUST fail `audit()`!
    sim.core_mut_unrecorded().ledger.seeded[0] += 1;
    assert!(
        sim.audit().is_err(),
        "[control] audit must detect a 1-zombie conservation discrepancy"
    );
}

#[test]
fn law_32bit_entity_ids_exceed_vanilla_32767_short_limit() {
    let world = Arc::new(HordeWorld::open(1024));
    let cfg = SimConfig {
        max_active_zombies: 45_000,
        ..SimConfig::default()
    };
    let mut sim = KnoxSim::new(world, ChunkStore::new(true), 202, 4, cfg);

    // Spawn 40,000 active zombies simultaneously (vanilla signed `short` overflows at 32,767!)
    let mut last_id = 0u32;
    for i in 0..40_000usize {
        let x = 64.0 + (i % 200) as f32 * 2.0;
        let y = 64.0 + (i / 200) as f32 * 2.0;
        last_id = sim
            .core_mut_unrecorded()
            .spawn_active_direct(x, y, 0, (i & 3) as u8, 0)
            .unwrap();
    }
    assert_eq!(last_id, 40_000);
    assert!(last_id > i16::MAX as u32);
    sim.step();
    sim.audit().unwrap();
}

#[test]
fn law_zombies_thump_and_breach_closed_doors_and_windows_and_knockdown_on_kick() {
    let world = Arc::new(HordeWorld::open(512));
    let mut chunks = ChunkStore::new(true);
    // Build a sealed wall line at y=100 with a closed window at (100, 100)
    for x in 95..=105 {
        let bit = if x == 100 { TILE_WIN_N } else { TILE_WALL_N };
        chunks.set_tile_flags(x, 100, 0, TILE_FLOOR | bit);
    }
    assert!(!chunks.can_step_tile(100, 99, 100, 100, 0));

    let mut sim = KnoxSim::new(world, chunks, 303, 1, SimConfig::default());
    // Player stands inside at (100.5, 101.5); zombie outside at (100.5, 99.3) sees through window!
    sim.upsert_player(1, 100.5, 101.5, 0).unwrap();
    let zid = sim
        .core_mut_unrecorded()
        .spawn_active_direct(100.5, 99.3, 0, 1, 0)
        .unwrap();

    let mut saw_thump = false;
    let mut breached = false;
    for _ in 0..300 {
        let m = sim.step();
        if sim.core().active.state[0] == ZSTATE_THUMPING {
            saw_thump = true;
        }
        if m.edges_breached > 0 {
            breached = true;
            break;
        }
    }
    assert!(saw_thump, "zombie must transition to ZSTATE_THUMPING at window");
    assert!(breached, "zombie thumping must breach the window");
    assert!(sim.core().chunks.can_step_tile(100, 99, 100, 100, 0));

    // Now player kicks the zombie -> knocks it down (`ZSTATE_RAGDOLL_DOWN`)!
    let zx = sim.core().active.x[0];
    let zy = sim.core().active.y[0];
    sim.upsert_player(1, zx - 0.8, zy, 0).unwrap();
    sim.submit_input(PlayerInput {
        player_id: 1,
        seq: 1,
        move_x: 0.0,
        move_y: 0.0,
        aim_rad: 0.0,
        aim_pitch: 0.0,
        actions: ACT_KICK,
        door_north: false,
    });
    sim.step();
    assert_eq!(sim.core().active.id[0], zid);
    assert_eq!(sim.core().active.state[0], ZSTATE_RAGDOLL_DOWN);
    assert!(sim.core().active.timer[0] > 0);
    let _ = (SoundEvent::default(), TILE_DOOR_N);
}

/// A sedan driven down a road into a line of zombies: hits are booked as kills in the ledger
/// (conservation holds every tick), the car loses speed it would otherwise have kept, and the
/// run is deterministic across thread counts. Controls: impacts switched off (no kills, the car
/// keeps its speed) and a ledger off by one.
#[test]
fn law_vehicle_impacts_kill_conserve_population_and_slow_the_car_with_controls() {
    /// Live zombies whose position is inside the chassis footprint (deeper than 5 cm).
    fn inside_chassis(sim: &KnoxSim, car: usize) -> u32 {
        let b = sim.physics.vehicles[car].body_idx as usize;
        let obb = knox_box3d::Obb::new(
            sim.physics.pos[b],
            &knox_box3d::Mat3::from_quat(sim.physics.rot[b]),
            knox_box3d::Vec3::new(2.15, 0.87, 0.55),
        );
        let c = sim.core();
        (0..c.active.n)
            .filter(|&i| {
                let p = knox_box3d::Vec3::new(c.active.x[i], c.active.y[i], sim.physics.pos[b].z);
                obb.closest_point(p).1
            })
            .count() as u32
    }

    fn run(impacts: bool, threads: usize) -> (KnoxSim, u32, u32, f32, u32) {
        run_with(impacts, threads, 1.0, 420)
    }

    fn run_with(impacts: bool, threads: usize, throttle: f32, ticks: u32) -> (KnoxSim, u32, u32, f32, u32) {
        let world = Arc::new(HordeWorld::open(1024));
        let cfg = SimConfig {
            horde_stride: 1,
            ..SimConfig::default()
        };
        let mut sim = KnoxSim::new(world, ChunkStore::new(true), 303, threads, cfg);
        sim.vehicle_impacts = impacts;
        // A player far enough away that the zombies neither see nor demote.
        sim.upsert_player(1, 100.0, 170.0, 0).unwrap();
        // 40 zombies packed across the car's 1.84 m swath, x 40..60 (idle zombies wander a little).
        for k in 0..40 {
            let x = 40.0 + 0.5 * k as f32;
            let y = 99.4 + 0.4 * (k % 4) as f32;
            sim.spawn_active_direct(x, y, 0, 0, 0).unwrap();
        }
        let car = sim.spawn_vehicle(20.0, 100.0, 0, 0.0).unwrap();
        let (mut hits, mut kills, mut ghosted) = (0, 0, 0);
        for _ in 0..ticks {
            // Below `vehicle_hit_min_speed` (2.5 m/s) the car only pushes; cap the crawl there.
            let crawl = throttle < 1.0 && sim.vehicle_state(car).unwrap().1.len() > 1.8;
            sim.drive_vehicle(car, if crawl { 0.0 } else { throttle }, 0.0, 0.0);
            let m = sim.step();
            hits += m.vehicle_hits;
            kills += m.vehicle_kills;
            ghosted += inside_chassis(&sim, car);
            sim.audit().unwrap();
        }
        let speed = sim.vehicle_state(car).unwrap().1.len();
        (sim, hits, kills, speed, ghosted)
    }

    let (sim, hits, kills, speed, ghosted) = run(true, 1);
    assert_eq!(ghosted, 0, "no zombie is ever left inside the moving car");
    let killed: u64 = sim.core().ledger.killed.iter().sum();
    assert!(hits >= 5 && kills >= 5, "the car hit and killed zombies in its path: {hits} hits, {kills} kills");
    assert_eq!(killed, kills as u64, "every vehicle kill is in the ledger");
    assert_eq!(sim.core().active.n as u32, 40 - kills, "killed zombies left the live pool");

    // Crawling below the damage speed: zombies are shoved aside, never hurt, never inside the car.
    let (slow, slow_hits, _, _, slow_ghosted) = run_with(true, 1, 0.3, 1500);
    assert_eq!(slow_hits, 0, "a crawling car does not hurt");
    assert_eq!(slow_ghosted, 0, "a crawling car pushes zombies out of its way");
    assert!(slow.vehicle_state(0).unwrap().0.x > 45.0, "and it crawled into the crowd");
    let (_, _, _, _, slow_ctl_ghosted) = run_with(false, 1, 0.3, 1500);
    assert!(slow_ctl_ghosted > 0, "[control] impacts off: the crawling car overlaps zombies");

    let (ctl, ctl_hits, ctl_kills, ctl_speed, ctl_ghosted) = run(false, 1);
    assert_eq!((ctl_hits, ctl_kills), (0, 0), "[control] impacts off: nothing is hit");
    assert!(ctl_ghosted > 0, "[control] impacts off: the car drives through zombies, and the check sees it");
    assert_eq!(ctl.core().active.n, 40);
    assert!(speed < ctl_speed - 0.5, "hits cost the car speed: {speed} vs {ctl_speed} m/s");

    // Same run on 4 worker threads ends in the same state.
    let (sim4, ..) = run(true, 4);
    assert_eq!(sim.state_hash(), sim4.state_hash(), "1 thread vs 4 threads");
    assert_ne!(sim.state_hash(), ctl.state_hash(), "[control] the hash sees the difference");

    // Ledger control: one phantom kill must fail the audit.
    let mut bad = sim;
    bad.core_mut_unrecorded().ledger.killed[0] += 1;
    assert!(bad.audit().is_err());
}

/// Flow fields: a sprinter on the far side of a 42-tile wall from a shouting player walks round
/// the end of the wall and reaches the player; with a door in the wall it goes to the door and
/// thumps through it instead of the wall. Control: flow fields off, it presses into the wall and
/// is still on the wrong side when the time is up.
#[test]
fn law_flow_fields_route_zombies_around_walls_and_to_doors_with_control() {
    use knox_sim::{ACT_SHOUT, KIND_SPRINTER};
    use knox_world::TILE_DOOR_N as DOOR_N;

    struct Outcome {
        reached_at: Option<u64>,
        final_y: f32,
        wall_hits: u32,
        door_breached: bool,
        builds: u64,
        hash: u64,
    }

    fn run(flow: bool, door: bool, threads: usize) -> Outcome {
        let mut chunks = ChunkStore::new(true);
        // Wall along y = 50 from x = 20 to 62 (north edges of row 50). Open ground beyond x = 62.
        for x in 20..62 {
            let bits = if door && x == 44 { TILE_FLOOR | DOOR_N } else { TILE_FLOOR | TILE_WALL_N };
            chunks.set_tile_flags(x, 50, 0, bits);
        }
        let world = Arc::new(HordeWorld::open(1024));
        let cfg = SimConfig {
            horde_stride: 1,
            flow_fields: flow,
            ..SimConfig::default()
        };
        let mut sim = KnoxSim::new(world, chunks, 404, threads, cfg);
        sim.upsert_player(1, 40.5, 53.5, 0).unwrap();
        sim.spawn_active_direct(40.5, 46.5, 0, KIND_SPRINTER, 0).unwrap();
        let mut out = Outcome { reached_at: None, final_y: 0.0, wall_hits: 0, door_breached: false, builds: 0, hash: 0 };
        for t in 0..1200u64 {
            sim.submit_input(PlayerInput {
                player_id: 1,
                seq: (t + 1) as u32,
                move_x: 0.0,
                move_y: 0.0,
                aim_rad: 0.0,
                aim_pitch: 0.0,
                actions: if t % 30 == 0 { ACT_SHOUT } else { 0 },
                door_north: false,
            });
            let m = sim.step();
            sim.audit().unwrap();
            out.builds += m.flow_builds as u64;
            let c = sim.core();
            if c.active.n == 1 {
                let (zx, zy) = (c.active.x[0], c.active.y[0]);
                if out.reached_at.is_none() && (zx - 40.5).powi(2) + (zy - 53.5).powi(2) < 1.0 {
                    out.reached_at = Some(t);
                }
                out.final_y = zy;
            }
        }
        let c = sim.core();
        for (k, _) in c.chunks.edges_iter() {
            if k.tx != 44 || !door {
                out.wall_hits += 1;
            }
        }
        out.door_breached = c.chunks.tile_flags(44, 50, 0) & knox_world::chunk::TILE_BREACHED_N != 0;
        out.hash = sim.state_hash();
        out
    }

    let around = run(true, false, 1);
    assert!(around.reached_at.is_some_and(|t| t < 1000), "walked round the wall to the player: {:?}", around.reached_at);
    assert_eq!(around.wall_hits, 0, "it never pressed into the wall");
    assert!(around.builds > 0);

    let via_door = run(true, true, 1);
    assert!(via_door.door_breached, "went to the door and broke it");
    assert_eq!(via_door.wall_hits, 0, "thumped the door, not the wall");
    assert!(via_door.reached_at.is_some(), "and reached the player through it");

    let stuck = run(false, false, 1);
    assert!(stuck.reached_at.is_none(), "[control] without flow fields it never arrives");
    assert!(stuck.final_y < 50.0, "[control] still on the far side: y = {}", stuck.final_y);
    assert!(stuck.wall_hits > 0, "[control] it pressed into the wall instead");

    // Deterministic across thread counts.
    assert_eq!(run(true, true, 4).hash, via_door.hash);
}

/// A flow field follows the walls: knocking a hole in the wall in front of a chasing zombie
/// shortens the field's path at once (per-window revision), and a change far outside the
/// window rebuilds nothing.
#[test]
fn law_flow_fields_rebuild_when_walls_in_their_window_change() {
    use knox_sim::{ACT_SHOUT, KIND_WALKER};
    let mut chunks = ChunkStore::new(true);
    for x in 20..62 {
        chunks.set_tile_flags(x, 50, 0, TILE_FLOOR | TILE_WALL_N);
    }
    let world = Arc::new(HordeWorld::open(1024));
    let cfg = SimConfig {
        horde_stride: 1,
        ..SimConfig::default()
    };
    let mut sim = KnoxSim::new(world, chunks, 505, 1, cfg);
    sim.upsert_player(1, 40.5, 53.5, 0).unwrap();
    sim.spawn_active_direct(40.5, 46.5, 0, KIND_WALKER, 0).unwrap();
    let step = |sim: &mut KnoxSim, t: u32| {
        sim.submit_input(PlayerInput {
            player_id: 1,
            seq: t + 1,
            move_x: 0.0,
            move_y: 0.0,
            aim_rad: 0.0,
            aim_pitch: 0.0,
            actions: if t % 30 == 0 { ACT_SHOUT } else { 0 },
            door_north: false,
        });
        sim.step()
    };
    for t in 0..5 {
        step(&mut sim, t);
    }
    let before = sim.core().flow.probe(0, 40, 46).expect("field for the player").0;
    assert!(before > 30, "round the end of the wall: cost {before}");
    // A change 500 tiles away: no rebuild.
    sim.core_mut_unrecorded().chunks.set_tile_flags(540, 540, 0, TILE_FLOOR | TILE_WALL_N);
    let m = step(&mut sim, 5);
    assert_eq!(m.flow_builds, 0, "a wall far outside the window rebuilds nothing");
    // Knock out the wall tile in front of the zombie.
    sim.core_mut_unrecorded().chunks.set_tile_flags(40, 50, 0, TILE_FLOOR);
    let m = step(&mut sim, 6);
    assert_eq!(m.flow_builds, 1, "the field under the change is rebuilt");
    let after = sim.core().flow.probe(0, 40, 46).unwrap().0;
    assert!(after <= 16, "straight through the hole now: cost {after} (was {before})");
}

/// A recording replayed into a fresh sim of the same config reproduces `state_hash` after every
/// tick, at 1 and at 4 threads. Control: the same recording without one input made at tick 150
/// matches up to tick 149 and then diverges.
#[test]
fn law_replay_reproduces_every_tick_and_a_dropped_input_diverges() {
    fn make(threads: usize) -> KnoxSim {
        let world = Arc::new(HordeWorld::open(2048));
        let cfg = SimConfig {
            horde_stride: 1,
            per_player_active_cap: 40,
            per_player_promote_budget: 15,
            ..SimConfig::default()
        };
        KnoxSim::new(world, ChunkStore::new(true), 909, threads, cfg)
    }
    fn replay(threads: usize, recs: &[Record]) -> Vec<u64> {
        let mut b = make(threads);
        let mut hs = Vec::new();
        for r in recs {
            b.apply(r.call);
            if matches!(r.call, Call::Step) {
                hs.push(b.state_hash());
            }
        }
        hs
    }
    for threads in [1usize, 4] {
        let mut a = make(threads);
        a.start_recording(1 << 16);
        a.seed_hordes(20_000, [0.55, 0.25, 0.10, 0.10]);
        for pid in 1..=6 {
            a.upsert_player(pid, 900.0 + pid as f32 * 12.0, 900.0, 0).unwrap();
        }
        let car = a.spawn_vehicle(880.0, 880.0, 0, 0.3);
        let mut hashes = Vec::new();
        let mut r = 0x1234_5678_9ABC_DEF1u64;
        for t in 0..240u32 {
            for pid in 1..=6u32 {
                r ^= r << 13;
                r ^= r >> 7;
                r ^= r << 17;
                a.submit_input(PlayerInput {
                    player_id: pid,
                    seq: t * 8 + 1,
                    move_x: ((r % 200) as f32 - 100.0) / 100.0,
                    move_y: (((r >> 8) % 200) as f32 - 100.0) / 100.0,
                    aim_rad: ((r >> 16) % 628) as f32 / 100.0,
                    actions: if r % 5 == 0 { ACT_FIRE } else { 0 },
                    ..Default::default()
                });
            }
            if t % 40 == 0 {
                a.emit_sound(SoundEvent { x: 930.0, y: 900.0, z: 0, radius: 30.0, source_player: 1 });
            }
            if let Some(c) = car {
                a.drive_vehicle(c, 0.4, 0.1, 0.0);
            }
            if t == 120 {
                a.remove_player(3);
            }
            a.step();
            hashes.push(a.state_hash());
        }
        a.stop_recording();
        assert!(a.recording().exact(), "threads {threads}: recording dropped calls");
        let recs = a.recording().records().to_vec();
        assert_eq!(recs.iter().filter(|r| matches!(r.call, Call::Step)).count(), 240);
        assert_eq!(replay(threads, &recs), hashes, "threads {threads}: replay differs from the run");

        // Control: drop player 1's input of tick 150.
        let k = recs
            .iter()
            .position(|r| r.tick == 150 && matches!(r.call, Call::Input(i) if i.player_id == 1))
            .expect("an input at tick 150");
        let mut cut = recs.clone();
        cut.remove(k);
        let hb = replay(threads, &cut);
        let first = hb.iter().zip(&hashes).position(|(x, y)| x != y);
        assert_eq!(first, Some(150), "threads {threads}: dropping an input of tick 150 diverged at {first:?}");
    }
}

/// `state_hash` sees the world store: one door's health changed in the `ChunkStore` changes the
/// world part and the whole hash. Control: the actors part (all `state_hash` covered before)
/// does not change, so the old hash was blind to it.
#[test]
fn law_state_hash_covers_door_damage_with_control() {
    let world = Arc::new(HordeWorld::open(512));
    let mut chunks = ChunkStore::new(true);
    for tx in 100..110 {
        chunks.set_tile_flags(tx, 100, 0, TILE_FLOOR);
    }
    chunks.set_tile_flags(104, 100, 0, TILE_FLOOR | TILE_DOOR_N);
    let mk = |chunks: ChunkStore| KnoxSim::new(Arc::clone(&world), chunks, 77, 1, SimConfig::default());
    let a = mk(chunks.clone());
    let mut b = mk(chunks);
    assert_eq!(a.state_hash(), b.state_hash());
    let _ = b.core_mut_unrecorded().chunks.damage_edge(104, 100, 0, true, 1);
    let (pa, pb) = (a.state_hash_parts(), b.state_hash_parts());
    assert_eq!(pa[0], pb[0], "control: the actors part must not see the store");
    assert_ne!(pa[1], pb[1], "the world part missed one door's damage");
    assert_ne!(a.state_hash(), b.state_hash());
}

/// A player shut in a small room; a zombie outside hears shots and thumps the north wall at x=100.
/// Returns every breached edge the sim reported, the held thumps, and whether the edge at
/// (100, 100) north is passable at the end.
fn shut_in_room(walls_hold: bool, window: bool, ticks: u32) -> (Vec<knox_world::EdgeKey>, u64, bool) {
    use knox_world::TILE_WALL_W;
    let world = Arc::new(HordeWorld::open(512));
    let mut chunks = ChunkStore::new(true);
    // Interior x 98..=102, y 100..=102: north edges on row 100, south edges on row 103, west
    // edges on column 98, east edges on column 103.
    for x in 98..=102 {
        let north = if window && x == 100 { TILE_WIN_N } else { TILE_WALL_N };
        chunks.set_tile_flags(x, 100, 0, TILE_FLOOR | north);
        chunks.set_tile_flags(x, 103, 0, TILE_FLOOR | TILE_WALL_N);
    }
    for y in 100..=102 {
        let f = chunks.tile_flags(98, y, 0);
        chunks.set_tile_flags(98, y, 0, f | TILE_FLOOR | TILE_WALL_W);
        chunks.set_tile_flags(103, y, 0, TILE_FLOOR | TILE_WALL_W);
    }
    let cfg = SimConfig { walls_hold, ..SimConfig::default() };
    let mut sim = KnoxSim::new(world, chunks, 404, 1, cfg);
    sim.upsert_player(1, 100.5, 101.5, 0).unwrap();
    sim.core_mut_unrecorded().spawn_active_direct(100.5, 99.3, 0, 1, 0).unwrap();
    let (mut breached, mut held) = (Vec::new(), 0u64);
    for t in 0..ticks {
        sim.submit_input(PlayerInput {
            player_id: 1,
            seq: t + 1,
            move_x: 0.0,
            move_y: 0.0,
            aim_rad: 0.0,
            aim_pitch: 0.0,
            actions: if t % 30 == 0 { ACT_FIRE } else { 0 },
            door_north: false,
        });
        let m = sim.step();
        held += m.edges_held as u64;
        assert_eq!(m.edges_breached as usize, sim.core().breached_edges.len());
        breached.extend_from_slice(&sim.core().breached_edges);
    }
    (breached, held, sim.core().chunks.can_step_tile(100, 99, 100, 100, 0))
}

/// `SimConfig::walls_hold`: a zombie thumping a plain wall for 60 s never breaks it, and the
/// thumps are counted as held. Controls: without the switch the same wall breaks (and is the one
/// edge reported in `breached_edges`); with the switch a window in that wall still breaks.
#[test]
fn law_walls_hold_leaves_walls_standing_but_not_windows_with_control() {
    let key = knox_world::EdgeKey { tx: 100, ty: 100, z: 0, north: true };
    let (b, held, open) = shut_in_room(true, false, 3_600);
    assert!(b.is_empty(), "walls_hold: no wall may break, got {b:?}");
    assert!(held > 20, "the zombie must have thumped the wall ({held} held thumps)");
    assert!(!open);

    let (b, held, open) = shut_in_room(false, false, 3_600);
    assert_eq!(held, 0);
    assert_eq!(b, vec![key], "control: without walls_hold the thumped wall breaks");
    assert!(open);

    let (b, _, open) = shut_in_room(true, true, 3_600);
    assert_eq!(b, vec![key], "walls_hold still lets the window break");
    assert!(open);
}

/// A dead player must be removed from the horde tier so nearby hordes do not promote zombies
/// into `ActiveSoA` only to be demoted right back on every horde sync.
/// Control: an alive player at the same spot promotes zombies and keeps them active.
#[test]
fn law_dead_player_does_not_thrash_horde_promotion_with_control() {
    let run = |kill_player: bool| -> (u64, u64, usize) {
        let world = Arc::new(HordeWorld::open(512));
        let cfg = SimConfig { horde_stride: 2, ..SimConfig::default() };
        let mut sim = KnoxSim::new(world, ChunkStore::new(true), 909, 1, cfg);
        sim.seed_hordes(4_000, [1.0, 0.0, 0.0, 0.0]);
        sim.upsert_player(1, 256.0, 256.0, 0).unwrap();
        for _ in 0..20 {
            sim.step();
        }
        if kill_player {
            let core = sim.core_mut_unrecorded();
            core.players.flags[0] &= !knox_sim::PFLAG_ALIVE;
            core.players.hp[0] = 0;
        }
        // Let any existing active zombies demote once.
        for _ in 0..10 {
            sim.step();
        }
        let p0 = sim.core().ledger.promoted_total;
        let d0 = sim.core().ledger.demoted_total;
        for _ in 0..40 {
            sim.step();
        }
        sim.audit().expect("conservation audit");
        (
            sim.core().ledger.promoted_total - p0,
            sim.core().ledger.demoted_total - d0,
            sim.core().active.n,
        )
    };

    let (dead_prom, dead_dem, dead_active) = run(true);
    assert_eq!(dead_prom, 0, "dead player must not promote new zombies (promoted {dead_prom})");
    assert_eq!(dead_dem, 0, "dead player must not thrash demotions (demoted {dead_dem})");
    assert_eq!(dead_active, 0, "dead player should leave 0 active zombies");

    let (_, _, alive_active) = run(false);
    assert!(alive_active > 0, "control: alive player must keep zombies active");
}
