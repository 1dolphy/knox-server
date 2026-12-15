//! Which vehicles can lie between a zombie and a player (wall 0b).
//!
//! Stock 42.22.2 `IsoZombie.isVehicleBetween(px, py, pz)` (read with `javap -c`), called from
//! `spottedNew` once per (player, visible zombie) pair per tick, walks every vehicle in the cell
//! (`IsoCell.vehicles`) and asks `BaseVehicle.getIntersectPoint(start, end, out)` for each.
//! `getIntersectPoint` moves the segment into the vehicle's local frame and tests it against a
//! box of half-sides `0.5 * extents + centerOfMassOffset` (the script's values). Every point of
//! that box is within [`vehicle_reach`] of the vehicle's origin, so a vehicle whose origin is
//! farther than that from the segment cannot be hit, and [`segment_bounds`] (the segment's
//! bounding box grown by the largest reach) holds every vehicle that can.
#![forbid(unsafe_code)]

use crate::los::Bounds;

/// Distance from a vehicle's origin to the farthest corner of the box `getIntersectPoint` tests,
/// from the script's `extents` and `centerOfMassOffset`.
pub fn vehicle_reach(extents: [f32; 3], com: [f32; 3]) -> f32 {
    let mut sq = 0.0f32;
    for k in 0..3 {
        let h = 0.5 * extents[k].abs() + com[k].abs();
        sq += h * h;
    }
    sq.sqrt()
}

/// The box holding the origin of every vehicle within `reach` of the segment `a`-`b`.
pub fn segment_bounds(a: (f32, f32), b: (f32, f32), reach: f32) -> Bounds {
    Bounds {
        min_x: a.0.min(b.0) - reach,
        max_x: a.0.max(b.0) + reach,
        min_y: a.1.min(b.1) - reach,
        max_y: a.1.max(b.1) + reach,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Test oracle: does the segment `p0`-`p1` touch the rectangle of half-sides `h` centred at `c`,
    /// rotated by `angle`? (Slab test in the rectangle's frame.)
    fn hits(p0: (f32, f32), p1: (f32, f32), c: (f32, f32), h: (f32, f32), angle: f32) -> bool {
        let (s, co) = angle.sin_cos();
        let local = |p: (f32, f32)| {
            let (dx, dy) = (p.0 - c.0, p.1 - c.1);
            (dx * co + dy * s, -dx * s + dy * co)
        };
        let (a, b) = (local(p0), local(p1));
        let (mut t0, mut t1) = (0.0f32, 1.0f32);
        for (pa, pb, hh) in [(a.0, b.0, h.0), (a.1, b.1, h.1)] {
            let d = pb - pa;
            if d.abs() < 1e-9 {
                if pa.abs() > hh {
                    return false;
                }
                continue;
            }
            let (mut u, mut v) = ((-hh - pa) / d, (hh - pa) / d);
            if u > v {
                core::mem::swap(&mut u, &mut v);
            }
            t0 = t0.max(u);
            t1 = t1.min(v);
            if t0 > t1 {
                return false;
            }
        }
        true
    }

    fn contains(b: &Bounds, p: (f32, f32)) -> bool {
        b.min_x <= p.0 && p.0 <= b.max_x && b.min_y <= p.1 && p.1 <= b.max_y
    }

    #[test]
    fn every_vehicle_the_segment_hits_is_inside_the_bounds_and_half_the_reach_misses_some() {
        let mut state = 0x2545_F491_4F6C_DD1Du64;
        let mut f = |lo: f32, hi: f32| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            lo + (state % 1_000_000) as f32 / 1_000_000.0 * (hi - lo)
        };
        let (mut hit_cases, mut missed_with_half) = (0, 0);
        for _ in 0..20_000 {
            // Vanilla-like scripts: a few tiles long, centre of mass a little off the origin.
            let ext = [f(1.0, 3.5), f(0.5, 2.0), f(2.0, 9.0)];
            let com = [f(-0.5, 0.5), f(-0.5, 0.5), f(-1.0, 1.0)];
            let reach = vehicle_reach(ext, com);
            // The tested rectangle (world x/y), worst case: the larger half-sides, any rotation.
            let h = (0.5 * ext[0] + com[0].abs(), 0.5 * ext[2] + com[2].abs());
            let c = (f(0.0, 60.0), f(0.0, 60.0));
            let angle = f(0.0, core::f32::consts::TAU);
            let p0 = (f(0.0, 60.0), f(0.0, 60.0));
            let p1 = (p0.0 + f(-30.0, 30.0), p0.1 + f(-30.0, 30.0));
            if hits(p0, p1, c, h, angle) {
                hit_cases += 1;
                assert!(contains(&segment_bounds(p0, p1, reach), c), "c={c:?} p0={p0:?} p1={p1:?} h={h:?}");
                if !contains(&segment_bounds(p0, p1, 0.5 * reach), c) {
                    missed_with_half += 1;
                }
            }
        }
        assert!(hit_cases > 500, "{hit_cases} intersecting cases sampled");
        // Control: a bound half as wide loses vehicles the segment does hit.
        assert!(missed_with_half > 10, "{missed_with_half}");
        assert_eq!(vehicle_reach([2.0, 0.0, 0.0], [0.0; 3]), 1.0);
        assert_eq!(vehicle_reach([0.0; 3], [0.0, 0.0, -2.0]), 2.0);
    }
}
