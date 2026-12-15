//! Calcite-style Lockstep Multi-Thread Input-Log Replay (`D21`/`D283`) and 64-Region Scaling
//! Benchmark (`D2273`/`D34`).

use std::collections::BTreeMap;
use std::sync::Mutex;
use std::time::Instant;

use crate::{Config, Entity, LentPool, RegionId, Regions, StateHash, Target, Tile, fold};

/// One tick-indexed input recorded for deterministic replay.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoggedInput {
    pub tick: u64,
    pub target: Target,
    pub payload: u64,
}

/// Recorded input log + per-tick world digests.
#[derive(Clone, Debug, Default)]
pub struct LockstepTrace {
    pub inputs: Vec<LoggedInput>,
    pub tick_hashes: Vec<u64>,
    pub final_entities: usize,
}

/// Simulated region body used by lockstep checks and the 64-region scaling benchmark.
#[derive(Clone, Copy, Debug)]
pub struct SimBody {
    pub id: u64,
    pub x: f32,
    pub y: f32,
    pub vx: f32,
    pub vy: f32,
    pub state: u64,
    pub origin_cx: i32,
    pub origin_cy: i32,
}

impl Entity for SimBody {
    #[inline]
    fn tile(&self) -> Tile {
        Tile::new(self.x.floor() as i32, self.y.floor() as i32)
    }

    #[inline]
    fn id(&self) -> u64 {
        self.id
    }
}

impl StateHash for SimBody {
    #[inline]
    fn state_hash(&self) -> u64 {
        let mut h = fold(0x5349_4D42_4F44_5931, self.id);
        h = fold(h, self.x.to_bits() as u64);
        h = fold(h, self.y.to_bits() as u64);
        h = fold(h, self.vx.to_bits() as u64);
        h = fold(h, self.vy.to_bits() as u64);
        fold(h, self.state)
    }
}

/// One row of the multi-thread region scaling benchmark (Calcite `bench/README.md#regions`).
#[derive(Clone, Debug)]
pub struct RegionBenchRow {
    pub threads: usize,
    pub regions: usize,
    pub mspt_mean_ms: f64,
    pub mspt_p99_ms: f64,
    pub barrier_mean_ms: f64,
    pub speedup: f64,
    pub final_entities: usize,
    pub final_hash: u64,
}

/// Runs a deterministic multi-region workload with `LentPool` spawns, boundary crossings,
/// cross-region mail, and `work_rounds` xorshift steps per entity per tick.
///
/// Records every tick's exact `StateHash` (combining regions + lent pool) so callers can assert
/// `1T == NT` bit-for-bit on EVERY tick.
pub fn run_workload(
    threads: usize,
    grid_side: usize,
    bodies_per_region: usize,
    warmup_ticks: usize,
    measured_ticks: usize,
    work_rounds: usize,
    inputs: &[LoggedInput],
) -> (LockstepTrace, f64, f64, f64) {
    let spacing_tiles: i32 = 320; // 5 sections apart with section_tiles=64, merge_radius=1 -> independent regions
    let cfg = Config::new(64, 1);
    let mut world: Regions<SimBody, u64, ()> = Regions::new(cfg, ());
    let mut lent;

    // Seed grid_side x grid_side player regions.
    let mut next_seed_id = 1u64;
    for gy in 0..grid_side {
        for gx in 0..grid_side {
            let cx = (gx as i32) * spacing_tiles;
            let cy = (gy as i32) * spacing_tiles;
            for b in 0..bodies_per_region {
                let id = next_seed_id;
                next_seed_id += 1;
                let angle = ((b as u64).wrapping_mul(2654435761) & 0xFFFF) as f32 * 0.00009587;
                world.spawn(SimBody {
                    id,
                    x: cx as f32 + (b % 16) as f32 - 8.0,
                    y: cy as f32 + (b / 16) as f32 - 8.0,
                    vx: angle.cos() * 0.35,
                    vy: angle.sin() * 0.35,
                    state: id ^ 0xA5A5_5A5A,
                    origin_cx: cx,
                    origin_cy: cy,
                });
            }
        }
    }
    lent = LentPool::new(next_seed_id, 0x1234_5678_9ABC_DEF0);

    // Index inputs by tick for O(1) lookup.
    let mut by_tick: BTreeMap<u64, Vec<&LoggedInput>> = BTreeMap::new();
    for inp in inputs {
        by_tick.entry(inp.tick).or_default().push(inp);
    }

    let total_ticks = warmup_ticks + measured_ticks;
    let mut tick_ms = Vec::with_capacity(measured_ticks);
    let mut barrier_ms = Vec::with_capacity(measured_ticks);
    let mut trace = LockstepTrace {
        inputs: inputs.to_vec(),
        tick_hashes: Vec::with_capacity(total_ticks),
        final_entities: 0,
    };

    for t in 0..total_ticks {
        let tick_u64 = t as u64;
        if let Some(evts) = by_tick.get(&tick_u64) {
            for e in evts {
                world.post(e.target, e.payload);
            }
        }

        // Collect active region IDs and lend disjoint ID blocks + RNG streams before parallel tick.
        let mut rids = Vec::with_capacity(world.region_count());
        world.visit_regions(|rv| {
            rids.push(rv.id);
        });
        let lent_map = lent.lend(&rids);
        let shared_in: BTreeMap<RegionId, Mutex<crate::RegionShare>> = lent_map
            .into_iter()
            .map(|(k, v)| (k, Mutex::new(v)))
            .collect();

        let t0 = Instant::now();
        let stats = world.tick(threads, |ctx, _g| {
            let rid = ctx.region.id();
            let mut share = shared_in[&rid].lock().unwrap();

            // Fold deterministic incoming cross-region mail.
            let mut mail_acc = 0u64;
            for env in ctx.inbox {
                mail_acc = fold(mail_acc, env.msg);
            }

            let mut spawned = Vec::new();
            let region_entities_len = ctx.entities.len();
            for body in ctx.entities.iter_mut() {
                let mut s = body.state ^ mail_acc ^ tick_u64;
                for _ in 0..work_rounds {
                    s ^= s << 13;
                    s ^= s >> 7;
                    s ^= s << 17;
                }
                body.state = s;
                body.x += body.vx;
                body.y += body.vy;
                // Keep bodies orbiting around their cluster (with periodic excursions to test handoffs).
                if (body.x - body.origin_cx as f32).abs() > 28.0 {
                    body.vx = -body.vx;
                }
                if (body.y - body.origin_cy as f32).abs() > 28.0 {
                    body.vy = -body.vy;
                }
                // Periodically spawn a new child entity from the region's lent ID block + RNG stream.
                if (s & 0x3FFF) == 0 && region_entities_len + spawned.len() < bodies_per_region + 16 {
                    let child_id = share.alloc_id();
                    let r = share.next_u64();
                    spawned.push(SimBody {
                        id: child_id,
                        x: body.x + 0.5,
                        y: body.y - 0.5,
                        vx: if (r & 1) == 0 { 0.25 } else { -0.25 },
                        vy: if (r & 2) == 0 { 0.25 } else { -0.25 },
                        state: r,
                        origin_cx: body.origin_cx,
                        origin_cy: body.origin_cy,
                    });
                }
            }
            for child in spawned {
                ctx.entities.push(child);
            }

            // Send deterministic mail to the neighboring region to the east.
            let next_x = (rid.0.x.wrapping_add(5)) % ((grid_side as i32) * 5).max(5);
            let target_tile = Tile::new(next_x * 64 + 1, rid.0.y * 64 + 1);
            ctx.out.send(Target::Tile(target_tile), fold(rid.0.packed(), share.drawn()));
        });
        let total_elapsed = t0.elapsed();

        // Reclaim lent shares at the barrier in ascending RegionId order.
        let t_b0 = Instant::now();
        let reclaimed: BTreeMap<RegionId, crate::RegionShare> = shared_in
            .into_iter()
            .map(|(k, m)| (k, m.into_inner().unwrap()))
            .collect();
        lent.reclaim(reclaimed);
        let reclaim_ns = t_b0.elapsed().as_nanos() as u64;

        let combined_hash = fold(world.state_hash(), lent.state_hash());
        trace.tick_hashes.push(combined_hash);

        if t >= warmup_ticks {
            tick_ms.push(total_elapsed.as_secs_f64() * 1000.0);
            // Barrier = serial settle + global + route + lent reclaim.
            let barrier_ns = stats
                .settle_ns
                .saturating_add(stats.global_ns)
                .saturating_add(stats.route_ns)
                .saturating_add(reclaim_ns);
            barrier_ms.push(barrier_ns as f64 / 1_000_000.0);
        }
    }

    trace.final_entities = world.entity_count();
    let mean = if tick_ms.is_empty() {
        0.0
    } else {
        tick_ms.iter().sum::<f64>() / tick_ms.len() as f64
    };
    let barrier_mean = if barrier_ms.is_empty() {
        0.0
    } else {
        barrier_ms.iter().sum::<f64>() / barrier_ms.len() as f64
    };
    tick_ms.sort_by(|a, b| a.total_cmp(b));
    let p99 = if tick_ms.is_empty() {
        0.0
    } else {
        tick_ms[(tick_ms.len() - 1) * 99 / 100]
    };
    (trace, mean, p99, barrier_mean)
}

/// Runs the Calcite-style 64-region scaling sweep across `thread_counts`, asserting that EVERY
/// tick's `StateHash` is bit-for-bit identical across all thread counts.
pub fn run_regions_benchmark(
    thread_counts: &[usize],
    warmup_ticks: usize,
    measured_ticks: usize,
) -> Result<Vec<RegionBenchRow>, String> {
    let mut rows = Vec::with_capacity(thread_counts.len());
    let mut ref_hashes: Option<Vec<u64>> = None;
    let mut base_ms: Option<f64> = None;

    for &t in thread_counts {
        let (trace, mean, p99, barrier_mean) =
            run_workload(t, 8, 150, warmup_ticks, measured_ticks, 600, &[]);
        if let Some(ref expected) = ref_hashes {
            if trace.tick_hashes != *expected {
                return Err(format!(
                    "determinism FAILED at threads={t}: per-tick StateHash diverged from 1T reference!"
                ));
            }
        } else {
            ref_hashes = Some(trace.tick_hashes.clone());
        }
        let b = *base_ms.get_or_insert(mean);
        rows.push(RegionBenchRow {
            threads: t,
            regions: 64,
            mspt_mean_ms: mean,
            mspt_p99_ms: p99,
            barrier_mean_ms: barrier_mean,
            speedup: b / mean.max(1e-6),
            final_entities: trace.final_entities,
            final_hash: *trace.tick_hashes.last().unwrap_or(&0),
        });
    }
    Ok(rows)
}

/// Verifies lockstep replay: runs on `threads` worker threads with a tick-indexed input log,
/// then replays on `1` thread and asserts every single tick hash matches bit-for-bit.
pub fn verify_lockstep(threads: usize, ticks: usize) -> Result<LockstepTrace, String> {
    let mut inputs = Vec::new();
    for t in 0..ticks as u64 {
        if t % 3 == 0 {
            let gx = ((t * 7) % 4) as i32;
            let gy = ((t * 11) % 4) as i32;
            inputs.push(LoggedInput {
                tick: t,
                target: Target::Tile(Tile::new(gx * 320 + 2, gy * 320 + 2)),
                payload: t.wrapping_mul(0x9E37_79B9_7F4A_7C15),
            });
        }
    }
    let (multi, _, _, _) = run_workload(threads, 4, 40, 0, ticks, 64, &inputs);
    let (single, _, _, _) = run_workload(1, 4, 40, 0, ticks, 64, &inputs);
    if multi.tick_hashes != single.tick_hashes || multi.final_entities != single.final_entities {
        return Err(format!(
            "lockstep replay FAILED ({threads}T vs 1T): entities {} vs {}",
            multi.final_entities, single.final_entities
        ));
    }
    Ok(multi)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lockstep_4t_replays_bit_identically_on_1t() {
        let trace = verify_lockstep(4, 60).expect("lockstep 4T == 1T");
        assert_eq!(trace.tick_hashes.len(), 60);
        assert!(trace.final_entities >= 640);
    }

    #[test]
    fn region_bench_1t_and_4t_match_every_tick() {
        let rows = run_regions_benchmark(&[1, 4], 5, 10).expect("1T == 4T");
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].final_hash, rows[1].final_hash);
        assert_eq!(rows[0].final_entities, rows[1].final_entities);
    }
}
