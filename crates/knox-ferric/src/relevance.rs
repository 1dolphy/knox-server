//! Which zombie updates a connection is sent (wall 0e).
//!
//! Stock 42.22.2 `NetworkZombiePacker.getZombieData(connection, packet)` (read with `javap -c`),
//! called once per connection from `postupdate`, walks `zombiesProcessing` (every zombie whose
//! owner reported it this tick) and queues each one that another connection owns, that has an
//! online ID, and for which `UdpConnection.RelevantTo(x, y, (relevantRange - 2) * 10)` is true
//! ([`relevant_to`]). `RelevantTo` looks only at the connection's four `connectArea` boxes and
//! four `releventPos` points, so every zombie it accepts lies inside [`relevance_bounds`], and
//! the loop can be handed only those zombies, in the same order, to make the same choices.
#![forbid(unsafe_code)]

use crate::los::Bounds;

/// Slots per connection (`connectArea` and `releventPos` both have 4).
pub const SLOTS: usize = 4;

/// Extra tiles around every box, for the `float` rounding of `|rx - x|` and for zombies moving
/// between the snapshot and the stock check.
pub const POS_SLACK: f32 = 2.0;

/// One connection's inputs to `RelevantTo`: `connectArea[i]` as (x, y, z) and `releventPos[i]` as
/// (x, y), `None` where the slot is null.
#[derive(Clone, Copy, Default)]
pub struct Relevance {
    pub connect: [Option<(f32, f32, f32)>; SLOTS],
    pub pos: [Option<(f32, f32)>; SLOTS],
}

/// `PZMath.fastfloor`: `int i = (int) f; return f < i ? i - 1 : i;`.
pub fn fastfloor(f: f32) -> i32 {
    let i = f as i32;
    if f < i as f32 { i.wrapping_sub(1) } else { i }
}

/// The range `getZombieData` passes: `(relevantRange - 2) * 10`, in `int`, then `float`.
pub fn zombie_range(relevant_range: i8) -> f32 {
    (i32::from(relevant_range) - 2).wrapping_mul(10) as f32
}

/// A `connectArea` slot's half-open tile box `[x0, x1) x [y0, y1)`, as `RelevantTo` computes it.
fn connect_box((cx, cy, cz): (f32, f32, f32)) -> (i32, i32, i32, i32) {
    let z = cz as i32;
    let half = (z / 2) as f32;
    let x0 = fastfloor(cx - half).wrapping_mul(8);
    let y0 = fastfloor(cy - half).wrapping_mul(8);
    let span = z.wrapping_mul(8);
    (x0, x0.wrapping_add(span), y0, y0.wrapping_add(span))
}

/// `UdpConnection.RelevantTo(x, y, range)`, as the tests' oracle (the hook's verify mode asks the
/// stock method itself).
#[cfg(test)]
pub fn relevant_to(r: &Relevance, x: f32, y: f32, range: f32) -> bool {
    for i in 0..SLOTS {
        if let Some(c) = r.connect[i] {
            let (x0, x1, y0, y1) = connect_box(c);
            if x >= x0 as f32 && x < x1 as f32 && y >= y0 as f32 && y < y1 as f32 {
                return true;
            }
        }
        if let Some((rx, ry)) = r.pos[i]
            && (rx - x).abs() <= range
            && (ry - y).abs() <= range
        {
            return true;
        }
    }
    false
}

/// Boxes holding every point `relevant_to(r, ., ., range)` accepts. Returns how many of `out` are
/// filled (at most `2 * SLOTS`).
pub fn relevance_bounds(r: &Relevance, range: f32, out: &mut [Bounds; 2 * SLOTS]) -> usize {
    let mut n = 0;
    for i in 0..SLOTS {
        if let Some(c) = r.connect[i] {
            let (x0, x1, y0, y1) = connect_box(c);
            if x0 < x1 && y0 < y1 {
                let s = POS_SLACK;
                out[n] = Bounds { min_x: x0 as f32 - s, max_x: x1 as f32 + s, min_y: y0 as f32 - s, max_y: y1 as f32 + s };
                n += 1;
            }
        }
        if let Some((rx, ry)) = r.pos[i] {
            if range >= 0.0 || range.is_nan() {
                // NaN range: `RelevantTo` accepts nothing (NaN comparisons fail); a NaN box is
                // treated as "everything" by the grid, which is still a superset.
                let h = range + POS_SLACK;
                out[n] = Bounds { min_x: rx - h, max_x: rx + h, min_y: ry - h, max_y: ry + h };
                n += 1;
            }
        }
    }
    n
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
        fn f(&mut self, lo: f32, hi: f32) -> f32 {
            lo + (self.next() % 1_000_000) as f32 / 1_000_000.0 * (hi - lo)
        }
    }

    fn inside(b: &[Bounds], x: f32, y: f32) -> bool {
        b.iter().any(|b| b.min_x <= x && x <= b.max_x && b.min_y <= y && y <= b.max_y)
    }

    #[test]
    fn fastfloor_and_the_range_match_the_stock_arithmetic() {
        assert_eq!(fastfloor(2.5), 2);
        assert_eq!(fastfloor(-2.5), -3);
        assert_eq!(fastfloor(-3.0), -3);
        assert_eq!(fastfloor(f32::NAN), 0);
        assert_eq!(zombie_range(7), 50.0);
        assert_eq!(zombie_range(1), -10.0);
        // A connect area of size 13 centred on chunk 100: chunks 94..107, tiles 752..856.
        assert_eq!(connect_box((100.0, 100.0, 13.0)), (752, 856, 752, 856));
    }

    #[test]
    fn every_relevant_zombie_is_inside_the_bounds_and_smaller_bounds_miss_some() {
        let mut r = Rng(0x2545_F491_4F6C_DD1D);
        let (mut relevant, mut missed_by_smaller) = (0u32, 0u32);
        for _ in 0..3_000 {
            let mut c = Relevance::default();
            for i in 0..SLOTS {
                if r.next() % 2 == 0 {
                    c.connect[i] = Some((r.f(200.0, 260.0), r.f(200.0, 260.0), [11.0, 13.0, 7.0][(r.next() % 3) as usize]));
                }
                if r.next() % 2 == 0 {
                    c.pos[i] = Some((r.f(1600.0, 2100.0), r.f(1600.0, 2100.0)));
                }
            }
            let range = zombie_range([7, 5, 4, 2][(r.next() % 4) as usize]);
            let mut boxes = [Bounds { min_x: 0.0, max_x: 0.0, min_y: 0.0, max_y: 0.0 }; 2 * SLOTS];
            let n = relevance_bounds(&c, range, &mut boxes);
            let shrunk: Vec<Bounds> = boxes[..n]
                .iter()
                .map(|b| Bounds { min_x: b.min_x + 3.0, max_x: b.max_x - 3.0, min_y: b.min_y + 3.0, max_y: b.max_y - 3.0 })
                .collect();
            for _ in 0..200 {
                let (x, y) = (r.f(1550.0, 2150.0), r.f(1550.0, 2150.0));
                if relevant_to(&c, x, y, range) {
                    relevant += 1;
                    assert!(inside(&boxes[..n], x, y), "({x}, {y}) relevant but outside the bounds");
                    if !inside(&shrunk, x, y) {
                        missed_by_smaller += 1;
                    }
                }
            }
        }
        assert!(relevant > 20_000, "{relevant}");
        // Control: boxes 3 tiles smaller on each side lose zombies `RelevantTo` accepts.
        assert!(missed_by_smaller > 500, "{missed_by_smaller}");
    }
}
