//! Law (tile to section mapping), checked against sections worked out by hand, around the
//! origin and at the edges of the `i32` plane.
//!
//! The other laws compute tile to section with the crate's own `section_of` (the partition
//! oracle, the crossing checker) or `owner_of` (the routing expectation), and no entity they
//! tick stands at a negative coordinate, so a `section_of` regressed to truncating division
//! (`/`, which merges sections -1 and 0 and shifts every negative boundary) passes all of them.
//! This law names every expected section from a table written out by hand, ticks entities
//! across the origin and into the corners of the plane, and checks the engine's own answers
//! (region contents and ids, `owner_of`, `owns_tile` inside the tick, the crossing log, tile
//! and area routing). Its control plants exactly that regression through the test seam
//! `Config::truncating` and requires the law to fail.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Mutex;

use crate::{Config, Entity, GlobalCtx, RegionId, Regions, SectionKey, Target, Tile};

/// Sections of 16 tiles, worked out by hand: (first tile, last tile, section), for x and y
/// alike. Each row is floor(v / 16) over a run of 16 tiles; `i32::MIN = -2^31` lies in section
/// `-2^27 = -134_217_728` and `i32::MAX = 2^31 - 1` in `2^27 - 1 = 134_217_727`.
const S16: &[(i32, i32, i32)] = &[
    (i32::MIN, i32::MIN + 15, -134_217_728),
    (i32::MIN + 16, i32::MIN + 31, -134_217_727),
    (i32::MIN + 32, i32::MIN + 47, -134_217_726),
    (i32::MIN + 48, i32::MIN + 63, -134_217_725),
    (-64, -49, -4),
    (-48, -33, -3),
    (-32, -17, -2),
    (-16, -1, -1),
    (0, 15, 0),
    (16, 31, 1),
    (32, 47, 2),
    (48, 63, 3),
    (3968, 3983, 248),
    (3984, 3999, 249),
    (4000, 4015, 250),
    (4016, 4031, 251),
    (i32::MAX - 63, i32::MAX - 48, 134_217_724),
    (i32::MAX - 47, i32::MAX - 32, 134_217_725),
    (i32::MAX - 31, i32::MAX - 16, 134_217_726),
    (i32::MAX - 15, i32::MAX, 134_217_727),
];

fn hand16(v: i32) -> i32 {
    S16.iter()
        .find(|&&(a, b, _)| a <= v && v <= b)
        .map(|&(_, _, s)| s)
        .unwrap_or_else(|| panic!("tile coordinate {v} is not in the hand-computed table"))
}

/// Sections of one tile are the tiles themselves.
fn hand1(v: i32) -> i32 {
    v
}

fn hand_key(hand: fn(i32) -> i32, t: Tile) -> SectionKey {
    SectionKey::new(hand(t.x), hand(t.y))
}

/// Where entity `id` stands after `step` steps, clamped to the plane (the walkers into the
/// corners stop on them).
fn path(id: u64, step: u32) -> Tile {
    const MIN: i64 = i32::MIN as i64;
    const MAX: i64 = i32::MAX as i64;
    let k = step as i64;
    let (x, y) = match id {
        1 => (-40 + k, 4000),                                         // along x through the origin
        2 => (4000, -40 + k),                                         // along y through the origin
        3 => (-40 + k, -40 + k),                                      // diagonally through it
        4 => (MIN + 40 - k, MIN + 40 - k),                            // into the (MIN, MIN) corner
        5 => (MAX - 40 + k, MAX - 40 + k),                            // into (MAX, MAX)
        6 => (MIN + 40 - k, MAX - 40 + k),                            // into (MIN, MAX)
        7 => (MAX - 40 + k, MIN + 40 - k),                            // into (MAX, MIN)
        8 => (-40 + k, MIN),                                          // along the bottom edge
        9 => (MAX, -40 + k),                                          // along the right edge
        10 => (MAX, 4000),                                            // standing on the edge
        11 => (MAX - 3 + [0, 1, 2, 1][(step % 4) as usize], 4000),    // up to it and back
        _ => unreachable!(),
    };
    Tile::new(x.clamp(MIN, MAX) as i32, y.clamp(MIN, MAX) as i32)
}

const IDS: [u64; 11] = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11];
const TICKS: u32 = 80;

#[derive(Clone, Debug)]
struct Pin {
    id: u64,
    step: u32,
}

impl Entity for Pin {
    fn tile(&self) -> Tile {
        path(self.id, self.step)
    }
    fn id(&self) -> u64 {
        self.id
    }
}

/// The regions by hand: the connected components of the hand-computed sections (all pairs,
/// Chebyshev distance at most `r`).
fn hand_regions(keys: &[SectionKey], r: u64) -> Vec<BTreeSet<SectionKey>> {
    let live: Vec<SectionKey> = keys.iter().copied().collect::<BTreeSet<_>>().into_iter().collect();
    let mut parent: Vec<usize> = (0..live.len()).collect();
    fn find(p: &mut [usize], mut x: usize) -> usize {
        while p[x] != x {
            x = p[x];
        }
        x
    }
    for i in 0..live.len() {
        for j in i + 1..live.len() {
            if live[i].chebyshev(live[j]) <= r {
                let (a, b) = (find(&mut parent, i), find(&mut parent, j));
                parent[a.max(b)] = a.min(b);
            }
        }
    }
    let mut groups: BTreeMap<usize, BTreeSet<SectionKey>> = BTreeMap::new();
    for (i, key) in live.iter().enumerate() {
        let root = find(&mut parent, i);
        groups.entry(root).or_default().insert(*key);
    }
    groups.into_values().collect()
}

fn comp_of(regions: &[BTreeSet<SectionKey>], k: SectionKey) -> Option<&BTreeSet<SectionKey>> {
    regions.iter().find(|c| c.contains(&k))
}

fn id_of(c: &BTreeSet<SectionKey>) -> RegionId {
    RegionId(*c.first().expect("a region has a section"))
}

fn probes(p: Tile) -> [Tile; 5] {
    [
        p,
        Tile::new(p.x.saturating_sub(1), p.y),
        Tile::new(p.x.saturating_add(1), p.y),
        Tile::new(p.x, p.y.saturating_sub(1)),
        Tile::new(p.x, p.y.saturating_add(1)),
    ]
}

fn clamp(v: i64) -> i32 {
    v.clamp(i32::MIN as i64, i32::MAX as i64) as i32
}

/// The law, as a checker: the first disagreement between the engine and the hand-computed
/// sections, if any.
fn mapping_law(cfg: Config, hand: fn(i32) -> i32) -> Result<(), String> {
    let r = cfg.merge_radius as u64;
    let mut w: Regions<Pin, u64, ()> = Regions::new(cfg, ());
    w.spawn_all(IDS.iter().map(|&id| Pin { id, step: 0 }));
    let mut mid = 0u64;
    for t in 0..TICKS {
        let at = |s: u32| -> Vec<(u64, Tile)> { IDS.iter().map(|&id| (id, path(id, s))).collect() };
        let (now, next) = (at(t), at(t + 1));
        let keys_now: Vec<SectionKey> = now.iter().map(|&(_, p)| hand_key(hand, p)).collect();
        let before = hand_regions(&keys_now, r);

        // Probes routed at the start of the tick: a tile message to every entity's tile and its
        // four neighbours, and an area message of radius 20 around it.
        let mut want_tile: BTreeMap<u64, Option<RegionId>> = BTreeMap::new();
        let mut want_area: BTreeMap<u64, Vec<RegionId>> = BTreeMap::new();
        for &(_, p) in &now {
            for q in probes(p) {
                mid += 1;
                w.post(Target::Tile(q), mid);
                want_tile.insert(mid, comp_of(&before, hand_key(hand, q)).map(id_of));
            }
            mid += 1;
            w.post(Target::Area { center: p, radius: 20 }, mid);
            let lo = hand_key(hand, Tile::new(clamp(p.x as i64 - 20), clamp(p.y as i64 - 20)));
            let hi = hand_key(hand, Tile::new(clamp(p.x as i64 + 20), clamp(p.y as i64 + 20)));
            let mut rec: Vec<RegionId> = before
                .iter()
                .filter(|c| c.iter().any(|k| lo.x <= k.x && k.x <= hi.x && lo.y <= k.y && k.y <= hi.y))
                .map(id_of)
                .collect();
            rec.sort_unstable();
            want_area.insert(mid, rec);
        }

        let fails: Mutex<Vec<String>> = Mutex::new(Vec::new());
        let delivered: Mutex<BTreeMap<u64, Vec<RegionId>>> = Mutex::new(BTreeMap::new());
        let mut to_global: BTreeSet<u64> = BTreeSet::new();
        w.tick_with_global(
            2,
            |ctx, _| {
                let id = ctx.region.id();
                let secs: BTreeSet<SectionKey> = ctx.region.sections().iter().copied().collect();
                let mut f = fails.lock().unwrap();
                for e in ctx.entities.iter() {
                    let p = e.tile();
                    match comp_of(&before, hand_key(hand, p)) {
                        Some(c) if *c == secs && id_of(c) == id => {}
                        c => f.push(format!(
                            "tick {t}: entity {} on {p:?} is ticked by {id:?} with sections {secs:?}; by hand {c:?}",
                            e.id
                        )),
                    }
                    for q in probes(p) {
                        if ctx.region.owns_tile(q) != secs.contains(&hand_key(hand, q)) {
                            f.push(format!("tick {t}: {id:?} says it owns {q:?}: {}", ctx.region.owns_tile(q)));
                        }
                    }
                }
                drop(f);
                let mut d = delivered.lock().unwrap();
                for env in ctx.inbox {
                    d.entry(env.msg).or_default().push(id);
                }
                drop(d);
                for e in ctx.entities.iter_mut() {
                    e.step += 1;
                }
            },
            |_, g: &mut GlobalCtx<'_, Pin, u64>| to_global.extend(g.inbox.iter().map(|e| e.msg)),
        );
        if let Some(e) = fails.into_inner().unwrap().into_iter().next() {
            return Err(e);
        }
        let mut delivered = delivered.into_inner().unwrap();
        for (m, want) in &want_tile {
            let got = delivered.remove(m).unwrap_or_default();
            let ok = match want {
                Some(rid) => got == [*rid] && !to_global.contains(m),
                None => got.is_empty() && to_global.contains(m),
            };
            if !ok {
                return Err(format!("tick {t}: tile probe {m} went to {got:?} (global: {}); by hand {want:?}", to_global.contains(m)));
            }
        }
        for (m, want) in &want_area {
            let mut got = delivered.remove(m).unwrap_or_default();
            got.sort_unstable();
            let ok = if want.is_empty() { got.is_empty() && to_global.contains(m) } else { got == *want };
            if !ok {
                return Err(format!("tick {t}: area probe {m} went to {got:?}; by hand {want:?}"));
            }
        }

        // After the tick: the regions, every entity's owner, the probes' owners and the log.
        let keys_next: Vec<SectionKey> = next.iter().map(|&(_, p)| hand_key(hand, p)).collect();
        let after = hand_regions(&keys_next, r);
        let mut got: Vec<BTreeSet<SectionKey>> = Vec::new();
        let mut ids: Vec<RegionId> = Vec::new();
        w.visit_regions(|v| {
            got.push(v.sections.iter().copied().collect());
            ids.push(v.id);
        });
        let mut want_sets = after.clone();
        want_sets.sort();
        let mut got_sorted = got.clone();
        got_sorted.sort();
        if got_sorted != want_sets {
            return Err(format!("after tick {t}: regions {got:?}; by hand {after:?}"));
        }
        let mut want_ids: Vec<RegionId> = after.iter().map(id_of).collect();
        want_ids.sort_unstable();
        if ids != want_ids {
            return Err(format!("after tick {t}: region ids {ids:?}; by hand {want_ids:?}"));
        }
        for &(id, p) in &next {
            for q in probes(p) {
                let want = comp_of(&after, hand_key(hand, q)).map(id_of);
                if w.owner_of(q) != want {
                    return Err(format!("after tick {t}: owner_of({q:?}) (entity {id}) is {:?}; by hand {want:?}", w.owner_of(q)));
                }
            }
        }
        let mut log: Vec<(u64, RegionId, RegionId)> = w.crossings().iter().map(|c| (c.entity, c.from, c.to)).collect();
        log.sort_unstable();
        let mut want_log = Vec::new();
        for (i, &(id, p)) in next.iter().enumerate() {
            let from = comp_of(&before, keys_now[i]).expect("the entity's section was live");
            let k = hand_key(hand, p);
            if !from.contains(&k) {
                want_log.push((id, id_of(from), id_of(comp_of(&after, k).expect("the entity's section is live"))));
            }
        }
        if log != want_log {
            return Err(format!("tick {t}: crossing log {log:?}; by hand {want_log:?}"));
        }
        w.audit().map_err(|e| format!("after tick {t}: {e}"))?;
    }
    Ok(())
}

#[test]
fn law_section_mapping_matches_hand_computed_sections_at_the_origin_and_the_i32_edges() {
    // The function itself, at both ends of every hand-written run.
    let cfg = Config::new(16, 1);
    for &(a, b, s) in S16 {
        for v in [a, a + 1, b - 1, b] {
            assert_eq!(cfg.section_of(Tile::new(v, b)), SectionKey::new(s, s), "tile {v}");
        }
    }
    // The engine, ticking entities across the origin and into the corners.
    mapping_law(Config::new(16, 1), hand16).unwrap();
    mapping_law(Config::new(1, 1), hand1).unwrap();
    // Control: the engine mapping by truncating division must fail the law.
    let mut bad = Config::new(16, 1);
    bad.truncating = true;
    assert_eq!(bad.section_of(Tile::new(-1, 0)), SectionKey::new(0, 0), "the seam plants the regression");
    let err = mapping_law(bad, hand16).expect_err("[control] a truncating mapping must fail the law");
    eprintln!("mapping law, control (truncating division): {err}");
}
