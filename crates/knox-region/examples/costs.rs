//! Serial costs that a naive settle pays per region rather than per change: a split check that
//! splits nothing, a split that breaks one section off, and loading a world one spawn at a time.
//!
//! ```text
//! cargo run --release --offline --example costs [-- --sizes 16,32,64,128]
//! ```
//!
//! Sections of 16 tiles, merge radius 1, linger 0. A `k` x `k` block of sections holds 4
//! entities in each section (one region). Per block size:
//!
//! - straggler: one entity steps every tick between one and two sections from the block's edge,
//!   so the block loses a section every other tick and the split check finds nothing (the case
//!   the review named);
//! - piece: a bridge entity steps every tick between the bridge section next to the block and a
//!   far place, so a one-section piece beyond the bridge splits off every other tick and merges
//!   back on the others.
//!
//! Then 100,000 entities are loaded one `spawn` at a time into about 2,000 regions, and the same
//! entities with one `spawn_all`.
//!
//! Each figure is the median settle time (`TickStats::settle_ns`) over 300 ticks after 100 of
//! warm-up, in microseconds, and the most `split_work` one tick took.

use std::time::Instant;

use knox_region::{Config, Entity, Regions, Tile};

#[derive(Clone)]
struct E {
    id: u64,
    x: i32,
    y: i32,
}

impl Entity for E {
    fn tile(&self) -> Tile {
        Tile::new(self.x, self.y)
    }
    fn id(&self) -> u64 {
        self.id
    }
}

const S: i32 = 16;

fn block(k: i32) -> Vec<E> {
    let mut v = Vec::new();
    for sy in 0..k {
        for sx in 0..k {
            for i in 0..4 {
                v.push(E { id: v.len() as u64, x: sx * S + 2 + 3 * i, y: sy * S + 5 });
            }
        }
    }
    v
}

fn median(v: &mut [u64]) -> f64 {
    v.sort_unstable();
    v[v.len() / 2] as f64 / 1e3
}

fn arg_sizes() -> Vec<i32> {
    let args: Vec<String> = std::env::args().collect();
    args.iter()
        .position(|a| a == "--sizes")
        .and_then(|i| args.get(i + 1))
        .map(|s| s.split(',').filter_map(|v| v.parse().ok()).collect())
        .unwrap_or_else(|| vec![16, 32, 64, 128])
}

/// Ticks `w` 400 times with `step(tick, entity)`; returns (median settle µs on even ticks, on
/// odd ticks, most split work in a tick).
fn run(w: &mut Regions<E>, step: impl Fn(u64, &mut E) + Sync) -> (f64, f64, u64) {
    let (mut even, mut odd, mut work) = (Vec::new(), Vec::new(), 0);
    for t in 0..400u64 {
        let st = w.tick(1, |ctx, _| {
            for e in ctx.entities.iter_mut() {
                step(t, e);
            }
        });
        if t >= 100 {
            if t % 2 == 0 { even.push(st.settle_ns) } else { odd.push(st.settle_ns) }
            work = work.max(st.split_work);
        }
    }
    w.audit().expect("structure intact");
    (median(&mut even), median(&mut odd), work)
}

fn main() {
    println!("| sections in the block | entities | straggler: settle µs (in / out) | most split work | piece: settle µs (split / merge) | most split work |");
    println!("|---|---|---|---|---|---|");
    for k in arg_sizes() {
        let base = block(k);
        let n = base.len() as u64;

        let mut w: Regions<E> = Regions::new(Config::new(S as u32, 1), ());
        let (near, far) = (k * S + 8, (k + 1) * S + 8);
        let mut v = base.clone();
        v.push(E { id: n, x: far, y: 8 });
        w.spawn_all(v);
        let (s_in, s_out, s_work) = run(&mut w, |t, e| {
            if e.id == n {
                e.x = if t % 2 == 0 { near } else { far };
            }
        });

        let mut w: Regions<E> = Regions::new(Config::new(S as u32, 1), ());
        let mut v = base;
        v.push(E { id: n, x: k * S + 8, y: 8 }); // the bridge
        v.push(E { id: n + 1, x: (k + 1) * S + 8, y: 8 }); // the piece beyond it
        w.spawn_all(v);
        let (p_split, p_merge, p_work) = run(&mut w, |t, e| {
            if e.id == n {
                e.x = if t % 2 == 0 { -100_000 } else { k * S + 8 };
            }
        });
        println!(
            "| {} | {} | {s_in:.1} / {s_out:.1} | {s_work} | {p_split:.1} / {p_merge:.1} | {p_work} |",
            k * k,
            n + 1
        );
    }

    // 100,000 entities into a 45 x 45 grid of one-section regions three sections apart.
    let pop: Vec<E> = (0..100_000u64)
        .map(|i| {
            let r = (i * 2_654_435_761) % 2025;
            let (gx, gy) = ((r % 45) as i32, (r / 45) as i32);
            E { id: i, x: gx * 3 * S + (i % 16) as i32, y: gy * 3 * S + ((i / 16) % 16) as i32 }
        })
        .collect();
    let mut one: Regions<E> = Regions::new(Config::new(S as u32, 1), ());
    let t0 = Instant::now();
    for e in pop.iter().cloned() {
        one.spawn(e);
    }
    let one_ms = t0.elapsed().as_secs_f64() * 1e3;
    let mut all: Regions<E> = Regions::new(Config::new(S as u32, 1), ());
    let t0 = Instant::now();
    all.spawn_all(pop);
    let all_ms = t0.elapsed().as_secs_f64() * 1e3;
    one.audit().expect("structure intact");
    assert_eq!((one.region_count(), one.entity_count()), (all.region_count(), all.entity_count()));
    println!(
        "\nloading {} entities into {} regions: one spawn at a time {one_ms:.1} ms, one spawn_all {all_ms:.1} ms",
        one.entity_count(),
        one.region_count()
    );
}
