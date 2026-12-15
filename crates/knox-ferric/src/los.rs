//! A spatial index over `IsoCell.objectList`, so `IsoPlayer.updateLOS` only walks the objects that
//! can be inside the player's server-side line-of-sight window.
//!
//! Stock 42.22.2 `IsoPlayer.updateLOS` (read with `javap -c`) walks every moving object in the
//! cell for every player, every tick: `O(players x objects)`. On a dedicated server the only
//! outcome of that walk for an object whose square lies outside the player's `ServerLOS` window
//! is a per-player render alpha (`setTargetAlpha`, `setAlphaAndTarget`). `ServerLOS.isCouldSee`
//! returns `false` for every square outside `[px - 48, px + 48) x [py - 48, py + 48)` (`px`, `py`
//! are the ints the LOS thread stored when it last ran), so everything that drives game state
//! (spotting, `TestZombieSpotPlayer`, the visible-zombie stats) only ever happens for objects
//! inside that window.
//!
//! [`LosGrid`] holds one snapshot of the object positions, bucketed into square cells and sorted,
//! and answers "which objects lie in this union of boxes" in time proportional to the answer.
//! The answer keeps the snapshot's order, which is the stock set's iteration order, so the loop
//! sees the objects it keeps in the order it would have seen them.
//!
//! [`window_bounds`] turns the player's position and the LOS thread's stored window centre into
//! the boxes to query, with a margin for objects that move between the snapshot and the loop.
#![forbid(unsafe_code)]

/// Half the side of the `ServerLOS` window: `isCouldSee` tests `x - (px - 48)` against `0..96`.
pub const LOS_WINDOW_HALF: i32 = 48;
/// Default box half-side before the margin: covers every square of the 96 x 96 window around
/// either centre (see [`window_bounds`]).
pub const DEFAULT_HALF: f32 = (LOS_WINDOW_HALF + 1) as f32;

/// A closed axis-aligned box in tile coordinates: `min <= x <= max`, `min <= y <= max`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Bounds {
    pub min_x: f32,
    pub max_x: f32,
    pub min_y: f32,
    pub max_y: f32,
}

impl Bounds {
    /// The square of half-side `half` around `(x, y)`.
    pub fn around(x: f32, y: f32, half: f32) -> Self {
        Self {
            min_x: x - half,
            max_x: x + half,
            min_y: y - half,
            max_y: y + half,
        }
    }

    fn contains(&self, x: f32, y: f32) -> bool {
        self.min_x <= x && x <= self.max_x && self.min_y <= y && y <= self.max_y
    }

    fn finite(&self) -> bool {
        self.min_x.is_finite() && self.max_x.is_finite() && self.min_y.is_finite() && self.max_y.is_finite()
    }
}

/// The boxes whose union must hold every object `updateLOS` could do more than set alpha on.
///
/// * `player` — the player's position now (the loop runs right after the query).
/// * `window` — `ServerLOS`'s stored `(px, py)` for this player, if it has one. The LOS thread
///   moves it to the player's position whenever it runs, so between the query and the end of the
///   loop the window is at one of the two centres; both are covered.
/// * `half` — half-side of each box before the margin: `LOS_WINDOW_HALF + 1` covers every square
///   of the window (`floor(x)` in `[c - 48, c + 48)` implies `x` in `[c - 48, c + 48)`, and the
///   `+ 1` covers the player centre not being an integer).
/// * `margin` — how far an object may move between the snapshot and the loop.
pub fn window_bounds(player: (f32, f32), window: Option<(i32, i32)>, half: f32, margin: f32) -> [Bounds; 2] {
    let h = half + margin;
    let a = Bounds::around(player.0, player.1, h);
    let b = match window {
        Some((px, py)) => Bounds::around(px as f32, py as f32, h),
        None => a,
    };
    [a, b]
}

/// Cell side of the bucket grid, in tiles. A default-sized query box (2 x (49 + 16) tiles) spans
/// five cells a side, so a query costs about a dozen binary searches.
pub const DEFAULT_CELL: f32 = 32.0;
/// A query box spanning more cell rows than this scans the snapshot linearly instead.
const MAX_ROWS: i64 = 4096;

/// Positions of one snapshot, bucketed. Buffers are reused: once they reach the working size,
/// [`LosGrid::clear`], [`LosGrid::push`], [`LosGrid::finish`] and [`LosGrid::query`] allocate
/// nothing.
pub struct LosGrid {
    cell: f32,
    xs: Vec<f32>,
    ys: Vec<f32>,
    /// `(cell y, cell x, index)` for each finite position, sorted.
    keys: Vec<(i32, i32, u32)>,
    /// Indices whose position is not finite: always part of an answer (they cannot be placed).
    always: Vec<u32>,
    /// Indices moved by [`LosGrid::relocate`] since the snapshot: tested one by one at their new
    /// position (their bucket key is the old one).
    moved: Vec<u32>,
    is_moved: Vec<bool>,
    out: Vec<u32>,
}

impl LosGrid {
    pub fn with_capacity(objects: usize, cell: f32) -> Self {
        assert!(cell.is_finite() && cell > 0.0, "cell side must be positive");
        Self {
            cell,
            xs: Vec::with_capacity(objects),
            ys: Vec::with_capacity(objects),
            keys: Vec::with_capacity(objects),
            always: Vec::with_capacity(16),
            moved: Vec::with_capacity(16),
            is_moved: Vec::with_capacity(objects),
            out: Vec::with_capacity(objects),
        }
    }

    pub fn len(&self) -> usize {
        self.xs.len()
    }

    /// The position pushed for snapshot index `i` (NaN for an unplaceable one).
    pub fn pos(&self, i: u32) -> (f32, f32) {
        (self.xs[i as usize], self.ys[i as usize])
    }

    /// Starts a new snapshot.
    pub fn clear(&mut self) {
        self.xs.clear();
        self.ys.clear();
        self.keys.clear();
        self.always.clear();
        self.moved.clear();
        self.is_moved.clear();
        self.out.clear();
    }

    /// Adds the next object (its index is the number pushed before it). A non-finite coordinate
    /// marks the object "unplaceable": every query returns it.
    pub fn push(&mut self, x: f32, y: f32) {
        let i = self.xs.len() as u32;
        self.xs.push(x);
        self.ys.push(y);
        self.is_moved.push(false);
        if x.is_finite() && y.is_finite() {
            self.keys.push((self.cell_of(y), self.cell_of(x), i));
        } else {
            self.always.push(i);
        }
    }

    /// Object `i` is now at `(x, y)`: later queries test it there (until the next snapshot). For an
    /// object that moved further than a query's margin since the snapshot. A non-finite position
    /// makes it unplaceable (always answered); an unplaceable object stays so.
    pub fn relocate(&mut self, i: u32, x: f32, y: f32) {
        let k = i as usize;
        if k >= self.xs.len() || !(self.xs[k].is_finite() && self.ys[k].is_finite()) {
            return;
        }
        self.xs[k] = x;
        self.ys[k] = y;
        if !(x.is_finite() && y.is_finite()) {
            self.always.push(i);
        } else if !self.is_moved[k] {
            self.is_moved[k] = true;
            self.moved.push(i);
        }
    }

    /// Objects moved by [`LosGrid::relocate`] since the snapshot (the hook counts its own
    /// relocations in `los_hook::RELOCATED`; this is for the tests).
    #[cfg(test)]
    pub fn moved_count(&self) -> usize {
        self.moved.len()
    }

    /// Sorts the buckets; call once after the last [`LosGrid::push`] of a snapshot.
    pub fn finish(&mut self) {
        self.keys.sort_unstable();
    }

    /// `floor(v / cell)`, saturating: monotone in `v`, so a box's cell range holds every cell of
    /// a position inside it.
    fn cell_of(&self, v: f32) -> i32 {
        (v / self.cell).floor() as i32
    }

    /// Indices of the objects inside the union of `boxes`, ascending (snapshot order), each once.
    /// A box with a non-finite bound selects everything.
    pub fn query(&mut self, boxes: &[Bounds]) -> &[u32] {
        self.out.clear();
        let n = self.xs.len() as u32;
        if boxes.iter().any(|b| !b.finite()) {
            self.out.extend(0..n);
            return &self.out;
        }
        for b in boxes {
            if b.min_x > b.max_x || b.min_y > b.max_y {
                continue;
            }
            let (cy0, cy1) = (self.cell_of(b.min_y), self.cell_of(b.max_y));
            let (cx0, cx1) = (self.cell_of(b.min_x), self.cell_of(b.max_x));
            if i64::from(cy1) - i64::from(cy0) > MAX_ROWS {
                for &(_, _, i) in &self.keys {
                    if b.contains(self.xs[i as usize], self.ys[i as usize]) {
                        self.out.push(i);
                    }
                }
                continue;
            }
            let mut cy = cy0;
            loop {
                let lo = self.keys.partition_point(|&(ky, kx, _)| (ky, kx) < (cy, cx0));
                let hi = lo + self.keys[lo..].partition_point(|&(ky, kx, _)| (ky, kx) <= (cy, cx1));
                for &(_, _, i) in &self.keys[lo..hi] {
                    if b.contains(self.xs[i as usize], self.ys[i as usize]) {
                        self.out.push(i);
                    }
                }
                if cy == cy1 {
                    break;
                }
                cy += 1;
            }
        }
        for &i in &self.moved {
            if boxes.iter().any(|b| b.min_x <= b.max_x && b.min_y <= b.max_y && b.contains(self.xs[i as usize], self.ys[i as usize])) {
                self.out.push(i);
            }
        }
        self.out.extend_from_slice(&self.always);
        self.out.sort_unstable();
        self.out.dedup();
        &self.out
    }
}

/// Test oracle: the same answer by checking every object against every box.
#[cfg(test)]
fn brute_force(xs: &[f32], ys: &[f32], boxes: &[Bounds]) -> Vec<u32> {
    let all = boxes.iter().any(|b| !b.finite());
    (0..xs.len())
        .filter(|&i| {
            let (x, y) = (xs[i], ys[i]);
            all || !x.is_finite() || !y.is_finite() || boxes.iter().any(|b| b.contains(x, y))
        })
        .map(|i| i as u32)
        .collect()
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

    #[test]
    fn grid_query_equals_checking_every_object_and_the_comparison_catches_a_wrong_answer() {
        let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
        let mut grid = LosGrid::with_capacity(4096, DEFAULT_CELL);
        let mut xs = Vec::new();
        let mut ys = Vec::new();
        let mut shrunk_differs = 0;
        for case in 0..400 {
            grid.clear();
            xs.clear();
            ys.clear();
            let n = (rng.next() % 3000) as usize;
            // Mostly a 600-tile town around (10_000, 10_000); some exactly on cell edges, some
            // negative, a few non-finite.
            for k in 0..n {
                let (x, y) = match rng.next() % 20 {
                    0 => ((rng.next() % 40) as f32 * DEFAULT_CELL, (rng.next() % 40) as f32 * DEFAULT_CELL),
                    1 => (rng.f(-500.0, 500.0), rng.f(-500.0, 500.0)),
                    2 if k % 97 == 0 => (f32::NAN, 5.0),
                    _ => (rng.f(9_700.0, 10_300.0), rng.f(9_700.0, 10_300.0)),
                };
                xs.push(x);
                ys.push(y);
                grid.push(x, y);
            }
            grid.finish();
            assert_eq!(grid.len(), n);
            let px = (rng.f(9_700.0, 10_300.0), rng.f(9_700.0, 10_300.0));
            let window = (rng.next() % 2 == 0).then(|| ((px.0 + rng.f(-60.0, 60.0)) as i32, (px.1 + rng.f(-60.0, 60.0)) as i32));
            let half = if case % 50 == 0 { 0.0 } else { rng.f(1.0, 120.0) };
            let boxes = window_bounds(px, window, half, rng.f(0.0, 20.0));
            let got = grid.query(&boxes).to_vec();
            assert_eq!(got, brute_force(&xs, &ys, &boxes), "case {case}");
            assert!(got.windows(2).all(|w| w[0] < w[1]), "ascending, no duplicates");

            // Control: the same comparison against boxes shrunk by half a tile must disagree
            // whenever an object sits in the strip that was cut off.
            let shrunk: Vec<Bounds> = boxes
                .iter()
                .map(|b| Bounds { min_x: b.min_x + 0.5, max_x: b.max_x - 0.5, min_y: b.min_y + 0.5, max_y: b.max_y - 0.5 })
                .collect();
            if brute_force(&xs, &ys, &shrunk) != got {
                shrunk_differs += 1;
            }
        }
        assert!(shrunk_differs > 100, "the comparison would catch a half-tile error ({shrunk_differs} of 400 cases)");

        // A non-finite box selects everything; an inverted one selects only unplaceables.
        let all = grid.query(&[Bounds::around(f32::NAN, 0.0, 10.0)]).len();
        assert_eq!(all, grid.len());
        let inverted = Bounds { min_x: 1.0, max_x: 0.0, min_y: 1.0, max_y: 0.0 };
        let unplaceable = grid.query(&[inverted]).to_vec();
        assert_eq!(unplaceable, brute_force(&xs, &ys, &[inverted]));
        assert!(unplaceable.iter().all(|&i| xs[i as usize].is_nan()));
    }

    /// Objects relocated after the snapshot (a player's first position after joining, a teleport)
    /// are answered at their new position: the grid's answer still equals checking every object
    /// at its current position. Control: the same moves without `relocate` (positions changed
    /// behind the grid's back) must make it miss objects.
    #[test]
    fn relocated_objects_are_answered_where_they_are_now() {
        let mut rng = Rng(0x2545_F491_4F6C_DD1D);
        let mut grid = LosGrid::with_capacity(4096, DEFAULT_CELL);
        let (mut moved_total, mut stale_misses) = (0, 0);
        for case in 0..200 {
            grid.clear();
            let n = 200 + (rng.next() % 1500) as usize;
            let mut xs: Vec<f32> = Vec::with_capacity(n);
            let mut ys: Vec<f32> = Vec::with_capacity(n);
            for k in 0..n {
                let (x, y) = if k % 211 == 5 { (f32::NAN, 1.0) } else { (rng.f(9_000.0, 11_000.0), rng.f(9_000.0, 11_000.0)) };
                xs.push(x);
                ys.push(y);
                grid.push(x, y);
            }
            grid.finish();
            let player = (rng.f(9_500.0, 10_500.0), rng.f(9_500.0, 10_500.0));
            let boxes = window_bounds(player, None, DEFAULT_HALF, 16.0);
            // Move a few objects far, some of them into the window; one twice; one unplaceable.
            let mut now_x = xs.clone();
            let mut now_y = ys.clone();
            for m in 0..1 + rng.next() % 6 {
                let i = (rng.next() % n as u64) as usize;
                let (x, y) = if m % 2 == 0 {
                    (player.0 + rng.f(-40.0, 40.0), player.1 + rng.f(-40.0, 40.0))
                } else {
                    (rng.f(9_000.0, 11_000.0), rng.f(9_000.0, 11_000.0))
                };
                if now_x[i].is_finite() {
                    now_x[i] = x;
                    now_y[i] = y;
                }
                grid.relocate(i as u32, x, y);
            }
            let unplaceable = 5u32;
            grid.relocate(unplaceable, player.0, player.1);
            moved_total += grid.moved_count();
            let got = grid.query(&boxes).to_vec();
            assert_eq!(got, brute_force(&now_x, &now_y, &boxes), "case {case}");
            assert!(got.windows(2).all(|w| w[0] < w[1]), "ascending, no duplicates");
            // Control: a grid of the old positions answers for the old positions.
            let mut stale = LosGrid::with_capacity(n, DEFAULT_CELL);
            for k in 0..n {
                stale.push(xs[k], ys[k]);
            }
            stale.finish();
            if stale.query(&boxes) != brute_force(&now_x, &now_y, &boxes).as_slice() {
                stale_misses += 1;
            }
        }
        assert!(moved_total > 300, "too few relocations to test anything: {moved_total}");
        assert!(stale_misses > 100, "the control should miss moved objects ({stale_misses} of 200)");
    }

    #[test]
    fn every_square_of_the_los_window_is_inside_the_query_and_a_smaller_box_misses_some() {
        let mut rng = Rng(0xD1B5_4A32_D192_ED03);
        for _ in 0..200 {
            let player = (rng.f(1_000.0, 20_000.0), rng.f(1_000.0, 20_000.0));
            // The stored window centre lags the player (the LOS thread last ran a while ago).
            let lag = rng.f(0.0, 30.0);
            let window = (player.0 + rng.f(-lag, lag)) as i32;
            let window = (window, (player.1 + rng.f(-lag, lag)) as i32);
            for (cx, cy) in [window, (player.0.floor() as i32, player.1.floor() as i32)] {
                // An object anywhere in a square of the window centred at (cx, cy) ...
                let sx = cx - LOS_WINDOW_HALF + (rng.next() % 96) as i32;
                let sy = cy - LOS_WINDOW_HALF + (rng.next() % 96) as i32;
                let corners = [(sx as f32, sy as f32), (sx as f32 + 0.999, sy as f32 + 0.999), (sx as f32 + rng.f(0.0, 0.999), sy as f32)];
                let boxes = window_bounds(player, Some(window), DEFAULT_HALF, 0.0);
                for (x, y) in corners {
                    assert!(boxes.iter().any(|b| b.contains(x, y)), "({x}, {y}) in window at ({cx}, {cy})");
                }
            }
        }
        // Control: the extreme corner square of a window is outside a box one tile too small.
        let player = (5_000.5, 5_000.5);
        let boxes = window_bounds(player, None, LOS_WINDOW_HALF as f32 - 1.0, 0.0);
        let corner = (5_000.0 - LOS_WINDOW_HALF as f32, 5_000.0 - LOS_WINDOW_HALF as f32);
        assert!(!boxes.iter().any(|b| b.contains(corner.0, corner.1)));
        let boxes = window_bounds(player, None, DEFAULT_HALF, 0.0);
        assert!(boxes.iter().any(|b| b.contains(corner.0, corner.1)));
    }

    #[test]
    fn a_reused_grid_does_not_grow_its_buffers() {
        let mut rng = Rng(7);
        let mut grid = LosGrid::with_capacity(2048, DEFAULT_CELL);
        let boxes = window_bounds((10_000.0, 10_000.0), Some((10_010, 9_990)), 49.0, 16.0);
        let mut caps = None;
        for round in 0..50 {
            grid.clear();
            for _ in 0..2000 {
                grid.push(rng.f(9_500.0, 10_500.0), rng.f(9_500.0, 10_500.0));
            }
            grid.finish();
            let _ = grid.query(&boxes);
            let now = (grid.xs.capacity(), grid.ys.capacity(), grid.keys.capacity(), grid.out.capacity());
            if round > 0 {
                assert_eq!(Some(now), caps, "round {round}");
            }
            caps = Some(now);
        }
    }
}
