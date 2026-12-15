//! The laws of `knox-region`, each checked against an independent model or a brute-force oracle,
//! and each paired with a control that shows the check can fail.
//!
//! Sizes are kept small (at most a few thousand entities) so every test binary stays far below
//! the 2 GiB budget of this machine.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use knox_region::{
    Config, Entity, GlobalCtx, RegionCtx, RegionId, Regions, Reserved, Schedule, SectionKey,
    StateHash, Target, Tile, fold, mix64,
};

// ---------------------------------------------------------------------------------------------
// Shared model
// ---------------------------------------------------------------------------------------------

const SIZE: f32 = 512.0;

#[derive(Clone, Debug, PartialEq)]
struct Walker {
    id: u64,
    x: f32,
    y: f32,
    vx: f32,
    vy: f32,
    heard: u32,
}

impl Entity for Walker {
    fn tile(&self) -> Tile {
        Tile::from_pos(self.x, self.y)
    }
    fn id(&self) -> u64 {
        self.id
    }
}

impl StateHash for Walker {
    fn state_hash(&self) -> u64 {
        let mut h = fold(0, self.id);
        h = fold(h, self.x.to_bits() as u64 | (self.y.to_bits() as u64) << 32);
        h = fold(h, self.vx.to_bits() as u64 | (self.vy.to_bits() as u64) << 32);
        fold(h, self.heard as u64)
    }
}

fn rnd(seed: u64, a: u64, b: u64) -> u64 {
    mix64(seed ^ mix64(a ^ mix64(b.wrapping_add(0x5151))))
}

/// Uniform in `[0, 1)` from the top 24 bits.
fn unit(z: u64) -> f32 {
    (z >> 40) as f32 * (1.0 / 16_777_216.0)
}

/// `clusters` clusters of `per` walkers in `[0, SIZE)^2`; each cluster has a drift velocity,
/// each walker a small offset from it.
fn clustered(seed: u64, clusters: u64, per: u64, spread: f32) -> Vec<Walker> {
    let mut v = Vec::new();
    for c in 0..clusters {
        let cx = unit(rnd(seed, c, 1)) * SIZE;
        let cy = unit(rnd(seed, c, 2)) * SIZE;
        let vx = (unit(rnd(seed, c, 3)) - 0.5) * 2.0;
        let vy = (unit(rnd(seed, c, 4)) - 0.5) * 2.0;
        for i in 0..per {
            let id = c * per + i;
            let ox = (unit(rnd(seed, id, 5)) - 0.5) * spread;
            let oy = (unit(rnd(seed, id, 6)) - 0.5) * spread;
            v.push(Walker {
                id,
                x: (cx + ox).clamp(0.0, SIZE - 1.0),
                y: (cy + oy).clamp(0.0, SIZE - 1.0),
                vx: vx + (unit(rnd(seed, id, 7)) - 0.5) * 0.1,
                vy: vy + (unit(rnd(seed, id, 8)) - 0.5) * 0.1,
                heard: 0,
            });
        }
    }
    v
}

/// One step: a little jitter, then move, bouncing off the edges of `[0, SIZE)`.
fn drift(e: &mut Walker, tick: u64) {
    let j = rnd(0xD1F7, e.id, tick);
    e.vx = (e.vx + (unit(j) - 0.5) * 0.05).clamp(-1.5, 1.5);
    e.vy = (e.vy + (unit(mix64(j)) - 0.5) * 0.05).clamp(-1.5, 1.5);
    e.x += e.vx;
    e.y += e.vy;
    if e.x < 0.0 {
        e.x = -e.x;
        e.vx = -e.vx;
    }
    if e.y < 0.0 {
        e.y = -e.y;
        e.vy = -e.vy;
    }
    if e.x >= SIZE {
        e.x = 2.0 * SIZE - e.x - 0.01;
        e.vx = -e.vx;
    }
    if e.y >= SIZE {
        e.y = 2.0 * SIZE - e.y - 0.01;
        e.vy = -e.vy;
    }
}

type Partition = BTreeSet<BTreeSet<SectionKey>>;

fn key_bits(k: SectionKey) -> u64 {
    ((k.x as u32 as u64) << 32) | k.y as u32 as u64
}

/// Brute force, from entity tiles alone: the connected components of the live sections, where
/// two sections are joined when their Chebyshev distance is at most `radius`. All pairs.
fn oracle(tiles: &[Tile], cfg: &Config, radius: u64) -> Partition {
    let live: Vec<SectionKey> =
        tiles.iter().map(|&t| cfg.section_of(t)).collect::<BTreeSet<_>>().into_iter().collect();
    let n = live.len();
    let mut parent: Vec<usize> = (0..n).collect();
    fn find(p: &mut [usize], mut x: usize) -> usize {
        while p[x] != x {
            p[x] = p[p[x]];
            x = p[x];
        }
        x
    }
    for i in 0..n {
        for j in i + 1..n {
            if live[i].chebyshev(live[j]) <= radius {
                let (a, b) = (find(&mut parent, i), find(&mut parent, j));
                parent[a.max(b)] = a.min(b);
            }
        }
    }
    let mut groups: BTreeMap<usize, BTreeSet<SectionKey>> = BTreeMap::new();
    for (i, key) in live.iter().enumerate().take(n) {
        let r = find(&mut parent, i);
        groups.entry(r).or_default().insert(*key);
    }
    groups.into_values().collect()
}

fn partition<E: Entity, M, G>(w: &Regions<E, M, G>) -> Partition {
    let mut p = Partition::new();
    w.visit_regions(|v| {
        p.insert(v.sections.iter().copied().collect());
    });
    p
}

fn tiles<E: Entity, M, G>(w: &Regions<E, M, G>) -> Vec<Tile> {
    let mut t = Vec::new();
    w.visit_regions(|v| t.extend(v.entities.iter().map(|e| e.tile())));
    t
}

/// Region id of every walker, by walker id.
fn region_of_walker<M, G>(w: &Regions<Walker, M, G>) -> BTreeMap<u64, RegionId> {
    let mut m = BTreeMap::new();
    w.visit_regions(|v| {
        for e in v.entities {
            m.insert(e.id, v.id);
        }
    });
    m
}

// ---------------------------------------------------------------------------------------------
// Partition
// ---------------------------------------------------------------------------------------------

/// Law (partition): after every tick, the regions are exactly the connected components of the
/// live sections (so every live section is in exactly one region), every entity is in the
/// region that owns its section, and `audit` finds no broken invariant. Checked for several
/// section sizes and merge radii against an all-pairs oracle.
#[test]
fn law_partition_regions_are_the_components_of_live_sections() {
    for &(s, r) in &[(8u32, 1u32), (16, 2), (32, 0), (16, 1)] {
        let cfg = Config::new(s, r);
        let mut w: Regions<Walker, (), ()> = Regions::new(cfg, ());
        w.spawn_all(clustered(11 + s as u64, 15, 100, 40.0));
        w.audit().unwrap();
        let (mut merges, mut splits, mut control_mismatches) = (0, 0, 0);
        for t in 0..120 {
            let st = w.tick(4, |ctx, _| {
                let tick = ctx.region.tick();
                for e in ctx.entities.iter_mut() {
                    drift(e, tick);
                }
            });
            merges += st.merges;
            splits += st.splits;
            w.audit().unwrap_or_else(|e| panic!("S={s} R={r} tick {t}: {e}"));
            let all = tiles(&w);
            assert_eq!(all.len(), 1500);
            assert_eq!(partition(&w), oracle(&all, &cfg, r as u64), "S={s} R={r} tick {t}");
            // Every entity stands in a section of its own region (seen from outside the crate).
            w.visit_regions(|v| {
                for e in v.entities {
                    assert!(v.sections.contains(&cfg.section_of(e.tile())), "S={s} R={r} tick {t}");
                }
            });
            // Control: the same comparison against a wrong radius.
            if partition(&w) != oracle(&all, &cfg, r as u64 + 1) {
                control_mismatches += 1;
            }
        }
        if r > 0 {
            assert!(merges > 0 && splits > 0, "S={s} R={r}: merges {merges} splits {splits}");
        }
        assert!(control_mismatches > 0, "[control] S={s} R={r}: a wrong radius must show");
    }
}

/// Law (locality): any two entities within `interaction_radius` tiles (Chebyshev) are in the
/// same region. Control: the bound is tight, one tile more can be two regions.
#[test]
fn law_locality_entities_within_interaction_radius_share_a_region() {
    let cfg = Config::new(16, 1);
    let ir = cfg.interaction_radius() as u64;
    assert_eq!(ir, 16);
    let mut w: Regions<Walker, (), ()> = Regions::new(cfg, ());
    w.spawn_all(clustered(5, 12, 80, 50.0));
    let mut close_pairs = 0u64;
    for t in 0..60 {
        w.tick(3, |ctx, _| {
            let tick = ctx.region.tick();
            for e in ctx.entities.iter_mut() {
                drift(e, tick);
            }
        });
        if t % 5 != 0 {
            continue;
        }
        let mut all: Vec<(Tile, RegionId)> = Vec::new();
        w.visit_regions(|v| all.extend(v.entities.iter().map(|e| (e.tile(), v.id))));
        for i in 0..all.len() {
            for j in i + 1..all.len() {
                if all[i].0.chebyshev(all[j].0) <= ir {
                    close_pairs += 1;
                    assert_eq!(all[i].1, all[j].1, "tick {t}: {:?} and {:?}", all[i].0, all[j].0);
                }
            }
        }
    }
    assert!(close_pairs > 10_000, "the check saw pairs: {close_pairs}");

    // Control: 17 tiles apart across an empty section are two regions; 16 apart are one.
    let mut far: Regions<Walker, (), ()> = Regions::new(cfg, ());
    let at = |id, x: f32| Walker { id, x, y: 0.5, vx: 0.0, vy: 0.0, heard: 0 };
    far.spawn_all([at(1, 15.5), at(2, 32.5)]);
    assert_eq!(Tile::new(15, 0).chebyshev(Tile::new(32, 0)), ir + 1);
    assert_eq!(far.region_count(), 2, "[control] ir + 1 apart can be two regions");
    let mut near: Regions<Walker, (), ()> = Regions::new(cfg, ());
    near.spawn_all([at(1, 16.5), at(2, 32.5)]);
    assert_eq!(near.region_count(), 1);
}

// ---------------------------------------------------------------------------------------------
// Merge and split
// ---------------------------------------------------------------------------------------------

fn block(first_id: u64, x0: i32, y0: i32, cols: i32, rows: i32, vx: f32) -> Vec<Walker> {
    let mut v = Vec::new();
    for i in 0..cols * rows {
        v.push(Walker {
            id: first_id + i as u64,
            x: (x0 + (i % cols) * 2) as f32 + 0.5,
            y: (y0 + (i / cols) * 2) as f32 + 0.5,
            vx,
            vy: 0.0,
            heard: 0,
        });
    }
    v
}

fn step_straight(ctx: &mut RegionCtx<'_, Walker, ()>, _: &()) {
    for e in ctx.entities.iter_mut() {
        e.x += e.vx;
        e.y += e.vy;
    }
}

/// Law (merge): two clusters walking toward each other are two regions until their live
/// sections come within the merge radius, and one region from that tick on, through one merge.
#[test]
fn law_merge_two_clusters_walking_together_become_one_region() {
    let cfg = Config::new(16, 1);
    let mut w: Regions<Walker, (), ()> = Regions::new(cfg, ());
    w.spawn_all(block(0, 100, 200, 8, 5, 1.0)); // A walks east
    w.spawn_all(block(100, 400, 200, 8, 5, -1.0)); // B walks west
    assert_eq!(w.region_count(), 2);
    let mut merged_at = None;
    for t in 0..140 {
        let st = w.tick(2, step_straight);
        w.audit().unwrap();
        let expect = oracle(&tiles(&w), &cfg, 1).len();
        assert_eq!(w.region_count(), expect, "tick {t}");
        if merged_at.is_none() && w.region_count() == 1 {
            merged_at = Some(t);
            assert_eq!(st.merges, 1, "tick {t}: one region absorbed the other");
            let ids = region_of_walker(&w);
            assert_eq!(ids.values().collect::<BTreeSet<_>>().len(), 1);
        }
        if let Some(m) = merged_at {
            assert_eq!(w.region_count(), 1, "tick {t}: stays one after the merge at {m}");
        } else {
            assert_eq!(st.merges, 0);
            assert_eq!(w.region_count(), 2, "tick {t}");
        }
        if t >= 135 {
            // They overlap by now; stop them so the test ends with them together.
            break;
        }
    }
    let m = merged_at.expect("the clusters met");
    // A's front is x = 114 + m + 1, B's is 400 - m - 1: sections within 1 of each other.
    assert!((100..=140).contains(&m), "merged at tick {m}");
}

/// Law (split): one region whose two halves walk apart becomes two regions on the tick the
/// gap between their live sections exceeds the merge radius, through one split; each half is
/// then entirely in one region.
#[test]
fn law_split_one_region_whose_halves_separate_becomes_two() {
    let cfg = Config::new(16, 1);
    let mut w: Regions<Walker, (), ()> = Regions::new(cfg, ());
    w.spawn_all(block(0, 240, 300, 5, 6, -1.0)); // left half walks west
    w.spawn_all(block(100, 252, 300, 5, 6, 1.0)); // right half walks east
    assert_eq!(w.region_count(), 1);
    let mut split_at = None;
    for t in 0..80 {
        let st = w.tick(2, step_straight);
        w.audit().unwrap();
        assert_eq!(w.region_count(), oracle(&tiles(&w), &cfg, 1).len(), "tick {t}");
        if split_at.is_none() && w.region_count() == 2 {
            split_at = Some(t);
            assert_eq!(st.splits, 1, "tick {t}");
        }
        if split_at.is_none() {
            assert_eq!(st.splits, 0);
        }
    }
    let s = split_at.expect("the halves separated");
    assert!(s > 5, "split at tick {s}: not before the halves had separated");
    let ids = region_of_walker(&w);
    let left: BTreeSet<_> = (0..30).map(|i| ids[&i]).collect();
    let right: BTreeSet<_> = (100..130).map(|i| ids[&i]).collect();
    assert_eq!(left.len(), 1);
    assert_eq!(right.len(), 1);
    assert_ne!(left, right);
}

// ---------------------------------------------------------------------------------------------
// Message routing
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
struct Ping {
    id: u64,
}

impl StateHash for Ping {
    fn state_hash(&self) -> u64 {
        self.id
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Rcpt {
    Region(RegionId),
    Global,
}

#[derive(Clone, Copy, Debug)]
struct Sent {
    /// The sending region's id, or `None` for the global phase (routed last).
    from: Option<RegionId>,
    seq: u64,
    target: Target,
    id: u64,
}

fn meets(k: SectionKey, cfg: &Config, center: Tile, radius: u32) -> bool {
    let s = cfg.section_tiles() as i64;
    let (x0, y0) = (k.x as i64 * s, k.y as i64 * s);
    let (x1, y1) = (x0 + s - 1, y0 + s - 1);
    let r = radius as i64;
    let (cx, cy) = (center.x as i64, center.y as i64);
    x1 >= cx - r && x0 <= cx + r && y1 >= cy - r && y0 <= cy + r
}

/// Who should get each message, from the structure as it is now (it does not change between
/// routing and the end of the tick). Brute force over every region's sections.
fn expected_recipients<M, G>(w: &Regions<Walker, M, G>, sent: &[Sent]) -> BTreeMap<u64, Vec<Rcpt>> {
    let cfg = *w.config();
    let mut regions: Vec<(RegionId, Vec<SectionKey>)> = Vec::new();
    w.visit_regions(|v| regions.push((v.id, v.sections.to_vec())));
    let mut out = BTreeMap::new();
    for m in sent {
        let mut r: Vec<Rcpt> = match m.target {
            Target::Global => vec![],
            Target::Tile(t) => w.owner_of(t).map(Rcpt::Region).into_iter().collect(),
            Target::Area { center, radius } => regions
                .iter()
                .filter(|(_, secs)| secs.iter().any(|&k| meets(k, &cfg, center, radius)))
                .map(|(id, _)| Rcpt::Region(*id))
                .collect(),
        };
        if r.is_empty() {
            r.push(Rcpt::Global);
        }
        out.insert(m.id, r);
    }
    out
}

/// The routing law as a checker: every (message, recipient) pair delivered exactly once,
/// nothing else delivered, and each inbox in (sender id, send order) order with the global
/// phase's messages last.
fn check_routing(
    sent: &[Sent],
    delivered: &BTreeMap<Rcpt, Vec<u64>>,
    expected: &BTreeMap<u64, Vec<Rcpt>>,
) -> Result<(), String> {
    let mut want: BTreeMap<Rcpt, Vec<u64>> = BTreeMap::new();
    let mut order: Vec<&Sent> = sent.iter().collect();
    order.sort_by_key(|m| (m.from.is_none(), m.from, m.seq));
    for m in order {
        for &r in &expected[&m.id] {
            want.entry(r).or_default().push(m.id);
        }
    }
    let mut got = delivered.clone();
    got.retain(|_, v| !v.is_empty());
    if got != want {
        for (r, w) in &want {
            let g = got.get(r).cloned().unwrap_or_default();
            if &g != w {
                return Err(format!("{r:?}: expected {} messages {:?}.., got {} {:?}..", w.len(), &w[..w.len().min(4)], g.len(), &g[..g.len().min(4)]));
            }
        }
        return Err(format!("extra recipients: {:?}", got.keys().filter(|k| !want.contains_key(k)).collect::<Vec<_>>()));
    }
    Ok(())
}

/// Runs the routing scenario; returns every tick's deliveries (for the determinism comparison).
fn routing_run(threads: usize, schedule: Schedule) -> Vec<BTreeMap<Rcpt, Vec<u64>>> {
    let cfg = Config::new(16, 1).with_schedule(schedule);
    let mut w: Regions<Walker, Ping, ()> = Regions::new(cfg, ());
    w.spawn_all(clustered(23, 20, 40, 30.0));
    let sent: Mutex<Vec<Sent>> = Mutex::new(Vec::new());
    let wrong_owner = AtomicU64::new(0);
    let tile_deliveries = AtomicU64::new(0);
    let mut log = Vec::new();
    let (mut to_global, mut multi) = (0u64, 0u64);
    for t in 0..60u64 {
        sent.lock().unwrap().clear();
        let st = w.tick_with_global(
            threads,
            |ctx, _| {
                let id = ctx.region.id();
                let tick = ctx.region.tick();
                // Receiver's view: a tile message is here only if this region owns the tile.
                for env in ctx.inbox {
                    if let Target::Tile(tile) = env.target {
                        tile_deliveries.fetch_add(1, Ordering::Relaxed);
                        if !ctx.region.owns_tile(tile) {
                            wrong_owner.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                }
                for e in ctx.entities.iter_mut() {
                    drift(e, tick);
                }
                let mut seq = 0u64;
                let mut log = Vec::new();
                for k in 0..ctx.entities.len().min(3) {
                    let e = &ctx.entities[k];
                    let z = rnd(77, e.id, tick);
                    let tile = Tile::new((z % 620) as i32 - 54, ((z >> 20) % 620) as i32 - 54);
                    let area = Target::Area { center: e.tile(), radius: ((z >> 44) % 90) as u32 };
                    for target in [Target::Tile(tile), area] {
                        let pid = fold(fold(tick, key_bits(id.0)), seq);
                        ctx.out.send(target, Ping { id: pid });
                        log.push(Sent { from: Some(id), seq, target, id: pid });
                        seq += 1;
                    }
                }
                sent.lock().unwrap().extend(log);
            },
            |_, g: &mut GlobalCtx<'_, Walker, Ping>| {
                for seq in 0..3u64 {
                    let z = rnd(91, t, seq);
                    let tile = Tile::new((z % 600) as i32 - 44, ((z >> 20) % 600) as i32 - 44);
                    let target = if seq == 2 { Target::Global } else { Target::Tile(tile) };
                    let pid = fold(fold(t, u64::MAX), seq);
                    g.out.send(target, Ping { id: pid });
                    sent.lock().unwrap().push(Sent { from: None, seq, target, id: pid });
                }
            },
        );
        w.audit().unwrap();
        let sent_now = sent.lock().unwrap().clone();
        assert_eq!(st.messages as usize, sent_now.len(), "tick {t}");
        let sender: BTreeMap<u64, Option<RegionId>> = sent_now.iter().map(|m| (m.id, m.from)).collect();
        assert_eq!(sender.len(), sent_now.len(), "message ids are unique");
        let mut delivered: BTreeMap<Rcpt, Vec<u64>> = BTreeMap::new();
        w.visit_regions(|v| {
            delivered.insert(Rcpt::Region(v.id), v.inbox.iter().map(|e| e.msg.id).collect());
            // The envelope says who sent it.
            for env in v.inbox {
                assert_eq!(env.from, sender[&env.msg.id]);
            }
        });
        delivered.insert(Rcpt::Global, w.global_inbox().iter().map(|e| e.msg.id).collect());
        let expected = expected_recipients(&w, &sent_now);
        check_routing(&sent_now, &delivered, &expected).unwrap_or_else(|e| panic!("tick {t}: {e}"));
        to_global += expected.values().filter(|r| r[0] == Rcpt::Global).count() as u64;
        multi += expected.values().filter(|r| r.len() > 1).count() as u64;
        log.push(delivered);
    }
    assert_eq!(wrong_owner.load(Ordering::Relaxed), 0);
    assert!(tile_deliveries.load(Ordering::Relaxed) > 100);
    assert!(to_global > 100, "some messages had no owner: {to_global}");
    assert!(multi > 50, "some area messages reached several regions: {multi}");
    log
}

/// Law (routing): every message reaches exactly the owners of its target (the global phase
/// when there is none), exactly once each, in a fixed order (sender id, then send order, the
/// global phase last), the same for 1 and 8 threads and any schedule. Control: the checker
/// rejects a dropped, a duplicated, a misdirected and a reordered delivery.
#[test]
fn law_routing_exactly_once_to_the_owner_in_a_fixed_order() {
    let base = routing_run(1, Schedule::LargestFirst);
    assert_eq!(base, routing_run(8, Schedule::Shuffled(3)), "same deliveries, same order");
    assert_eq!(base, routing_run(4, Schedule::Reversed));

    // Controls on the checker, with a small world.
    let cfg = Config::new(16, 1);
    let mut w: Regions<Walker, Ping, ()> = Regions::new(cfg, ());
    w.spawn_all(block(0, 10, 10, 2, 2, 0.0));
    w.spawn_all(block(10, 200, 10, 2, 2, 0.0));
    let a = w.owner_of(Tile::new(10, 10)).unwrap();
    let b = w.owner_of(Tile::new(200, 10)).unwrap();
    let sent = [
        Sent { from: Some(a), seq: 0, target: Target::Tile(Tile::new(201, 11)), id: 1 },
        Sent { from: Some(a), seq: 1, target: Target::Area { center: Tile::new(100, 10), radius: 120 }, id: 2 },
        Sent { from: Some(b), seq: 0, target: Target::Tile(Tile::new(201, 12)), id: 3 },
        Sent { from: Some(b), seq: 1, target: Target::Tile(Tile::new(9000, 9000)), id: 4 },
    ];
    let expected = expected_recipients(&w, &sent);
    let good: BTreeMap<Rcpt, Vec<u64>> =
        [(Rcpt::Region(a), vec![2]), (Rcpt::Region(b), vec![1, 2, 3]), (Rcpt::Global, vec![4])].into();
    check_routing(&sent, &good, &expected).unwrap();
    let mut dropped = good.clone();
    dropped.get_mut(&Rcpt::Region(b)).unwrap().remove(0);
    let mut duplicated = good.clone();
    duplicated.get_mut(&Rcpt::Region(a)).unwrap().push(2);
    let mut misdirected = good.clone();
    misdirected.get_mut(&Rcpt::Global).unwrap().clear();
    misdirected.get_mut(&Rcpt::Region(a)).unwrap().push(4);
    let mut reordered = good.clone();
    reordered.get_mut(&Rcpt::Region(b)).unwrap().swap(0, 1);
    for (name, bad) in [("dropped", dropped), ("duplicated", duplicated), ("misdirected", misdirected), ("reordered", reordered)] {
        assert!(check_routing(&sent, &bad, &expected).is_err(), "[control] {name} must be rejected");
    }

    // Posts from outside a tick reach the region phase of the next tick.
    let seen = AtomicU64::new(0);
    w.post(Target::Tile(Tile::new(11, 11)), Ping { id: 77 });
    w.tick(2, |ctx, _| {
        for env in ctx.inbox {
            if env.msg.id == 77 && env.from.is_none() && ctx.region.owns_tile(Tile::new(11, 11)) {
                seen.fetch_add(1, Ordering::Relaxed);
            }
        }
    });
    assert_eq!(seen.load(Ordering::Relaxed), 1);
}

// ---------------------------------------------------------------------------------------------
// Determinism
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Debug, Default, PartialEq)]
struct WorldState {
    deaths: u64,
    spawned: u64,
    next_id: u64,
    unheard: u64,
}

impl StateHash for WorldState {
    fn state_hash(&self) -> u64 {
        fold(fold(fold(fold(0, self.deaths), self.spawned), self.next_id), self.unheard)
    }
}

#[derive(Clone, Debug, PartialEq)]
enum Msg {
    Noise { strength: u32 },
    Died { id: u64, x: i32, y: i32 },
}

impl StateHash for Msg {
    fn state_hash(&self) -> u64 {
        match *self {
            Msg::Noise { strength } => fold(1, strength as u64),
            Msg::Died { id, x, y } => fold(fold(fold(2, id), x as u64), y as u64),
        }
    }
}

#[derive(Clone, Copy)]
struct Twist<'a> {
    /// At this tick, move the walkers whose id is this modulo 1000 by one ulp.
    nudge: Option<(u64, u64)>,
    /// Let processing order leak in through a shared counter.
    leak: Option<&'a AtomicU64>,
}

fn det_region(ctx: &mut RegionCtx<'_, Walker, Msg>, g: &WorldState, tw: Twist<'_>) {
    let tick = ctx.region.tick();
    // Cohesion toward the region's centroid: an order-dependent float sum over the region.
    let n = ctx.entities.len().max(1) as f32;
    let (sx, sy) = ctx.entities.iter().fold((0.0f32, 0.0f32), |(a, b), e| (a + e.x, b + e.y));
    let (cx, cy) = (sx / n, sy / n);
    for env in ctx.inbox {
        if let (Msg::Noise { strength }, Target::Area { center, radius }) = (&env.msg, env.target) {
            for e in ctx.entities.iter_mut() {
                if e.tile().chebyshev(center) <= radius as u64 {
                    e.heard += strength;
                    e.vx += (center.x as f32 + 0.5 - e.x) * 0.002;
                    e.vy += (center.y as f32 + 0.5 - e.y) * 0.002;
                }
            }
        }
    }
    for e in ctx.entities.iter_mut() {
        e.vx += (cx - e.x) * 0.0001;
        e.vy += (cy - e.y) * 0.0001;
        drift(e, tick);
    }
    for e in ctx.entities.iter() {
        if (e.id + tick) % 211 == 0 {
            let strength = 1 + ((e.id + g.deaths) % 3) as u32;
            ctx.out.send(Target::Area { center: e.tile(), radius: 20 }, Msg::Noise { strength });
        }
    }
    let out = &mut ctx.out;
    ctx.entities.retain(|e| {
        if e.heard > 400 {
            let t = e.tile();
            out.send(Target::Global, Msg::Died { id: e.id, x: t.x, y: t.y });
            false
        } else {
            true
        }
    });
    if let Some((t, id)) = tw.nudge {
        if tick == t {
            for e in ctx.entities.iter_mut() {
                if e.id % 1000 == id {
                    e.x = f32::from_bits(e.x.to_bits() + 1);
                }
            }
        }
    }
    if let Some(c) = tw.leak {
        let k = c.fetch_add(1, Ordering::Relaxed);
        if let Some(e) = ctx.entities.first_mut() {
            e.heard = e.heard.wrapping_add((k % 3) as u32);
        }
    }
}

fn det_global(g: &mut WorldState, ctx: &mut GlobalCtx<'_, Walker, Msg>) {
    let tick = ctx.world.tick();
    for env in ctx.inbox {
        match env.msg {
            Msg::Died { id, x, y } => {
                g.deaths += 1;
                let z = rnd(404, id, tick);
                ctx.spawn.spawn(Walker {
                    id: g.next_id,
                    x: ((x + 200 + (z % 100) as i32) % SIZE as i32) as f32 + 0.5,
                    y: ((y + 200 + ((z >> 20) % 100) as i32) % SIZE as i32) as f32 + 0.5,
                    vx: unit(z) - 0.5,
                    vy: unit(mix64(z)) - 0.5,
                    heard: 0,
                });
                g.next_id += 1;
                g.spawned += 1;
            }
            Msg::Noise { .. } => g.unheard += 1,
        }
    }
    if tick % 25 == 0 {
        let c = Tile::new((tick * 37 % 512) as i32, (tick * 91 % 512) as i32);
        ctx.out.send(Target::Area { center: c, radius: 40 }, Msg::Noise { strength: 5 });
    }
}

/// Runs the determinism world; returns the state hash every 50 ticks and the structural churn.
fn det_run(threads: usize, schedule: Schedule, linger: u32, tw: Twist<'_>) -> (Vec<u64>, u32, u32, u64) {
    let cfg = Config::new(16, 1).with_linger(linger).with_schedule(schedule);
    let mut w: Regions<Walker, Msg, WorldState> =
        Regions::new(cfg, WorldState { next_id: 10_000, ..WorldState::default() });
    w.spawn_all(clustered(99, 40, 100, 45.0));
    let mut hashes = Vec::new();
    let (mut merges, mut splits) = (0, 0);
    let mut log = 0u64;
    for t in 1..=300u64 {
        let st = w.tick_with_global(threads, |ctx, g| det_region(ctx, g, tw), det_global);
        merges += st.merges;
        splits += st.splits;
        for c in w.crossings() {
            log = fold(fold(fold(fold(log, c.tick), c.entity), key_bits(c.from.0)), key_bits(c.to.0));
        }
        if t % 50 == 0 {
            w.audit().unwrap();
            hashes.push(w.state_hash());
            hashes.push(log);
        }
    }
    if std::env::var_os("KNOX_REGION_DEBUG").is_some() {
        eprintln!("det_run threads {threads} {schedule:?} linger {linger} nudge {:?}: hashes {hashes:x?} merges {merges} splits {splits} deaths {} entities {} regions {}", tw.nudge, w.global().deaths, w.entity_count(), w.region_count());
    }
    (hashes, merges, splits, w.global().deaths)
}

/// Law (determinism): the full state hash after every 50 ticks, and a digest of every tick's
/// crossing log, are identical for 1, 2, 4 and 8 threads and for every schedule, with merges,
/// splits, deaths, spawns and messages happening.
/// Controls: one walker moved by one ulp changes the hash from that tick on; a closure that
/// lets processing order leak in through a shared counter gives different hashes for two
/// schedules, so the comparison would catch such a leak.
#[test]
fn law_determinism_across_thread_counts_and_schedules() {
    let plain = Twist { nudge: None, leak: None };
    for linger in [0, 3] {
        let (base, merges, splits, deaths) = det_run(1, Schedule::LargestFirst, linger, plain);
        assert!(merges > 20 && splits > 20, "linger {linger}: merges {merges} splits {splits}");
        assert!(deaths > 50, "linger {linger}: deaths {deaths}");
        for threads in [1usize, 2, 4, 8] {
            for schedule in [Schedule::LargestFirst, Schedule::Reversed, Schedule::Shuffled(7), Schedule::Shuffled(1234)] {
                let (h, ..) = det_run(threads, schedule, linger, plain);
                assert_eq!(h, base, "linger {linger}, {threads} threads, {schedule:?}");
            }
        }
        // Control 1: a one-ulp change at tick 120 shows in the state hash at the next sample
        // (tick 150). `h` alternates state hash and crossing-log digest, every 50 ticks.
        let (h, ..) = det_run(4, Schedule::LargestFirst, linger, Twist { nudge: Some((120, 17)), leak: None });
        assert_eq!(h[..4], base[..4], "[control] identical before the nudge");
        assert_ne!(h[4], base[4], "[control] the nudge must show");
    }
    // Control 2: an order leak shows up between two schedules on one thread.
    let c1 = AtomicU64::new(0);
    let c2 = AtomicU64::new(0);
    let (h1, ..) = det_run(1, Schedule::LargestFirst, 0, Twist { nudge: None, leak: Some(&c1) });
    let (h2, ..) = det_run(1, Schedule::Reversed, 0, Twist { nudge: None, leak: Some(&c2) });
    let last_state = h1.len() - 2;
    assert_ne!(h1[last_state], h2[last_state], "[control] processing-order dependence must show");
}

// ---------------------------------------------------------------------------------------------
// Steady state
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct Osc {
    id: u64,
    bx: i32,
    by: i32,
    dir: i32,
    x: i32,
    y: i32,
}

impl Entity for Osc {
    fn tile(&self) -> Tile {
        Tile::new(self.x, self.y)
    }
    fn id(&self) -> u64 {
        self.id
    }
}

const PERIOD: u64 = 80;

fn tri(t: u64) -> i32 {
    let p = t % PERIOD;
    (if p < PERIOD / 2 { p } else { PERIOD - p }) as i32
}

/// Six pairs of clusters; in each pair the two clusters walk apart and back once per period,
/// so every pair splits and merges once per period, forever.
fn oscillators() -> Vec<Osc> {
    let mut v = Vec::new();
    for pair in 0..6 {
        let (cx, cy) = (100 + (pair % 3) * 300, 100 + (pair / 3) * 300);
        for side in [-1, 1] {
            for i in 0..30 {
                let bx = cx + side * (2 + (i % 6) * 2);
                let by = cy + (i / 6) * 2;
                v.push(Osc { id: v.len() as u64, bx, by, dir: side, x: bx, y: by });
            }
        }
    }
    v
}

fn osc_tick(ctx: &mut RegionCtx<'_, Osc, u32>, grow: bool) {
    let tick = ctx.region.tick() + 1;
    for e in ctx.entities.iter_mut() {
        e.x = e.bx + e.dir * tri(tick);
        e.y = e.by;
    }
    if let Some(e) = ctx.entities.first() {
        let (c, d) = (e.tile(), Tile::new(e.bx - e.dir * 30, e.by));
        ctx.out.send(Target::Area { center: c, radius: 10 }, 1);
        ctx.out.send(Target::Tile(d), 2);
        ctx.out.send(Target::Global, 3);
        if grow {
            let extra = e.clone();
            ctx.entities.push(extra);
        }
    }
}

fn osc_run(grow: bool) -> (Vec<Reserved>, u32, u32) {
    let mut w: Regions<Osc, u32, ()> = Regions::new(Config::new(16, 1), ());
    w.spawn_all(oscillators());
    let mut seen = Vec::new();
    let (mut merges, mut splits) = (0, 0);
    for t in 0..6 * PERIOD {
        let st = w.tick_with_global(4, |ctx, _| osc_tick(ctx, grow), |_, g| {
            g.out.send(Target::Global, 9);
        });
        if t >= 3 * PERIOD {
            merges += st.merges;
            splits += st.splits;
            seen.push(w.reserved());
        }
    }
    w.audit().unwrap();
    (seen, merges, splits)
}

/// Law (steady state): in a world whose structure repeats, after a warm-up of three periods no
/// buffer the crate owns changes capacity for three more periods (every tick checked), while
/// regions keep merging and splitting and messages keep flowing. Control: a closure that adds
/// one entity per region per tick makes the fingerprint change.
#[test]
fn law_steady_state_buffers_are_reused() {
    let (seen, merges, splits) = osc_run(false);
    assert!(merges >= 18 && splits >= 18, "churn in the measured periods: merges {merges} splits {splits}");
    let first = seen[0];
    for (i, r) in seen.iter().enumerate() {
        assert_eq!(*r, first, "tick {}: reserved space changed", 3 * PERIOD as usize + i);
    }
    assert!(first.region_elems > 0 && first.map_capacity > 0);

    let (grown, ..) = osc_run(true);
    assert!(grown.iter().any(|r| *r != grown[0]), "[control] growth must show in the fingerprint");
}

// ---------------------------------------------------------------------------------------------
// Edge cases
// ---------------------------------------------------------------------------------------------

/// Law (empty world): ticking a world with no entities runs no region closure, keeps zero
/// regions, sends posts to the global phase, and is deterministic.
#[test]
fn law_empty_world() {
    let cfg = Config::new(16, 1);
    let mut w: Regions<Walker, Ping, ()> = Regions::new(cfg, ());
    w.audit().unwrap();
    for threads in [1, 2, 8] {
        let st = w.tick(threads, |_, _| panic!("no region exists to tick"));
        assert_eq!((st.regions, st.sections, st.entities, st.threads_used), (0, 0, 0, 1));
    }
    w.audit().unwrap();
    w.post(Target::Tile(Tile::new(3, 3)), Ping { id: 1 });
    w.post(Target::Area { center: Tile::new(0, 0), radius: 1000 }, Ping { id: 2 });
    let mut got = Vec::new();
    let st = w.tick_with_global(4, |_, _| panic!("no region"), |_, g| {
        got.extend(g.inbox.iter().map(|e| e.msg.id));
    });
    assert_eq!(got, vec![1, 2]);
    assert_eq!((st.messages, st.to_global, st.deliveries), (2, 2, 0));
    let mut fresh: Regions<Walker, Ping, ()> = Regions::new(cfg, ());
    for _ in 0..4 {
        fresh.tick(1, |_, _| {});
    }
    assert_eq!(fresh.state_hash(), w.state_hash());
    // Control: one more tick is a different state.
    fresh.tick(1, |_, _| {});
    assert_ne!(fresh.state_hash(), w.state_hash());
}

/// Law (single entity): one walker crossing many sections is always one region of one section,
/// named by that section, never merges or splits, and every section crossing is one entry in
/// the crossing log (from its old section's id to its new one's).
#[test]
fn law_single_entity() {
    for r in [0, 1, 2] {
        let mut w: Regions<Walker, (), ()> = Regions::new(Config::new(16, r), ());
        w.spawn(Walker { id: 1, x: 3.5, y: 3.5, vx: 1.0, vy: 0.3, heard: 0 });
        assert_eq!(w.owner_of(Tile::new(3, 3)), Some(RegionId(SectionKey::new(0, 0))));
        let mut crossings = 0;
        let mut sec = SectionKey::new(0, 0);
        for t in 0..300 {
            let st = w.tick(2, |ctx, _| {
                for e in ctx.entities.iter_mut() {
                    e.x += e.vx;
                    e.y += e.vy;
                }
            });
            w.audit().unwrap();
            assert_eq!((w.region_count(), w.section_count(), w.entity_count()), (1, 1, 1), "R={r} tick {t}");
            let now = w.config().section_of(tiles(&w)[0]);
            assert_eq!(w.owner_of(tiles(&w)[0]), Some(RegionId(now)), "R={r} tick {t}");
            let crossed = (now != sec) as u32;
            assert_eq!((st.sections_created, st.sections_released), (crossed, crossed), "R={r} tick {t}");
            let log: Vec<_> = w.crossings().iter().map(|c| (c.entity, c.from, c.to)).collect();
            if crossed == 1 {
                assert_eq!(log, vec![(1, RegionId(sec), RegionId(now))], "R={r} tick {t}");
            } else {
                assert!(log.is_empty(), "R={r} tick {t}");
            }
            assert_eq!((st.merges, st.splits, st.regions_created, st.regions_freed), (0, 0, 0, 0));
            crossings += crossed;
            sec = now;
        }
        assert!(crossings > 20, "crossed {crossings} sections");
    }
}

/// Law (linger): with `linger_ticks = L`, a section left empty stays owned for L ticks and is
/// released at the end of the (L+1)th; with 0 it goes at once. And it damps thrash: a walker
/// hopping in and out of the gap between two clusters merges and splits them every tick
/// without linger, once with it.
#[test]
fn law_linger_holds_a_section_then_releases_it() {
    for linger in [0u32, 1, 3] {
        let mut w: Regions<Walker, (), ()> = Regions::new(Config::new(16, 1).with_linger(linger), ());
        w.spawn(Walker { id: 1, x: 8.5, y: 8.5, vx: 0.0, vy: 0.0, heard: 0 });
        for t in 0..6u32 {
            w.tick(1, |ctx, _| {
                if ctx.region.tick() == 0 {
                    ctx.entities[0].x = 24.5; // into the next section, then stay
                }
            });
            w.audit().unwrap();
            let want = if t < linger { 2 } else { 1 };
            assert_eq!(w.section_count(), want, "linger {linger} after tick {t}");
            assert_eq!(w.region_count(), 1);
        }
    }

    let churn = |linger: u32| {
        let mut w: Regions<Walker, (), ()> = Regions::new(Config::new(16, 1).with_linger(linger), ());
        w.spawn_all(block(0, 2, 2, 5, 2, 0.0)); // section (0, 0)
        w.spawn_all(block(100, 34, 2, 5, 2, 0.0)); // section (2, 0): two apart, separate
        w.spawn(Walker { id: 999, x: 20.5, y: 300.5, vx: 0.0, vy: 0.0, heard: 0 });
        assert_eq!(w.region_count(), 3);
        let (mut merges, mut splits) = (0, 0);
        for _ in 0..100 {
            let st = w.tick(2, |ctx, _| {
                let near = ctx.region.tick() % 2 == 0;
                for e in ctx.entities.iter_mut() {
                    if e.id == 999 {
                        e.y = if near { 5.5 } else { 300.5 };
                    }
                }
            });
            w.audit().unwrap();
            merges += st.merges;
            splits += st.splits;
        }
        (merges, splits)
    };
    let (m0, s0) = churn(0);
    let (m2, s2) = churn(2);
    assert!(m0 >= 45 && s0 >= 45, "without linger: merges {m0} splits {s0}");
    assert!(m2 <= 1 && s2 == 0, "with linger 2: merges {m2} splits {s2}");
}

/// Law (hand-off): an entity a region moves onto another region's tile, or adds there, belongs
/// to that region after the tick.
#[test]
fn law_handoff_to_the_owner_of_the_new_tile() {
    let mut w: Regions<Walker, (), ()> = Regions::new(Config::new(16, 1), ());
    w.spawn_all(block(0, 10, 10, 3, 3, 0.0));
    w.spawn_all(block(100, 500, 500, 3, 3, 0.0));
    let a = w.owner_of(Tile::new(10, 10)).unwrap();
    let b = w.owner_of(Tile::new(500, 500)).unwrap();
    let st = w.tick(2, |ctx, _| {
        if ctx.region.owns_tile(Tile::new(10, 10)) {
            let mut extra = ctx.entities[0].clone();
            extra.id = 50;
            extra.x = 501.5;
            extra.y = 501.5;
            ctx.entities.push(extra);
            ctx.entities[1].x = 502.5;
            ctx.entities[1].y = 500.5;
        }
    });
    w.audit().unwrap();
    assert_eq!(st.moved, 2);
    let ids = region_of_walker(&w);
    assert_eq!(ids[&50], b);
    assert_eq!(ids.values().filter(|&&r| r == a).count(), 8);
    assert_eq!(ids.values().filter(|&&r| r == b).count(), 11);
}

// ---------------------------------------------------------------------------------------------
// Crossing log
// ---------------------------------------------------------------------------------------------

/// The crossing log as a checker: exactly one entry per walker that ended the tick outside the
/// sections its region owned before the tick, from that region's id to the id of the region
/// holding it now, stamped with the tick.
fn check_crossings(
    tick: u64,
    before: &BTreeMap<u64, (RegionId, BTreeSet<SectionKey>)>,
    after: &BTreeMap<u64, (RegionId, Tile)>,
    cfg: &Config,
    log: &[(u64, u64, RegionId, RegionId)],
) -> Result<usize, String> {
    let mut want = Vec::new();
    for (&id, &(to, tile)) in after {
        let (from, secs) = &before[&id];
        if !secs.contains(&cfg.section_of(tile)) {
            want.push((tick, id, *from, to));
        }
    }
    let mut got = log.to_vec();
    got.sort_by_key(|c| c.1);
    if got != want {
        return Err(format!("{} logged, {} moved; first difference near {:?} / {:?}", got.len(), want.len(),
            got.iter().zip(&want).find(|(a, b)| a != b), (got.len(), want.len())));
    }
    Ok(want.len())
}

/// Law (crossing log): after every tick, `crossings()` lists exactly the walkers that left
/// their region's sections, once each, with the right ids and tick, in a fixed order (ascending
/// id of the region left). (Its buffer's reuse is part of the steady-state law.) Control: the
/// checker rejects a dropped entry, a duplicate, and a wrong destination.
#[test]
fn law_crossing_log_matches_the_entities_that_moved() {
    let cfg = Config::new(16, 1);
    let mut w: Regions<Walker, (), ()> = Regions::new(cfg, ());
    w.spawn_all(clustered(61, 15, 100, 40.0));
    let (mut total, mut changed_region) = (0, 0);
    for t in 0..150u64 {
        let mut before = BTreeMap::new();
        w.visit_regions(|v| {
            let secs: BTreeSet<SectionKey> = v.sections.iter().copied().collect();
            for e in v.entities {
                before.insert(e.id, (v.id, secs.clone()));
            }
        });
        w.tick(4, |ctx, _| {
            let tick = ctx.region.tick();
            for e in ctx.entities.iter_mut() {
                drift(e, tick);
            }
        });
        let mut after = BTreeMap::new();
        w.visit_regions(|v| {
            for e in v.entities {
                after.insert(e.id, (v.id, e.tile()));
            }
        });
        let log: Vec<_> = w.crossings().iter().map(|c| (c.tick, c.entity, c.from, c.to)).collect();
        total += check_crossings(t, &before, &after, &cfg, &log).unwrap_or_else(|e| panic!("tick {t}: {e}"));
        changed_region += log.iter().filter(|c| c.2 != c.3).count();
        // Fixed order: ascending id of the region left.
        assert!(log.windows(2).all(|p| p[0].2 <= p[1].2), "tick {t}");
        if t == 149 && !log.is_empty() {
            // Controls on the checker with this tick's real log.
            let mut dropped = log.clone();
            dropped.pop();
            let mut duplicated = log.clone();
            duplicated.push(log[0]);
            let mut misdirected = log.clone();
            misdirected[0].3 = RegionId(SectionKey::new(-99, -99));
            for (name, bad) in [("dropped", dropped), ("duplicated", duplicated), ("misdirected", misdirected)] {
                assert!(check_crossings(t, &before, &after, &cfg, &bad).is_err(), "[control] {name}");
            }
        }
    }
    assert!(total > 300, "walkers crossed: {total}");
    assert!(changed_region > 50, "some crossings changed region id: {changed_region}");
}

// ---------------------------------------------------------------------------------------------
// Shared reads
// ---------------------------------------------------------------------------------------------

/// A small world with merges behind it, messages in its inboxes and a post queued.
fn small_world() -> Regions<Walker, Ping, ()> {
    let mut w: Regions<Walker, Ping, ()> = Regions::new(Config::new(16, 1), ());
    w.spawn_all(clustered(31, 6, 25, 30.0));
    for _ in 0..5 {
        w.tick(2, |ctx, _| {
            let t = ctx.region.tick();
            for e in ctx.entities.iter_mut() {
                drift(e, t);
            }
            if let Some(c) = ctx.entities.first().map(|e| e.tile()) {
                ctx.out.send(Target::Area { center: c, radius: 30 }, Ping { id: t });
            }
        });
    }
    w.post(Target::Tile(Tile::new(1, 1)), Ping { id: 99 });
    w
}

/// Everything the `&self` methods report.
#[derive(Debug, PartialEq)]
struct Reads {
    entities: usize,
    regions: usize,
    sections: usize,
    hash: u64,
    reserved: Reserved,
    crossings: usize,
    global_inbox: usize,
    tick: u64,
    ids: Vec<RegionId>,
    owners: Vec<Option<RegionId>>,
}

fn reads(w: &Regions<Walker, Ping, ()>) -> Reads {
    let mut ids = Vec::new();
    let mut owners = Vec::new();
    w.visit_regions(|v| {
        ids.push(v.id);
        owners.extend(v.entities.iter().map(|e| w.owner_of(e.tile())));
    });
    Reads {
        entities: w.entity_count(),
        regions: w.region_count(),
        sections: w.section_count(),
        hash: w.state_hash(),
        reserved: w.reserved(),
        crossings: w.crossings().len(),
        global_inbox: w.global_inbox().len(),
        tick: w.tick_count(),
        ids,
        owners,
    }
}

/// Law (shared reads, re-entrant): every `&self` method called from inside `visit_regions`,
/// a nested `visit_regions` and `audit` included, returns what it returns outside, and nothing
/// panics or blocks.
#[test]
fn law_reads_inside_visit_regions_see_the_same_world() {
    let w = small_world();
    let outside = reads(&w);
    assert!(outside.regions > 1 && outside.entities == 150);
    let mut visits = 0;
    w.visit_regions(|v| {
        visits += 1;
        assert_eq!(reads(&w), outside, "inside {:?}", v.id);
        w.audit().unwrap();
        assert_eq!(w.owner_of(v.entities[0].tile()), Some(v.id));
        let mut nested = 0;
        w.visit_regions(|_| {
            nested += 1;
            w.visit_regions(|_| {});
        });
        assert_eq!(nested, outside.regions);
        assert_eq!((w.config().merge_radius, *w.global()), (1, ()));
    });
    assert_eq!(visits, outside.regions);
}

/// Law (shared reads, concurrent): while one thread is inside `visit_regions`, another
/// thread's reads of the same world succeed and agree. Barriers line the two threads up, so
/// the overlap is certain rather than left to timing; then four threads read at once, each
/// also inside its own `visit_regions`, and all agree.
#[test]
fn law_reads_from_two_threads_at_once() {
    let w = small_world();
    let outside = reads(&w);
    let inside = std::sync::Barrier::new(2);
    let done = std::sync::Barrier::new(2);
    std::thread::scope(|s| {
        let reader = s.spawn(|| {
            inside.wait();
            let got = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let r = reads(&w);
                w.audit().map(|_| r)
            }));
            done.wait();
            got
        });
        let mut first = true;
        w.visit_regions(|_| {
            if first {
                first = false;
                inside.wait();
                done.wait();
            }
        });
        match reader.join().unwrap() {
            Ok(Ok(r)) => assert_eq!(r, outside),
            Ok(Err(e)) => panic!("audit from the second thread: {e}"),
            Err(_) => panic!("a read from a second thread panicked while the first was inside visit_regions"),
        }
    });
    std::thread::scope(|s| {
        let all: Vec<_> = (0..4)
            .map(|_| {
                s.spawn(|| {
                    let mut agreed = 0;
                    for _ in 0..20 {
                        w.visit_regions(|_| {
                            if reads(&w) == outside {
                                agreed += 1;
                            }
                        });
                    }
                    agreed
                })
            })
            .collect();
        for h in all {
            assert_eq!(h.join().unwrap(), 20 * outside.regions);
        }
    });
}

// ---------------------------------------------------------------------------------------------
// Linger and spawns
// ---------------------------------------------------------------------------------------------

/// Law (a spawn restarts the linger count): with L = 3, a section that has ended three ticks
/// empty (ticks 0-2) and then gets an entity, from the global phase's spawner at tick 2 or from
/// `spawn` between ticks 2 and 3, counts its linger again from there: when that entity walks
/// out in tick 3, the section is kept through ticks 3-5 and released at the end of tick 6, as
/// for any section an entity has left. Control: with no spawn it goes at the end of tick 3.
#[test]
fn law_a_spawn_into_a_lingering_section_restarts_its_linger_count() {
    let at = |id, x: f32, y: f32| Walker { id, x, y, vx: 0.0, vy: 0.0, heard: 0 };
    let released_after = |how: u32| {
        let mut w: Regions<Walker, (), ()> = Regions::new(Config::new(16, 1).with_linger(3), ());
        // A stays in (0, 0); B starts in X = (1, 0) and walks into (0, 0) in tick 0.
        w.spawn_all([at(1, 8.5, 8.5), at(2, 24.5, 8.5)]);
        let x_owned = |w: &Regions<Walker, (), ()>| w.owner_of(Tile::new(24, 8)).is_some();
        let mut released = None;
        for t in 0..12u64 {
            w.tick_with_global(
                1,
                |ctx, _| {
                    let tick = ctx.region.tick();
                    for e in ctx.entities.iter_mut() {
                        if (e.id == 2 && tick == 0) || (e.id == 3 && tick == 3) {
                            e.x = 8.5;
                            e.y = 10.5;
                        }
                    }
                },
                |_, g| {
                    if how == 1 && t == 2 {
                        g.spawn.spawn(at(3, 24.5, 8.5));
                    }
                },
            );
            if how == 2 && t == 2 {
                w.spawn(at(3, 24.5, 8.5));
            }
            w.audit().unwrap_or_else(|e| panic!("how {how} after tick {t}: {e}"));
            assert_eq!(w.entity_count(), if how == 0 || t < 2 { 2 } else { 3 });
            if released.is_none() && !x_owned(&w) {
                released = Some(t);
            }
        }
        released
    };
    assert_eq!(released_after(1), Some(6), "spawned by the global phase");
    assert_eq!(released_after(2), Some(6), "spawned between ticks");
    assert_eq!(released_after(0), Some(3), "[control] no spawn: released after its 4th empty tick");
}

// ---------------------------------------------------------------------------------------------
// State hash
// ---------------------------------------------------------------------------------------------

/// Law (the sender is part of the state): two worlds that differ only in who sent the one
/// message in their global inbox (the region named by section (-1, -1), whose id packs to
/// u64::MAX, or the global phase, which has no sender) hash differently. Control: the same
/// sender in both hashes alike.
#[test]
fn law_a_message_from_no_region_never_hashes_like_one_from_a_region() {
    let make = |from_region: bool| {
        let mut w: Regions<Walker, Ping, ()> = Regions::new(Config::new(16, 1), ());
        w.spawn(Walker { id: 1, x: -8.5, y: -8.5, vx: 0.0, vy: 0.0, heard: 0 });
        assert_eq!(w.owner_of(Tile::new(-9, -9)), Some(RegionId(SectionKey::new(-1, -1))));
        w.tick_with_global(
            1,
            |ctx, _| {
                if from_region {
                    ctx.out.send(Target::Global, Ping { id: 5 });
                }
            },
            |_, g| {
                if !from_region {
                    g.out.send(Target::Global, Ping { id: 5 });
                }
            },
        );
        w
    };
    let (a, b) = (make(true), make(false));
    assert_eq!(a.global_inbox().len(), 1);
    assert_eq!(b.global_inbox().len(), 1);
    assert_eq!(a.global_inbox()[0].from, Some(RegionId(SectionKey::new(-1, -1))));
    assert_eq!(b.global_inbox()[0].from, None);
    assert_eq!((a.global_inbox()[0].target, &a.global_inbox()[0].msg), (b.global_inbox()[0].target, &b.global_inbox()[0].msg));
    assert_ne!(a.state_hash(), b.state_hash(), "a region's message and a sender-less one must not collide");
    assert_eq!(make(true).state_hash(), a.state_hash(), "[control] the same sender hashes alike");
    assert_eq!(make(false).state_hash(), b.state_hash(), "[control] the same sender hashes alike");
}

// ---------------------------------------------------------------------------------------------
// Configuration
// ---------------------------------------------------------------------------------------------

/// Law (hand-built configurations): `section_of`, `section_tiles` and `interaction_radius` do
/// not overflow for a `section_shift` of 31 or more or a large merge radius, which only
/// `validate` (and so `Regions::new`) rejects: the sizes saturate at `u32::MAX`, and
/// `section_of` stays exact floor division. Values in range are unchanged.
#[test]
fn law_out_of_range_configs_do_not_overflow() {
    for shift in [31u32, 32, 40, u32::MAX] {
        let cfg = Config { section_shift: shift, merge_radius: 3, linger_ticks: 0, schedule: Schedule::LargestFirst };
        assert!(cfg.validate().is_err());
        assert_eq!(cfg.section_of(Tile::new(i32::MIN, -1)), SectionKey::new(-1, -1), "shift {shift}");
        assert_eq!(cfg.section_of(Tile::new(0, i32::MAX)), SectionKey::new(0, 0), "shift {shift}");
        assert_eq!(cfg.section_tiles(), if shift < 32 { 1u32 << shift } else { u32::MAX });
        assert_eq!(cfg.interaction_radius(), u32::MAX);
    }
    let wide = Config { section_shift: 24, merge_radius: 1000, ..Config::new(1, 0) };
    assert_eq!(wide.interaction_radius(), u32::MAX);
    let cfg = Config::new(32, 2);
    assert_eq!((cfg.section_tiles(), cfg.interaction_radius()), (32, 64));
    assert_eq!(cfg.section_of(Tile::new(-1, 31)), SectionKey::new(-1, 0));
    assert_eq!(cfg.section_of(Tile::new(i32::MIN, i32::MAX)), SectionKey::new(-(1 << 26), (1 << 26) - 1));
}
