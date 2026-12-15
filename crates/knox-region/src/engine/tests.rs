use std::collections::BTreeMap;

use super::*;
use crate::{Config, Entity, Tile};

#[derive(Clone, Debug, PartialEq)]
struct P(i32, i32);
impl Entity for P {
    fn tile(&self) -> Tile {
        Tile::new(self.0, self.1)
    }
    fn id(&self) -> u64 {
        SectionKey::new(self.0, self.1).packed()
    }
}

/// The storage slot of the region owning `t` (private: no result may depend on it).
fn slot_of<E: Entity, M, G>(w: &Regions<E, M, G>, t: Tile) -> u32 {
    w.map[&w.cfg.section_of(t)].owner
}

fn world() -> Regions<P, (), ()> {
    let mut w = Regions::new(Config::new(16, 1), ());
    w.spawn_all([P(5, 5), P(6, 7), P(200, 200), P(210, 205), P(500, 40)]);
    w
}

#[test]
fn audit_passes_on_a_fresh_world() {
    let w = world();
    assert_eq!(w.region_count(), 3);
    w.audit().unwrap();
}

// Controls: each planted corruption must be caught by `audit`.

#[test]
fn audit_catches_an_entity_in_the_wrong_region() {
    let mut w = world();
    let a = slot_of(&w, Tile::new(5, 5)) as usize;
    w.slots[a].entities.push(P(200, 201));
    assert!(w.audit().unwrap_err().contains("owned by region"));
}

#[test]
fn audit_catches_a_section_owned_by_the_wrong_region() {
    let mut w = world();
    let b = slot_of(&w, Tile::new(200, 200));
    w.map.get_mut(&SectionKey::new(0, 0)).unwrap().owner = b;
    assert!(w.audit().is_err());
}

#[test]
fn audit_catches_two_regions_within_the_merge_radius() {
    let mut w = world();
    // A second region one section away from the first, built by hand.
    let s = w.alloc();
    let k = SectionKey::new(1, 0);
    w.map.insert(k, Info { owner: s, local: 0, mark: 0, comp: 0 });
    let r = &mut w.slots[s as usize];
    r.add_section(k, 1, 0, 0);
    r.entities.push(P(17, 3));
    assert!(w.audit().unwrap_err().contains("within the merge radius"));
}

#[test]
fn audit_catches_a_disconnected_region() {
    let mut w = world();
    let a = slot_of(&w, Tile::new(5, 5));
    let k = SectionKey::new(3, 0);
    let r = &mut w.slots[a as usize];
    let local = r.add_section(k, 1, 0, 0);
    r.entities.push(P(50, 2));
    w.map.insert(k, Info { owner: a, local, mark: 0, comp: 0 });
    assert!(w.audit().unwrap_err().contains("not connected"));
}

#[test]
fn audit_catches_an_empty_section_that_is_not_lingering() {
    let mut w = world();
    let c = slot_of(&w, Tile::new(500, 40)) as usize;
    w.slots[c].entities.clear();
    assert!(w.audit().unwrap_err().contains("not lingering"));
}

#[test]
fn audit_catches_an_occupied_section_whose_linger_count_did_not_restart() {
    let mut w = world();
    let a = slot_of(&w, Tile::new(5, 5)) as usize;
    w.slots[a].sec.idle[0] = 2;
    assert!(w.audit().unwrap_err().contains("linger count"));
}

#[test]
fn audit_catches_a_stale_bounding_box() {
    let mut w = world();
    let b = slot_of(&w, Tile::new(200, 200)) as usize;
    w.slots[b].max = SectionKey::new(99, 99);
    assert!(w.audit().unwrap_err().contains("out of date"));
}

#[test]
fn audit_catches_a_live_slot_on_the_free_list() {
    let mut w = world();
    w.free.push(0);
    assert!(w.audit().is_err());
}

#[test]
fn area_of_the_whole_plane_routes_without_overflow() {
    // Section size 1 and the largest radius: 2^32 x 2^32 cells, which overflows a u64
    // product; routing must fall back to scanning the regions, not wrap and scan cells.
    let mut w: Regions<P, u8, ()> = Regions::new(Config::new(1, 1), ());
    w.spawn_all([P(i32::MIN, i32::MIN), P(0, 0), P(i32::MAX, i32::MAX)]);
    assert_eq!(w.region_count(), 3);
    w.post(Target::Area { center: Tile::new(0, 0), radius: u32::MAX }, 7);
    let mut seen = std::sync::atomic::AtomicU32::new(0);
    let st = w.tick(1, |ctx, _| {
        seen.fetch_add(ctx.inbox.len() as u32, std::sync::atomic::Ordering::Relaxed);
    });
    assert_eq!((st.messages, st.deliveries, st.to_global), (1, 3, 0));
    assert_eq!(*seen.get_mut(), 3, "every region got the whole-plane message once");
}

#[test]
fn audit_catches_a_stale_region_id() {
    let mut w = world();
    let a = slot_of(&w, Tile::new(5, 5)) as usize;
    w.canon[a] = SectionKey::new(-1, -1);
    assert!(w.audit().unwrap_err().contains("smallest section"));
}

#[test]
fn split_names_each_side_by_its_smallest_section_and_keeps_order_on_the_bigger() {
    let mut w: Regions<P, (), ()> = Regions::new(Config::new(16, 1), ());
    // One region: 1 entity at the left, a bridge, 3 at the right.
    w.spawn_all([P(1, 1), P(17, 1), P(33, 1), P(35, 1), P(34, 1)]);
    assert_eq!(w.region_count(), 1);
    assert_eq!(w.owner_of(Tile::new(33, 1)), Some(RegionId(SectionKey::new(0, 0))));
    let slot_before = slot_of(&w, Tile::new(33, 1));
    // Remove the bridge in the region phase.
    w.tick(1, |ctx, _| ctx.entities.retain(|p| p.0 != 17));
    w.audit().unwrap();
    assert_eq!(w.region_count(), 2);
    assert_eq!(w.owner_of(Tile::new(1, 1)), Some(RegionId(SectionKey::new(0, 0))));
    assert_eq!(w.owner_of(Tile::new(33, 1)), Some(RegionId(SectionKey::new(2, 0))));
    // The bigger side stays where it was, in its order.
    assert_eq!(slot_of(&w, Tile::new(33, 1)), slot_before);
    let mut right = Vec::new();
    w.visit_regions(|v| {
        if v.id == RegionId(SectionKey::new(2, 0)) {
            right.extend(v.entities.iter().map(|p| p.0));
        }
    });
    assert_eq!(right, vec![33, 35, 34]);
}

/// A walker on integer tiles that bounces inside [0, 256).
#[derive(Clone, Debug, PartialEq)]
struct Q {
    id: u64,
    x: i32,
    y: i32,
    vx: i32,
    vy: i32,
}
impl Entity for Q {
    fn tile(&self) -> Tile {
        Tile::new(self.x, self.y)
    }
    fn id(&self) -> u64 {
        self.id
    }
}
impl StateHash for Q {
    fn state_hash(&self) -> u64 {
        fold(fold(self.id, SectionKey::new(self.x, self.y).packed()), SectionKey::new(self.vx, self.vy).packed())
    }
}

fn cluster(first: u64, cx: i32, cy: i32, vx: i32, vy: i32) -> Vec<Q> {
    (0..12).map(|i| Q { id: first + i as u64, x: cx + (i % 4) * 3, y: cy + (i / 4) * 3, vx, vy }).collect()
}

fn bounce(ctx: &mut RegionCtx<'_, Q, ()>, _: &()) {
    let lone = ctx.region.tick() == 0;
    ctx.entities.retain(|q| !(lone && q.id == 999));
    for q in ctx.entities.iter_mut() {
        q.x += q.vx;
        q.y += q.vy;
        if !(0..256).contains(&q.x) {
            q.vx = -q.vx;
            q.x += 2 * q.vx;
        }
        if !(0..256).contains(&q.y) {
            q.vy = -q.vy;
            q.y += 2 * q.vy;
        }
    }
}

/// Law (canonical ids): two worlds with the same contents but different storage histories
/// (spawned in a different order, so every region sits in a different slot and the free
/// lists differ) keep the same region ids and the same state hash through merges and
/// splits. Control: a digest that folds the slot numbers in tells the two worlds apart.
#[test]
fn ids_and_hash_do_not_depend_on_slot_history() {
    let clusters = || {
        vec![
            cluster(0, 20, 20, 2, 1),
            cluster(100, 200, 40, -1, 2),
            cluster(200, 60, 200, 1, -2),
            cluster(300, 220, 220, -2, -1),
            cluster(400, 120, 120, 1, 1),
            cluster(500, 30, 130, 2, -1),
            cluster(600, 180, 100, -1, -1),
        ]
    };
    // Far from every cluster, so it is a region of its own (removed in the first tick).
    let lone = Q { id: 999, x: 1000, y: 1000, vx: 0, vy: 0 };
    let mut a: Regions<Q, (), ()> = Regions::new(Config::new(16, 1), ());
    a.spawn(lone.clone());
    for c in clusters() {
        a.spawn_all(c);
    }
    let mut b: Regions<Q, (), ()> = Regions::new(Config::new(16, 1), ());
    for c in clusters().into_iter().rev() {
        b.spawn_all(c);
    }
    b.spawn(lone);
    let slot_digest = |w: &Regions<Q, (), ()>| {
        let mut h = 0;
        w.visit_regions(|v| h = fold(fold(h, v.id.0.packed()), slot_of(w, v.entities[0].tile()) as u64));
        h
    };
    let (mut merges, mut splits, mut slots_differed) = (0, 0, 0);
    for t in 0..300 {
        let sa = a.tick(2, bounce);
        let sb = b.tick(3, bounce);
        a.audit().unwrap();
        b.audit().unwrap();
        assert_eq!(a.state_hash(), b.state_hash(), "tick {t}");
        let (mut ia, mut ib) = (Vec::new(), Vec::new());
        a.visit_regions(|v| ia.push(v.id));
        b.visit_regions(|v| ib.push(v.id));
        assert_eq!(ia, ib, "tick {t}");
        assert_eq!(a.crossings(), b.crossings(), "tick {t}");
        assert_eq!((sa.merges, sa.splits, sa.moved), (sb.merges, sb.splits, sb.moved), "tick {t}");
        merges += sa.merges;
        splits += sa.splits;
        if slot_digest(&a) != slot_digest(&b) {
            slots_differed += 1;
        }
    }
    assert!(merges > 5 && splits > 5, "merges {merges} splits {splits}");
    assert!(slots_differed > 250, "[control] the storage histories really differ: {slots_differed} of 300 ticks");
}

// ---------------------------------------------------------------------------------------------
// Incremental splits
// ---------------------------------------------------------------------------------------------

/// A random walker whose every step is a pure function of (seed, id, tick), so two worlds that
/// order their entities differently still evolve the same sets.
#[derive(Clone, Debug, PartialEq)]
struct Rw {
    id: u64,
    x: i32,
    y: i32,
}
impl Entity for Rw {
    fn tile(&self) -> Tile {
        Tile::new(self.x, self.y)
    }
    fn id(&self) -> u64 {
        self.id
    }
}

/// Steps of one or two tiles, now and then a jump across the map (around the origin, so
/// negative sections split too), a few deaths and births.
fn rw_tick(ctx: &mut RegionCtx<'_, Rw, ()>, seed: u64) {
    let t = ctx.region.tick();
    let mut born = Vec::new();
    ctx.entities.retain_mut(|e| {
        let z = mix64(seed ^ mix64(e.id ^ mix64(t ^ 0xA5A5)));
        if z % 113 == 0 {
            return false;
        }
        if z % 127 == 1 {
            born.push(Rw { id: mix64(z ^ 0x77), x: e.x, y: e.y });
        }
        if (z >> 7) % 41 == 0 {
            e.x = ((z >> 13) % 160) as i32 - 40;
            e.y = ((z >> 29) % 160) as i32 - 40;
        } else {
            e.x += ((z >> 13) % 5) as i32 - 2;
            e.y += ((z >> 21) % 5) as i32 - 2;
        }
        true
    });
    ctx.entities.extend(born);
}

fn rw_start(seed: u64) -> Vec<Rw> {
    let mut v = Vec::new();
    for c in 0..2 + seed % 6 {
        let z = mix64(seed ^ c);
        let (cx, cy) = (((z >> 8) % 120) as i32 - 30, ((z >> 24) % 120) as i32 - 30);
        let spread = 4 + (z >> 50) % 40;
        for i in 0..5 + (z >> 40) % 40 {
            let q = mix64(z ^ i);
            let (ox, oy) = ((q % spread) as i32 - spread as i32 / 2, ((q >> 20) % spread) as i32 - spread as i32 / 2);
            v.push(Rw { id: (c << 32) | i, x: cx + ox, y: cy + oy });
        }
    }
    v
}

type Shape = BTreeMap<RegionId, (Vec<(SectionKey, u32)>, Vec<u64>)>;

/// Every region by id: its sections with their linger counters, and its entities' ids (as sets:
/// the two split strategies may order them differently).
fn shape<M, G>(w: &Regions<Rw, M, G>) -> Shape {
    let mut m = BTreeMap::new();
    for &s in &w.by_id {
        let r = &w.slots[s as usize];
        let mut secs: Vec<_> = (0..r.sec.len()).map(|l| (r.sec.keys[l], r.sec.idle[l])).collect();
        secs.sort_unstable();
        let mut ids: Vec<u64> = r.entities.iter().map(|e| e.id).collect();
        ids.sort_unstable();
        m.insert(RegionId(w.canon[s as usize]), (secs, ids));
    }
    m
}

fn sorted_crossings<M, G>(w: &Regions<Rw, M, G>) -> Vec<(u64, RegionId, RegionId)> {
    let mut v: Vec<_> = w.crossings().iter().map(|c| (c.entity, c.from, c.to)).collect();
    v.sort_unstable();
    v
}

/// Law (incremental split = full re-search): on 150 random worlds (section sizes 4, 8 and 16,
/// merge radius 0 to 3, linger 0 to 2, walkers that drift, jump, die and are born, spawns from
/// the global phase), a world that splits incrementally and a world that re-searches every
/// region in full after every tick have, after every one of 30 ticks, the same regions (ids,
/// sections, linger counters, entity sets), the same counts and the same crossing log, and both
/// pass `audit` (which checks each region is connected and the merge radius holds between
/// them, i.e. the partition is the components of the live sections). Entity orders may
/// differ (the full re-search scrambles the movers' order), so the walkers are order-blind.
#[test]
fn incremental_splits_match_the_full_re_search_on_random_worlds() {
    let (mut splits, mut multi, mut open_moved, mut work_inc, mut work_full) = (0u64, 0u64, 0u64, 0u64, 0u64);
    for case in 0..150u64 {
        let s = [4u32, 8, 16][(case % 3) as usize];
        let r = ((case / 3) % 4) as u32;
        let linger = ((case / 12) % 3) as u32;
        let cfg = Config::new(s, r).with_linger(linger);
        let seed = mix64(case + 1);
        let mut inc: Regions<Rw, (), ()> = Regions::new(cfg, ());
        let mut full: Regions<Rw, (), ()> = Regions::new(cfg, ());
        full.full_split = true;
        inc.spawn_all(rw_start(seed));
        full.spawn_all(rw_start(seed));
        assert_eq!(shape(&inc), shape(&full), "case {case}: start");
        for t in 0..30u64 {
            let g = move |_: &mut (), ctx: &mut GlobalCtx<'_, Rw, ()>| {
                let z = mix64(seed ^ (t << 8) ^ 0x5EED);
                if z % 3 == 0 {
                    ctx.spawn.spawn(Rw { id: z, x: ((z >> 8) % 160) as i32 - 40, y: ((z >> 24) % 160) as i32 - 40 });
                }
            };
            let si = inc.tick_with_global(1 + (t % 3) as usize, |c, _| rw_tick(c, seed), g);
            let sf = full.tick_with_global(1, |c, _| rw_tick(c, seed), g);
            inc.audit().unwrap_or_else(|e| panic!("case {case} tick {t} (incremental): {e}"));
            full.audit().unwrap_or_else(|e| panic!("case {case} tick {t} (full): {e}"));
            assert_eq!(shape(&inc), shape(&full), "case {case} (S={s} r={r} L={linger}) tick {t}");
            // The counts that do not depend on entity order. (Merges, regions created and
            // regions freed do: new sections are created in the order movers arrive, and the
            // two strategies leave entities in different orders, so one world can found a
            // region for a section that the other world's next section then merges away. The
            // structure they end with is the same, as `shape` shows.)
            let counts = |x: &TickStats| (x.splits, x.sections_created, x.sections_released, x.moved, x.spawned, x.entities);
            assert_eq!(counts(&si), counts(&sf), "case {case} tick {t}");
            assert_eq!(sorted_crossings(&inc), sorted_crossings(&full), "case {case} tick {t}");
            splits += si.splits as u64;
            multi += (si.splits >= 2) as u64;
            work_inc += si.split_work;
            work_full += sf.split_work;
        }
        open_moved += inc.open_moved;
    }
    eprintln!(
        "incremental vs full re-search: {splits} pieces split off, {multi} ticks with several, {open_moved} splits moved the unsearched piece; split work {work_inc} vs {work_full}"
    );
    assert!(splits > 1000, "the cases split: {splits}");
    assert!(multi > 100, "some ticks split off several pieces: {multi}");
    assert!(open_moved > 0, "some splits moved the piece the search left: {open_moved}");
}

/// A `kk` x `kk` block of sections from (0, 0), one entity in each (S = 16, r = 1), then
/// `tail`, spawned last.
fn block_with(kk: i32, tail: &[P], full: bool) -> Regions<P, (), ()> {
    let mut w = Regions::new(Config::new(16, 1), ());
    w.full_split = full;
    let mut v = Vec::new();
    for sy in 0..kk {
        for sx in 0..kk {
            v.push(P(sx * 16 + 8, sy * 16 + 8));
        }
    }
    v.extend_from_slice(tail);
    w.spawn_all(v);
    w
}

/// Law (a split's cost): a one-section piece breaking off a `kk` x `kk` region costs the same
/// work for kk = 4, 8, 16 and 32 (16 to 1,024 sections). Control: the full re-search, run on
/// the same worlds, grows with the region (about kk^2).
#[test]
fn a_split_costs_the_piece_that_breaks_off_not_the_region() {
    let (mut inc, mut full) = (Vec::new(), Vec::new());
    for kk in [4, 8, 16, 32] {
        for reference in [false, true] {
            // A bridge section at (kk, 0) and the piece at (kk + 1, 0) beyond it.
            let bridge = P(kk * 16 + 8, 8);
            let mut w = block_with(kk, &[bridge.clone(), P((kk + 1) * 16 + 8, 8)], reference);
            assert_eq!(w.region_count(), 1);
            let st = w.tick(1, |ctx, _| ctx.entities.retain(|p| *p != bridge));
            w.audit().unwrap();
            assert_eq!((st.splits, w.region_count()), (1, 2), "kk {kk}");
            assert_eq!(w.owner_of(Tile::new((kk + 1) * 16 + 8, 8)), Some(RegionId(SectionKey::new(kk + 1, 0))));
            assert_eq!(w.owner_of(Tile::new(8, 8)), Some(RegionId(SectionKey::new(0, 0))));
            if reference { full.push(st.split_work) } else { inc.push(st.split_work) }
        }
    }
    eprintln!("split work for kk = 4, 8, 16, 32: incremental {inc:?}, full re-search {full:?}");
    assert!(inc.iter().all(|&w| w == inc[0]), "the work does not depend on the region's size: {inc:?}");
    assert!(inc[0] < 60, "a handful of lookups: {inc:?}");
    assert!(full[3] > 30 * full[0], "[control] the full re-search grows with the region: {full:?}");
}

/// Law (a check that splits nothing): (a) a leaf section whose entity walks away and (b) the
/// review's straggler, stepping each tick between one and two sections away from a big region
/// with linger 0, cost the same per tick whatever the region's size. Control: the full
/// re-search grows with it.
#[test]
fn a_release_that_splits_nothing_costs_its_neighbourhood_not_the_region() {
    let (mut leaf, mut stray, mut leaf_full, mut stray_full) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    for kk in [4, 8, 16, 32] {
        for reference in [false, true] {
            let away = P(kk * 16 + 8, 8);
            let mut w = block_with(kk, std::slice::from_ref(&away), reference);
            let st = w.tick(1, |ctx, _| {
                for p in ctx.entities.iter_mut() {
                    if *p == away {
                        *p = P(100_000, 100_000);
                    }
                }
            });
            w.audit().unwrap();
            assert_eq!((st.splits, st.sections_released, w.region_count()), (0, 1, 2));
            if reference { leaf_full.push(st.split_work) } else { leaf.push(st.split_work) }

            // The straggler starts two sections out (its own region) and steps in and out.
            let (near, far) = (kk * 16 + 8, (kk + 1) * 16 + 8);
            let mut w = block_with(kk, &[P(far, 8)], reference);
            let mut most = 0;
            for t in 0..20 {
                let st = w.tick(1, |ctx, _| {
                    for p in ctx.entities.iter_mut() {
                        if p.1 == 8 && (p.0 == near || p.0 == far) {
                            p.0 = if t % 2 == 0 { near } else { far };
                        }
                    }
                });
                w.audit().unwrap();
                assert_eq!(st.splits, 0);
                assert_eq!(w.region_count(), if t % 2 == 0 { 1 } else { 2 }, "kk {kk} tick {t}");
                most = most.max(st.split_work);
            }
            if reference { stray_full.push(most) } else { stray.push(most) }
        }
    }
    eprintln!("leaf: {leaf:?} (full {leaf_full:?}); straggler, most per tick: {stray:?} (full {stray_full:?})");
    assert!(leaf.iter().all(|&w| w == leaf[0]) && leaf[0] < 40, "{leaf:?}");
    assert!(stray.iter().all(|&w| w == stray[0]) && stray[0] < 40, "{stray:?}");
    assert!(leaf_full[3] > 30 * leaf_full[0] && stray_full[3] > 30 * stray_full[0], "[control] {leaf_full:?} {stray_full:?}");
}

/// A star: a centre section (5, 5) with four diagonal arms of two sections each, which do not
/// touch each other, holding `per_arm` entities (arms in seed order: (4,4), (4,6), (6,4), (6,6)).
fn star(per_arm: [i32; 4], full: bool) -> Regions<P, (), ()> {
    let mut w = Regions::new(Config::new(16, 1), ());
    w.full_split = full;
    let arms = [[(4, 4), (3, 3)], [(4, 6), (3, 7)], [(6, 4), (7, 3)], [(6, 6), (7, 7)]];
    let mut v = vec![P(5 * 16 + 8, 5 * 16 + 8)];
    for (a, secs) in arms.iter().enumerate() {
        for i in 0..per_arm[a] {
            let (sx, sy) = secs[(i % 2) as usize];
            v.push(P(sx * 16 + 1 + i, sy * 16 + 1 + i));
        }
    }
    w.spawn_all(v);
    w
}

/// Law (a split into many pieces): removing the centre of the star gives four regions, each
/// named by its smallest section, each keeping its entities in their old order; the arm with
/// the most entities keeps the slot, whether the search ran it to its end or not; and the
/// result equals the full re-search's.
#[test]
fn a_star_falls_into_its_arms_and_the_heaviest_keeps_the_slot() {
    for (per_arm, heaviest) in [([2, 4, 3, 5], 3usize), ([5, 4, 3, 2], 0)] {
        let mut w = star(per_arm, false);
        let mut reference = star(per_arm, true);
        assert_eq!(w.region_count(), 1);
        let arm_tile = |a: usize| [Tile::new(65, 65), Tile::new(65, 97), Tile::new(97, 65), Tile::new(97, 97)][a];
        let slot_before = slot_of(&w, arm_tile(heaviest));
        let mut before: Vec<Vec<P>> = vec![Vec::new(); 4];
        w.visit_regions(|v| {
            for p in v.entities {
                let k = SectionKey::new(p.0 >> 4, p.1 >> 4);
                if let Some(a) = [(4, 4), (4, 6), (6, 4), (6, 6), (3, 3), (3, 7), (7, 3), (7, 7)]
                    .iter()
                    .position(|&(x, y)| SectionKey::new(x, y) == k)
                {
                    before[a % 4].push(p.clone());
                }
            }
        });
        let centre = P(5 * 16 + 8, 5 * 16 + 8);
        let st = w.tick(1, |ctx, _| ctx.entities.retain(|p| *p != centre));
        reference.tick(1, |ctx, _| ctx.entities.retain(|p| *p != centre));
        w.audit().unwrap();
        assert_eq!((st.splits, w.region_count()), (3, 4));
        assert_eq!(w.open_moved, (heaviest == 0) as u64, "the unsearched arm moved only when it was not the heaviest");
        assert_eq!(slot_of(&w, arm_tile(heaviest)), slot_before, "the heaviest arm keeps the slot");
        let ids = [(3, 3), (3, 7), (6, 4), (6, 6)];
        for a in 0..4 {
            assert_eq!(w.owner_of(arm_tile(a)), Some(RegionId(SectionKey::new(ids[a].0, ids[a].1))));
            let mut got = Vec::new();
            w.visit_regions(|v| {
                if v.id == RegionId(SectionKey::new(ids[a].0, ids[a].1)) {
                    got = v.entities.to_vec();
                }
            });
            assert_eq!(got, before[a], "arm {a} keeps its entities in order");
        }
        let keys = |w: &Regions<P, (), ()>| {
            let mut v = Vec::new();
            w.visit_regions(|r| {
                let mut s = r.sections.to_vec();
                s.sort_unstable();
                let mut e: Vec<u64> = r.entities.iter().map(|p| p.id()).collect();
                e.sort_unstable();
                v.push((r.id, s, e));
            });
            v
        };
        assert_eq!(keys(&w), keys(&reference));
    }
}

// ---------------------------------------------------------------------------------------------
// Bookkeeping cost
// ---------------------------------------------------------------------------------------------

/// Law (single spawns): with 50 and with 800 regions, a spawn into a live section walks no
/// region list at all; one that adds a section to a region without lowering its id, or founds
/// the region with the largest id, costs the same small amount; one that founds the region with
/// the smallest id shifts the id list once (linear, no sort).
#[test]
fn a_single_spawn_does_not_walk_every_region() {
    let mut rows = Vec::new();
    for n in [50i32, 800] {
        let mut w: Regions<P, (), ()> = Regions::new(Config::new(16, 1), ());
        // n one-section regions, three sections apart, ids ascending along x.
        w.spawn_all((0..n).map(|i| P(i * 48 + 8, 8)));
        assert_eq!(w.region_count(), n as usize);
        let cost = |w: &mut Regions<P, (), ()>, p: P| {
            let before = w.walked;
            w.spawn(p);
            w.audit().unwrap();
            w.walked - before
        };
        let mid = n / 2 * 48;
        let live = cost(&mut w, P(mid + 9, 9));
        let grow = cost(&mut w, P(mid + 24, 8));
        let last = cost(&mut w, P(n * 48 + 200, 8));
        let first = cost(&mut w, P(-1000, 8));
        assert_eq!(w.region_count(), n as usize + 2);
        assert!(first <= n as u64 + 4, "founding the smallest id is one shift of the list: {first}");
        rows.push((live, grow, last));
    }
    eprintln!("walked per spawn (live section, grown region, new last region) for 50 and 800 regions: {rows:?}");
    assert_eq!(rows[0].0, 0, "a spawn into a live section walks nothing");
    assert_eq!(rows[0], rows[1], "the cost does not depend on the number of regions");
}

/// Law (dead slots cost nothing per tick): after 2,000 regions shrink to 3, the serial
/// bookkeeping of a tick visits 3 regions per pass, not the 2,000 slots kept for reuse.
#[test]
fn per_tick_bookkeeping_follows_the_live_regions_not_every_slot_made() {
    let mut w: Regions<P, (), ()> = Regions::new(Config::new(16, 1), ());
    w.spawn_all((0..2000).map(|i| P(i * 48 + 8, 8)));
    w.tick(2, |ctx, _| ctx.entities.retain(|p| p.0 < 3 * 48));
    w.audit().unwrap();
    assert_eq!((w.region_count(), w.slots.len()), (3, 2000));
    let before = w.walked;
    for _ in 0..10 {
        w.tick(2, |_, _| {});
    }
    let per_tick = (w.walked - before) / 10;
    assert!(per_tick <= 6, "region phase and release step visit the 3 live regions: {per_tick}");
}
