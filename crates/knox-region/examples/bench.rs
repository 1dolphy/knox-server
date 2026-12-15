//! Bench: 40,000 entities in 200 drifting clusters on a 4096 x 4096 tile map.
//!
//! ```text
//! cargo run --release --offline --example bench [-- --ticks N --warmup N --work ROUNDS]
//! ```
//!
//! Each cluster's centre drifts in a straight line and bounces off the map edges; its 200
//! members follow their own offset from it with a little jitter, so clusters keep passing each
//! other and their regions merge and split. Every entity shouts an area message (radius 24
//! tiles) once per 100 ticks, and every region applies the shouts it received. `--work` adds a
//! chain of that many `mix64` rounds per entity per tick, a stand-in for real per-entity AI.
//! Without `--work` three workloads run: idle (the closure does nothing, so the time is the
//! crate's own), drift with no extra work, and drift with 64 rounds.
//!
//! For each thread count the world is rebuilt from the same seed, so the final state hashes
//! must agree.

use std::time::Instant;

use knox_region::{Config, Entity, RegionCtx, Regions, StateHash, Target, Tile, fold, mix64};

const MAP: f32 = 4096.0;
const CLUSTERS: u32 = 200;
const PER: u32 = 200;
const SECTION_TILES: u32 = 32;
const MERGE_RADIUS: u32 = 1;
const SPREAD: f32 = 24.0;
const SHOUT_RADIUS: u32 = 24;

#[derive(Clone)]
struct Z {
    id: u32,
    cluster: u32,
    x: f32,
    y: f32,
    ox: f32,
    oy: f32,
    heard: u32,
    acc: u64,
}

impl Entity for Z {
    fn tile(&self) -> Tile {
        Tile::from_pos(self.x, self.y)
    }
    fn id(&self) -> u64 {
        self.id as u64
    }
}

impl StateHash for Z {
    fn state_hash(&self) -> u64 {
        let h = fold(self.id as u64, self.x.to_bits() as u64 | (self.y.to_bits() as u64) << 32);
        fold(fold(h, self.heard as u64), self.acc)
    }
}

/// Read-only global state: the cluster paths.
struct Paths {
    x0: Vec<f32>,
    y0: Vec<f32>,
    vx: Vec<f32>,
    vy: Vec<f32>,
}

impl StateHash for Paths {
    fn state_hash(&self) -> u64 {
        0
    }
}

fn unit(z: u64) -> f32 {
    (z >> 40) as f32 * (1.0 / 16_777_216.0)
}

fn rnd(a: u64, b: u64) -> u64 {
    mix64(0xBE7C_4000 ^ mix64(a ^ mix64(b)))
}

impl Paths {
    fn new() -> Self {
        let n = CLUSTERS as u64;
        let mut p = Paths { x0: vec![], y0: vec![], vx: vec![], vy: vec![] };
        for c in 0..n {
            p.x0.push(64.0 + unit(rnd(c, 1)) * (MAP - 128.0));
            p.y0.push(64.0 + unit(rnd(c, 2)) * (MAP - 128.0));
            let speed = 0.2 + unit(rnd(c, 3)) * 0.6;
            let a = unit(rnd(c, 4)) * std::f32::consts::TAU;
            p.vx.push(a.cos() * speed);
            p.vy.push(a.sin() * speed);
        }
        p
    }

    /// Cluster centre at `tick`: straight drift reflected inside `[64, MAP - 64]`.
    fn centre(&self, c: usize, tick: u64) -> (f32, f32) {
        let span = MAP - 128.0;
        let reflect = |p0: f32, v: f32| {
            let p = (p0 - 64.0 + v * tick as f32).rem_euclid(2.0 * span);
            64.0 + if p < span { p } else { 2.0 * span - p }
        };
        (reflect(self.x0[c], self.vx[c]), reflect(self.y0[c], self.vy[c]))
    }
}

fn population(paths: &Paths) -> Vec<Z> {
    let mut v = Vec::with_capacity((CLUSTERS * PER) as usize);
    for c in 0..CLUSTERS {
        let (cx, cy) = paths.centre(c as usize, 0);
        for i in 0..PER {
            let id = c * PER + i;
            // Uniform in a disc of radius SPREAD, by rejection from the square.
            let mut k = 0u64;
            let (ox, oy) = loop {
                let ox = (unit(rnd(id as u64, 10 + k)) - 0.5) * 2.0 * SPREAD;
                let oy = (unit(rnd(id as u64, 20 + k)) - 0.5) * 2.0 * SPREAD;
                if ox * ox + oy * oy <= SPREAD * SPREAD {
                    break (ox, oy);
                }
                k += 1;
            };
            v.push(Z { id, cluster: c, x: cx + ox, y: cy + oy, ox, oy, heard: 0, acc: id as u64 });
        }
    }
    v
}

/// `None`: entities stand still and send nothing (the crate's own fixed cost per tick).
/// `Some(rounds)`: drift, shouts, and that many `mix64` rounds per entity.
fn region_tick(ctx: &mut RegionCtx<'_, Z, u8>, paths: &Paths, work: Option<u32>) {
    let Some(work) = work else { return };
    let tick = ctx.region.tick();
    for env in ctx.inbox {
        if let Target::Area { center, radius } = env.target {
            for e in ctx.entities.iter_mut() {
                if e.tile().chebyshev(center) <= radius as u64 {
                    e.heard += env.msg as u32;
                }
            }
        }
    }
    for e in ctx.entities.iter_mut() {
        let (cx, cy) = paths.centre(e.cluster as usize, tick + 1);
        let j = rnd(e.id as u64, tick);
        let tx = cx + e.ox + (unit(j) - 0.5) * 2.0;
        let ty = cy + e.oy + (unit(mix64(j)) - 0.5) * 2.0;
        e.x += (tx - e.x) * 0.25;
        e.y += (ty - e.y) * 0.25;
        let mut a = e.acc;
        for r in 0..work {
            a = mix64(a ^ r as u64);
        }
        e.acc = a;
        if (e.id as u64 + tick) % 100 == 0 {
            ctx.out.send(Target::Area { center: e.tile(), radius: SHOUT_RADIUS }, 1);
        }
    }
}

struct Run {
    tick_ms: Vec<f64>,
    region_ms: Vec<f64>,
    settle_ms: Vec<f64>,
    route_ms: Vec<f64>,
    regions: u64,
    merges: u64,
    splits: u64,
    moved: u64,
    deliveries: u64,
    max_regions: u32,
    min_regions: u32,
    hash: u64,
    bytes: usize,
}

fn run(threads: usize, warmup: u64, ticks: u64, work: Option<u32>) -> Run {
    let cfg = Config::new(SECTION_TILES, MERGE_RADIUS);
    let paths = Paths::new();
    let pop = population(&paths);
    let mut w: Regions<Z, u8, Paths> = Regions::new(cfg, paths);
    w.spawn_all(pop);
    let mut r = Run {
        tick_ms: vec![],
        region_ms: vec![],
        settle_ms: vec![],
        route_ms: vec![],
        regions: 0,
        merges: 0,
        splits: 0,
        moved: 0,
        deliveries: 0,
        max_regions: 0,
        min_regions: u32::MAX,
        hash: 0,
        bytes: 0,
    };
    for t in 0..warmup + ticks {
        let t0 = Instant::now();
        let st = w.tick(threads, |ctx, g| region_tick(ctx, g, work));
        let dt = t0.elapsed().as_secs_f64() * 1e3;
        if t >= warmup {
            r.tick_ms.push(dt);
            r.region_ms.push(st.region_ns as f64 / 1e6);
            r.settle_ms.push(st.settle_ns as f64 / 1e6);
            r.route_ms.push(st.route_ns as f64 / 1e6);
            r.regions += st.regions as u64;
            r.max_regions = r.max_regions.max(st.regions);
            r.min_regions = r.min_regions.min(st.regions);
            r.merges += st.merges as u64;
            r.splits += st.splits as u64;
            r.moved += st.moved as u64;
            r.deliveries += st.deliveries as u64;
        }
    }
    w.audit().expect("structure intact after the run");
    assert_eq!(w.entity_count(), (CLUSTERS * PER) as usize);
    r.hash = w.state_hash();
    r.bytes = w.reserved().approx_bytes;
    r
}

fn pct(v: &mut [f64], p: f64) -> f64 {
    v.sort_by(|a, b| a.total_cmp(b));
    let i = ((v.len() as f64 - 1.0) * p).round() as usize;
    v[i]
}

fn arg(name: &str, default: u64) -> u64 {
    let args: Vec<String> = std::env::args().collect();
    args.iter()
        .position(|a| a == name)
        .and_then(|i| args.get(i + 1))
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

fn main() {
    let ticks = arg("--ticks", 500);
    let warmup = arg("--warmup", 100);
    let works: Vec<Option<u32>> = match std::env::args().position(|a| a == "--work") {
        Some(_) => vec![Some(arg("--work", 0) as u32)],
        None => vec![None, Some(0), Some(64)],
    };
    let cores = std::thread::available_parallelism().map_or(0, |n| n.get());
    println!(
        "knox-region bench: {} entities in {CLUSTERS} clusters, {MAP}x{MAP} tiles, sections {SECTION_TILES} tiles, merge radius {MERGE_RADIUS}",
        CLUSTERS * PER
    );
    println!("machine: available_parallelism = {cores}");
    println!("ticks: {warmup} warm-up + {ticks} measured per row; times in ms\n");
    for work in works {
        match work {
            None => println!("idle: the closure returns at once (no movement, no messages): the crate's own cost"),
            Some(w) => println!("drift + shouts + {w} mix64 rounds per entity per tick"),
        }
        println!(
            "| threads | tick median | tick p99 | region phase median | settle median | settle p99 | route median | regions (min-max) | merges/tick | splits/tick | moved/tick | state hash |"
        );
        println!("|---|---|---|---|---|---|---|---|---|---|---|---|");
        let mut first_hash = None;
        for threads in [1usize, 2, 4, 8] {
            let mut r = run(threads, warmup, ticks, work);
            let n = r.tick_ms.len() as f64;
            println!(
                "| {threads} | {:.3} | {:.3} | {:.3} | {:.3} | {:.3} | {:.3} | {:.0} ({}-{}) | {:.2} | {:.2} | {:.1} | {:016x} |",
                pct(&mut r.tick_ms, 0.5),
                pct(&mut r.tick_ms, 0.99),
                pct(&mut r.region_ms, 0.5),
                pct(&mut r.settle_ms, 0.5),
                pct(&mut r.settle_ms, 0.99),
                pct(&mut r.route_ms, 0.5),
                r.regions as f64 / n,
                r.min_regions,
                r.max_regions,
                r.merges as f64 / n,
                r.splits as f64 / n,
                r.moved as f64 / n,
                r.hash,
            );
            if threads == 8 {
                println!(
                    "\n(area deliveries per tick: {:.0}; buffers reserved by the crate: {:.1} MiB)",
                    r.deliveries as f64 / n,
                    r.bytes as f64 / (1024.0 * 1024.0)
                );
            }
            match first_hash {
                None => first_hash = Some(r.hash),
                Some(h) => assert_eq!(h, r.hash, "state differs between thread counts"),
            }
        }
        println!("\nsame state hash for 1, 2, 4 and 8 threads: yes\n");
    }
}
