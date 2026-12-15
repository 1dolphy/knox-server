//! `knox-bench`: Extreme-population 60 Hz benchmark, process-wide zero-allocation verifier,
//! single- vs multi-thread bit-for-bit determinism verifier, and PNG map visualizer.
//!
//! Installs a global atomic `CountingAlloc` so every `alloc`, `dealloc`, and `realloc` on the
//! main thread AND all worker threads is counted directly.

use std::alloc::{GlobalAlloc, Layout, System};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use knox_horde::World as HordeWorld;
use knox_net::ParallelAoiPacker;
use knox_save::{capture_raw_snapshot_into, seal_snapshot_trailer};
use knox_sim::{
    ACT_FIRE, ACT_KICK, ACT_MELEE, ACT_SPRINT, KnoxSim, PlayerInput, SimConfig,
};
use knox_world::ChunkStore;
use knox_world::math::sin_cos_det;

struct CountingAlloc;
static ALLOC_CALLS: AtomicU64 = AtomicU64::new(0);

// SAFETY: Forwards every allocation call unchanged to `std::alloc::System`.
unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOC_CALLS.fetch_add(1, Ordering::Relaxed);
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        ALLOC_CALLS.fetch_add(1, Ordering::Relaxed);
        unsafe { System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        ALLOC_CALLS.fetch_add(1, Ordering::Relaxed);
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc;

fn parse_arg(args: &[String], flag: &str, default: &str) -> String {
    args.windows(2)
        .find(|w| w[0] == flag)
        .map(|w| w[1].clone())
        .unwrap_or_else(|| default.to_string())
}

fn percentile(sorted: &[u64], pct: usize) -> u64 {
    sorted
        .get(sorted.len().saturating_sub(1) * pct / 100)
        .copied()
        .unwrap_or(0)
}

fn spawn_players_across_map(sim: &mut KnoxSim, players: u32) {
    let world = Arc::clone(&sim.core().world);
    let n_pois = world.pois.len();
    let (ew, eh) = world.extent();
    for pid in 1..=players {
        let (bx, by) = if n_pois > 0 {
            let poi = world.pois[(pid as usize) % n_pois];
            let ring = 12.0 + ((pid / (n_pois as u32).max(1)) % 18) as f32 * 6.0;
            let (sy, cx) = sin_cos_det(pid as f32 * 2.399_963);
            (poi.x + cx * ring, poi.y + sy * ring)
        } else {
            (
                ew * 0.15 + ((pid * 97) % (ew as u32 * 7 / 10).max(1)) as f32,
                eh * 0.15 + ((pid * 53) % (eh as u32 * 7 / 10).max(1)) as f32,
            )
        };
        let (wx, wy) = world
            .ground
            .nearest(bx, by, 24, |i| knox_horde::ground::walkable(world.ground.cells[i] & 7))
            .map_or((bx, by), |i| world.ground.centre(i));
        sim.upsert_player(pid, wx, wy, 0).expect("player slot");
    }
}

fn feed_tick_inputs(sim: &mut KnoxSim, tick: u32, immortal_bots: bool) {
    let np = sim.core().players.n;
    if immortal_bots {
        sim.restore_players(100);
    }
    for slot in 0..np {
        let pid = sim.core().players.id[slot];
        let ang = ((tick as f32) * 0.03 + (pid as f32) * 0.618).rem_euclid(core::f32::consts::TAU);
        let (sy, cx) = sin_cos_det(ang);
        let mut actions = if pid & 1 == 0 { ACT_SPRINT } else { 0 };
        // Stagger gunfire, melee, and kicks across the 2,000 players!
        if (tick + pid) % 90 == 0 {
            actions |= ACT_FIRE;
        } else if (tick + pid) % 67 == 0 {
            actions |= ACT_MELEE;
        } else if (tick + pid) % 113 == 0 {
            actions |= ACT_KICK;
        }
        sim.submit_input(PlayerInput {
            player_id: pid,
            seq: tick + 1,
            move_x: cx,
            move_y: sy,
            aim_rad: ang,
            aim_pitch: if pid % 3 == 0 { 0.18 } else { 0.0 },
            actions,
            door_north: false,
        });
    }
}

fn run_determinism_mode(world: Arc<HordeWorld>) {
    let cfg = SimConfig {
        max_players: 512,
        max_active_zombies: 30_000,
        max_hordes: 65_536,
        horde_stride: 2,
        ..SimConfig::default()
    };

    let run = |threads: usize| -> u64 {
        let mut sim = KnoxSim::new(
            Arc::clone(&world),
            ChunkStore::new(true),
            0xD37E_2026_CAFE_BEEF,
            threads,
            cfg,
        );
        sim.seed_hordes(250_000, [0.70, 0.20, 0.05, 0.05]);
        spawn_players_across_map(&mut sim, 256);
        for t in 0..90 {
            feed_tick_inputs(&mut sim, t, false);
            sim.step();
        }
        sim.audit().expect("determinism audit");
        sim.state_hash()
    };

    let h1 = run(1);
    let h8 = run(8);
    println!(
        "{{\"mode\":\"determinism\",\"hash_1t\":{},\"hash_8t\":{},\"equal\":{}}}",
        h1,
        h8,
        h1 == h8
    );
    if h1 != h8 {
        std::process::exit(1);
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let mode = parse_arg(&args, "--mode", "extreme");
    let world_path = parse_arg(&args, "--world", "-");
    let players: u32 = parse_arg(&args, "--players", "2000").parse().unwrap_or(2_000);
    let active_target: usize = parse_arg(&args, "--active", "100000")
        .parse()
        .unwrap_or(100_000);
    let horde_zombies: u64 = parse_arg(&args, "--hordes", "4000000")
        .parse()
        .unwrap_or(4_000_000);
    let threads: usize = parse_arg(&args, "--threads", "8").parse().unwrap_or(8);
    let warmup: u32 = parse_arg(&args, "--warmup", "24").parse().unwrap_or(24);
    let measured: u32 = parse_arg(&args, "--ticks", "120").parse().unwrap_or(120);
    let png_out = parse_arg(&args, "--png", "");
    let vehicles: usize = parse_arg(&args, "--vehicles", "0").parse().unwrap_or(0);
    let flow_on = parse_arg(&args, "--flow", "1") != "0";
    let flow_fields: usize = parse_arg(&args, "--flow-fields", "256").parse().unwrap_or(256);
    let flow_budget: usize = parse_arg(&args, "--flow-budget", "32").parse().unwrap_or(32);

    let world = if world_path != "-" && Path::new(&world_path).exists() {
        Arc::new(HordeWorld::load(Path::new(&world_path)).expect("load world"))
    } else {
        Arc::new(HordeWorld::open(4096))
    };

    if mode == "determinism" {
        run_determinism_mode(world);
        return;
    }

    let alloc_before_init = ALLOC_CALLS.load(Ordering::Relaxed);
    let mut cfg = SimConfig::extreme_mmo();
    cfg.max_players = (players as usize + 64).max(2_048);
    cfg.max_active_zombies = (active_target + 16_000).max(120_000);
    cfg.max_hordes = 340_000;
    cfg.per_player_active_cap = ((active_target / (players as usize).max(1)) as u16 + 2).max(52);
    cfg.per_player_promote_budget = 12;
    cfg.horde_stride = 6; // 10 Hz map-wide unseen horde updates, 60 Hz active simulation!
    cfg.max_vehicles = vehicles.max(1);
    cfg.flow_fields = flow_on;
    cfg.flow_max_fields = flow_fields;
    cfg.flow_max_builds_per_tick = flow_budget;

    let mut sim = KnoxSim::new(
        Arc::clone(&world),
        ChunkStore::new(true),
        0x4B4E_4F58_5343_414C,
        threads,
        cfg,
    );
    let alloc_after_init = ALLOC_CALLS.load(Ordering::Relaxed);
    assert!(
        alloc_after_init > alloc_before_init,
        "[control] CountingAlloc must observe startup allocations"
    );

    // Seed 4,000,000 map-wide horde zombies + 2,000 players + pre-populate 100,000 active near-player zombies!
    let seeded_horde = sim.seed_hordes(horde_zombies, [0.68, 0.22, 0.05, 0.05]);
    spawn_players_across_map(&mut sim, players);

    // Seed active zombies directly around the 2,000 players up to `active_target` so the benchmark
    // immediately stresses ALL 100,000+ active near-player zombies + 4,000,000 horde zombies simultaneously!
    {
        let np = sim.core().players.n.max(1);
        for zi in 0..(active_target + 2_000) {
            let pslot = zi % np;
            let px = sim.core().players.x[pslot];
            let py = sim.core().players.y[pslot];
            let ring = 26.0 + ((zi / np) % 45) as f32 * 1.1;
            let (sy, cx) = sin_cos_det(zi as f32 * 1.618_034);
            let sx = px + cx * ring;
            let sy_w = py + sy * ring;
            let (wx, wy) = if knox_horde::ground::walkable(world.ground.class_at(sx, sy_w)) {
                (sx, sy_w)
            } else {
                (px, py)
            };
            if let Some(id) = sim.spawn_active_direct(wx, wy, 0, (zi & 3) as u8, 1) {
                let slot = sim.core().active.n - 1;
                debug_assert_eq!(sim.core().active.id[slot], id);
                sim.set_near_player_hint(slot, pslot as u16);
            }
        }
    }

    // Vehicles: one beside each of the first `vehicles` players, driven in circles through the
    // zombies around them (impacts, pushes and kills happen inside the measured ticks).
    for v in 0..vehicles {
        let np = sim.core().players.n.max(1);
        let p = v % np;
        let (px, py) = (sim.core().players.x[p], sim.core().players.y[p]);
        let _ = sim.spawn_vehicle(px + 6.0, py, 0, 1.2 * v as f32);
    }

    // Pre-allocate parallel zero-alloc AOI packer for all 2,000 connected clients + snapshot buffers!
    let aoi_packer = ParallelAoiPacker::new(threads, players as usize);
    let mut horde_save_scratch = Vec::with_capacity(24 << 20);
    let mut world_save_buf = Vec::with_capacity(48 << 20);

    // Warmup ticks (warms worker pools, spatial touched-bucket vectors, and baseline tables)
    let drive = |sim: &mut KnoxSim, t: u32| {
        for v in 0..sim.physics.vehicles.len() {
            let steer = 0.35 * if (v as u32 + t / 240) % 2 == 0 { 1.0 } else { -1.0 };
            sim.drive_vehicle(v, 0.8, steer, 0.0);
        }
    };
    for t in 0..warmup {
        feed_tick_inputs(&mut sim, t, true);
        drive(&mut sim, t);
        sim.step();
        let _ = aoi_packer.pack_staggered(sim.core_arc(), &sim.horde, 2, t as usize, 5);
    }
    // Warm up zero-alloc snapshot buffers once before zero-alloc measurement window
    capture_raw_snapshot_into(&sim, &mut horde_save_scratch, &mut world_save_buf);
    seal_snapshot_trailer(&mut world_save_buf);

    let mut sim_us = Vec::with_capacity(measured as usize);
    let mut net_us = Vec::with_capacity(measured as usize);
    let mut total_us = Vec::with_capacity(measured as usize);
    let mut total_bytes_packed = 0u64;
    let mut total_packets_packed = 0u64;
    let mut total_delta_suppressed = 0u64;
    let (mut flow_builds, mut flow_fields_max, mut veh_hits, mut veh_kills, mut veh_contacts) = (0u64, 0u32, 0u64, 0u64, 0u64);
    let mut flow_build_ticks = Vec::with_capacity(measured as usize);
    let mut flow_denied_max = 0u32;
    let mut phase_samples: Vec<Vec<u32>> = (0..knox_sim::entities::PHASES).map(|_| Vec::with_capacity(measured as usize)).collect();
    let mut flow_deferred_max = 0u32;
    let mut flow_build_us = Vec::with_capacity(measured as usize);

    // === ZERO-ALLOCATION MEASURED WINDOW ===
    let allocs_start = ALLOC_CALLS.load(Ordering::Relaxed);

    for m_idx in 0..measured {
        let t = warmup + m_idx;
        let tick_t0 = Instant::now();
        feed_tick_inputs(&mut sim, t, true);
        drive(&mut sim, t);
        let metrics = sim.step();
        let sim_elapsed = tick_t0.elapsed().as_micros() as u64;
        flow_builds += metrics.flow_builds as u64;
        flow_build_ticks.push(metrics.flow_builds as u64);
        flow_build_us.push(metrics.flow_build_us as u64);
        flow_fields_max = flow_fields_max.max(metrics.flow_fields);
        flow_denied_max = flow_denied_max.max(metrics.flow_fields_denied);
        for (k, v) in metrics.phase_us.iter().enumerate() {
            phase_samples[k].push(*v);
        }
        flow_deferred_max = flow_deferred_max.max(metrics.flow_builds_deferred);
        veh_hits += metrics.vehicle_hits as u64;
        veh_kills += metrics.vehicle_kills as u64;
        veh_contacts += metrics.vehicle_contacts as u64;

        let net_t0 = Instant::now();
        // 30 Hz staggered snapshots across 2,000 players = 1,000 client AOI snapshots every tick in parallel!
        let (pkts, bytes, supp) =
            aoi_packer.pack_staggered(sim.core_arc(), &sim.horde, 2, t as usize, 5);
        total_packets_packed += pkts;
        total_bytes_packed += bytes;
        total_delta_suppressed += supp;
        let net_elapsed = net_t0.elapsed().as_micros() as u64;

        sim_us.push(sim_elapsed);
        net_us.push(net_elapsed);
        total_us.push(sim_elapsed + net_elapsed);
    }

    // Measure zero-allocation tick-thread snapshot capture latency (`ZeroStallSaver` tick-thread work)!
    let save_t0 = Instant::now();
    capture_raw_snapshot_into(&sim, &mut horde_save_scratch, &mut world_save_buf);
    let save_capture_us = save_t0.elapsed().as_micros() as u64;
    // The horde tier's share of the full synchronous capture above, timed alone (diagnostic).
    let horde_save_t0 = Instant::now();
    horde_save_scratch.clear();
    sim.horde.view().save(&mut horde_save_scratch);
    let horde_save_us = horde_save_t0.elapsed().as_micros() as u64;
    let horde_save_bytes = horde_save_scratch.len();

    let allocs_in_measured_window = ALLOC_CALLS.load(Ordering::Relaxed) - allocs_start;
    // State of the measured run, read before the save below steps extra ticks.
    // (One horde lock at a time: `view()` guards must not overlap.)
    let final_hash = sim.state_hash();
    let horde_step_us = sim.horde.view().last_step_ns.map(|v| v / 1_000);
    let horde_end = {
        let h = sim.horde.view();
        (h.zombies(), h.hordes())
    };
    // A real save through `ZeroStallSaver`: what it costs the tick thread (trigger + every poll),
    // and the ticks it spans. Outside the zero-allocation window (the target path allocates).
    let (save_tick_max_us, save_ticks) = {
        let mut saver = knox_save::ZeroStallSaver::new(32 << 20);
        let path = Path::new(&world_path).with_extension("bench.knoxsave");
        let t0 = Instant::now();
        let mut worst = t0.elapsed().as_micros() as u64;
        let _ = saver.trigger_save(&mut sim, &path);
        worst = worst.max(t0.elapsed().as_micros() as u64);
        let mut ticks = 0u32;
        let done_before = saver.completed_saves();
        while ticks < 120 {
            feed_tick_inputs(&mut sim, warmup + measured + ticks, true);
            sim.step();
            let p0 = Instant::now();
            let handed = saver.poll(&mut sim);
            worst = worst.max(p0.elapsed().as_micros() as u64);
            ticks += 1;
            if handed {
                break;
            }
        }
        let _ = saver.flush(&mut sim);
        let _ = std::fs::remove_file(&path);
        assert!(saver.completed_saves() > done_before, "bench save did not complete");
        (worst, ticks)
    };
    // Formatting the phase report allocates, so it comes after the count.
    let phases_json = {
        let mut parts = Vec::new();
        for (k, name) in knox_sim::entities::PHASE_NAMES.iter().enumerate() {
            let mut v: Vec<u64> = phase_samples[k].iter().map(|&x| x as u64).collect();
            v.sort_unstable();
            parts.push(format!("\"{name}\":[{},{},{}]", percentile(&v, 50), percentile(&v, 99), v.last().copied().unwrap_or(0)));
        }
        format!("{{{}}}", parts.join(","))
    };
    // === END ZERO-ALLOCATION MEASURED WINDOW ===

    seal_snapshot_trailer(&mut world_save_buf);

    sim.audit().expect("post-benchmark conservation & terrain audit");

    if !png_out.is_empty() {
        let tpp = (world.extent().0 / 1400.0).max(1.0);
        let view = knox_horde::render::View::whole(&world, tpp);
        let mut img = knox_horde::render::ground(&world, &view);
        knox_horde::render::overlay(&mut img, &view, &sim.horde.view());
        // Also plot active near-player zombies in bright lime
        for zi in 0..sim.core().active.n {
            let ax = ((sim.core().active.x[zi] - view.x0) / view.tiles_per_px) as i32;
            let ay = ((sim.core().active.y[zi] - view.y0) / view.tiles_per_px) as i32;
            img.put(ax, ay, [180, 255, 80]);
        }
        std::fs::write(&png_out, img.png()).expect("write overview PNG");
    }

    sim_us.sort_unstable();
    net_us.sort_unstable();
    total_us.sort_unstable();

    let budget_60hz_us = 16_667u64;
    let total_p50 = percentile(&total_us, 50);
    let total_p99 = percentile(&total_us, 99);
    let total_max = total_us.last().copied().unwrap_or(0);

    println!(
        "{{\"mode\":\"extreme\",\"threads\":{},\"players\":{},\"active_zombies_end\":{},\
         \"horde_zombies_end\":{},\"hordes_end\":{},\"seeded_horde\":{},\
         \"kills\":{},\"headshots\":{},\
         \"measured_ticks\":{},\"allocator_calls_in_measured_ticks\":{},\
         \"sim_median_us\":{},\"sim_p99_us\":{},\
         \"aoi_net_median_us\":{},\"aoi_net_p99_us\":{},\
         \"total_tick_median_us\":{},\"total_tick_p99_us\":{},\"total_tick_max_us\":{},\
         \"budget_60hz_us\":{},\"headroom_x\":{:.2},\
         \"snapshot_capture_us\":{},\"snapshot_bytes\":{},\"snapshot_horde_us\":{},\"snapshot_horde_bytes\":{},\"zero_stall_save_tick_thread_max_us\":{},\"zero_stall_save_ticks\":{},\
         \"packets_packed\":{},\"avg_packet_bytes\":{:.1},\"delta_zero_suppressed\":{},\
         \"flow_enabled\":{},\"flow_builds_measured\":{},\"flow_builds_per_tick_p99\":{},\"flow_fields_max\":{},\"flow_players_denied_max\":{},\"flow_budget\":{},\"flow_builds_deferred_max\":{},\"flow_build_us_median\":{},\"flow_build_us_p99\":{},\
         \"vehicles\":{},\"vehicle_contacts\":{},\"vehicle_hits\":{},\"vehicle_kills\":{},\
         \"phases_us_p50_p99_max\":{},\"horde_step_begin_parallel_end_us_last\":{:?},\"state_hash\":{},\"audit_ok\":true}}",
        threads,
        sim.core().players.n,
        sim.core().active.n,
        horde_end.0,
        horde_end.1,
        seeded_horde,
        sim.core().ledger.total_killed(),
        sim.core().ledger.headshots_total,
        measured,
        allocs_in_measured_window,
        percentile(&sim_us, 50),
        percentile(&sim_us, 99),
        percentile(&net_us, 50),
        percentile(&net_us, 99),
        total_p50,
        total_p99,
        total_max,
        budget_60hz_us,
        budget_60hz_us as f64 / (total_p50.max(1) as f64),
        save_capture_us,
        world_save_buf.len(),
        horde_save_us,
        horde_save_bytes,
        save_tick_max_us,
        save_ticks,
        total_packets_packed,
        total_bytes_packed as f64 / (total_packets_packed.max(1) as f64),
        total_delta_suppressed,
        flow_on,
        flow_builds,
        {
            flow_build_ticks.sort_unstable();
            percentile(&flow_build_ticks, 99)
        },
        flow_fields_max,
        flow_denied_max,
        flow_budget,
        flow_deferred_max,
        {
            flow_build_us.sort_unstable();
            percentile(&flow_build_us, 50)
        },
        percentile(&flow_build_us, 99),
        sim.physics.vehicles.len(),
        veh_contacts,
        veh_hits,
        veh_kills,
        phases_json,
        horde_step_us,
        final_hash,
    );

    if allocs_in_measured_window != 0 {
        eprintln!(
            "ZERO-ALLOCATION VIOLATION: {} allocator calls during measured ticks!",
            allocs_in_measured_window
        );
        std::process::exit(1);
    }
}
