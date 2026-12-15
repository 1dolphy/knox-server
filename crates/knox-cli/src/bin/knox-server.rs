//! `knox-server`: Standalone 60 Hz dedicated server over non-blocking UDP sockets (`#![forbid(unsafe_code)]`).

#![forbid(unsafe_code)]

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use knox_horde::World as HordeWorld;
use knox_net::UdpServerNode;
use knox_save::ZeroStallSaver;
use knox_sim::{KnoxSim, SimConfig};
use knox_world::{Chunk, ChunkStore, TILE_DOOR_N, TILE_FLOOR, TILE_STAIRS, TILE_WALL_N};

fn parse_arg(args: &[String], flag: &str, default: &str) -> String {
    args.windows(2)
        .find(|w| w[0] == flag)
        .map(|w| w[1].clone())
        .unwrap_or_else(|| default.to_string())
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let bind_addr = parse_arg(&args, "--bind", "127.0.0.1:27410");
    let world_path = parse_arg(&args, "--world", "-");
    let zombies: u64 = parse_arg(&args, "--zombies", "250000").parse().unwrap_or(250_000);
    let threads: usize = parse_arg(&args, "--threads", "6").parse().unwrap_or(6);
    let max_ticks: u64 = parse_arg(&args, "--ticks", "300").parse().unwrap_or(300);
    let save_path = parse_arg(&args, "--save", "");
    let ready_file = parse_arg(&args, "--ready-file", "");

    let world = if world_path != "-" && Path::new(&world_path).exists() {
        Arc::new(HordeWorld::load(Path::new(&world_path)).expect("load baked world"))
    } else {
        Arc::new(HordeWorld::open(2048))
    };

    let mut chunks = ChunkStore::new(true);
    // Populate sample multi-storey chunks around origin & POIs for live chunk-streaming requests
    let mut sample_chunk = Chunk::new(0, 0, 0, 1);
    sample_chunk.level_mut(0).unwrap().set(2, 2, TILE_FLOOR | TILE_WALL_N | TILE_DOOR_N);
    sample_chunk.level_mut(0).unwrap().set(4, 4, TILE_FLOOR | TILE_STAIRS);
    sample_chunk.level_mut(1).unwrap().set(4, 4, TILE_FLOOR | TILE_STAIRS);
    chunks.insert(sample_chunk);

    let cfg = SimConfig::extreme_mmo();
    let mut sim = KnoxSim::new(world, chunks, 0x4B4E_4F58_2026, threads, cfg);
    let seeded = sim.seed_hordes(zombies, [0.68, 0.22, 0.05, 0.05]);

    let mut net = UdpServerNode::bind(&bind_addr, cfg.max_players, 0x9988_7766_5544_3322)
        .expect("bind UDP server");
    let actual_addr = net.local_addr().expect("local_addr");
    if !ready_file.is_empty() {
        let _ = std::fs::write(&ready_file, format!("{actual_addr}\n"));
    }

    let mut saver = (!save_path.is_empty()).then(|| ZeroStallSaver::new(8 << 20));
    let mut step_us: Vec<u64> = Vec::with_capacity(max_ticks as usize);
    let tick_period = Duration::from_nanos(16_666_667); // 60 Hz
    let mut next_deadline = Instant::now();
    let mut peak_clients = 0usize;

    for t in 0..max_ticks {
        let t0 = Instant::now();
        net.poll_ingress(&mut sim, 16_384);
        peak_clients = peak_clients.max(net.connected_clients());
        let _m = sim.step();
        if let Some(sv) = &mut saver {
            // Right after `step`: a save in progress captures its core state at the launch tick.
            sv.poll(&mut sim);
            if (t + 1) % 120 == 0 {
                let _ = sv.trigger_save(&mut sim, Path::new(&save_path));
            }
        }
        net.broadcast_snapshots(&mut sim);

        step_us.push(t0.elapsed().as_micros() as u64);
        next_deadline += tick_period;
        let now = Instant::now();
        if next_deadline > now {
            std::thread::sleep(next_deadline - now);
        } else {
            next_deadline = now;
        }
    }

    let saves_done = saver.as_mut().map_or(0, |sv| sv.flush(&mut sim).unwrap_or(0));
    let audit_ok = sim.audit().is_ok();
    step_us.sort_unstable();
    let med_us = step_us.get(step_us.len() / 2).copied().unwrap_or(0);
    let p99_us = step_us
        .get(step_us.len().saturating_sub(1) * 99 / 100)
        .copied()
        .unwrap_or(0);

    println!(
        "{{\"addr\":\"{}\",\"ticks\":{},\"seeded_zombies\":{},\"peak_clients\":{},\
         \"active_zombies\":{},\"horde_zombies\":{},\"kills\":{},\"headshots\":{},\
         \"packets_in\":{},\"packets_out\":{},\"bytes_in\":{},\"bytes_out\":{},\
         \"entities_replicated\":{},\"delta_zero_suppressed\":{},\"chunks_streamed\":{},\
         \"saves_completed\":{},\"tick_median_us\":{},\"tick_p99_us\":{},\"audit_ok\":{}}}",
        actual_addr,
        max_ticks,
        seeded,
        peak_clients,
        sim.core().active.n,
        sim.horde.view().zombies(),
        sim.core().ledger.total_killed(),
        sim.core().ledger.headshots_total,
        net.stats.packets_in,
        net.stats.packets_out,
        net.stats.bytes_in,
        net.stats.bytes_out,
        net.stats.entities_replicated,
        net.stats.entities_suppressed_delta_zero,
        net.stats.chunks_streamed,
        saves_done,
        med_us,
        p99_us,
        audit_ok,
    );
    if !audit_ok {
        std::process::exit(1);
    }
}
