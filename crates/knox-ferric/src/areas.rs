//! Coalescing the stock server's loaded-cell list before the native population manager sees it.
//!
//! On a 42.22.2 dedicated server `LoadedAreas.set()` offers `libPZPopMan` one area per loaded
//! server cell, `(wx * 8, wy * 8, 8, 8)` in chunks, and `LoadedAreas.add` silently drops every
//! area past `MAX_AREAS = 64`. Ten players spread over the map already load more than 64 cells,
//! and the players whose cells fall past the 64th get no zombies (`mmo_probe.sh 16 spread`).
//!
//! [`CellMerger`] replaces the per-cell list by an exact, disjoint cover of the same cells with
//! rectangles (at most 16 x 16 cells, `LoadedAreas.add` clamps a side to 128 chunks). A block of
//! cells around one player becomes one area, so the list holds about one entry per group of
//! players instead of one per cell. The cover never adds a chunk that was not offered and never
//! leaves one out ([`covers_exactly`]).
#![forbid(unsafe_code)]

/// One server cell is 8 x 8 chunks (`ServerMap.ChunksPerCellWidth = 8`).
pub const CELL_CHUNKS: i32 = 8;
/// `LoadedAreas.add` clamps width and height to `1..=128` chunks.
pub const MAX_SPAN_CHUNKS: i32 = 128;
const MAX_SPAN_CELLS: i32 = MAX_SPAN_CHUNKS / CELL_CHUNKS;

/// An area as `LoadedAreas.add(x, y, w, h)` takes it, in chunks.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

/// Reusable buffers: after the first calls reach their working size, merging allocates nothing.
pub struct CellMerger {
    cells: Vec<(i32, i32)>,
    covered: Vec<bool>,
    out: Vec<Rect>,
}

impl CellMerger {
    pub fn with_capacity(cells: usize) -> Self {
        Self {
            cells: Vec::with_capacity(cells),
            covered: Vec::with_capacity(cells),
            out: Vec::with_capacity(cells),
        }
    }

    /// Exact disjoint rectangle cover of `areas`, which must all be single aligned server cells
    /// (`w == h == 8`, `x` and `y` multiples of 8). Duplicates are allowed. Returns `None` (and the
    /// caller keeps the stock list) if any area is not such a cell.
    pub fn merge(&mut self, areas: &[Rect]) -> Option<&[Rect]> {
        self.cells.clear();
        self.out.clear();
        for a in areas {
            if a.w != CELL_CHUNKS || a.h != CELL_CHUNKS || a.x.rem_euclid(CELL_CHUNKS) != 0 || a.y.rem_euclid(CELL_CHUNKS) != 0 {
                return None;
            }
            // Row-major order: (cy, cx).
            self.cells.push((a.y.div_euclid(CELL_CHUNKS), a.x.div_euclid(CELL_CHUNKS)));
        }
        self.cells.sort_unstable();
        self.cells.dedup();
        self.covered.clear();
        self.covered.resize(self.cells.len(), false);

        for i in 0..self.cells.len() {
            if self.covered[i] {
                continue;
            }
            let (cy, cx) = self.cells[i];
            // Widen along the row while the next cell is offered and still free.
            let mut w = 1;
            while w < MAX_SPAN_CELLS && self.free(cy, cx + w).is_some() {
                w += 1;
            }
            // Then grow downwards while the whole row segment below is offered and free.
            let mut h = 1;
            'grow: while h < MAX_SPAN_CELLS {
                for dx in 0..w {
                    if self.free(cy + h, cx + dx).is_none() {
                        break 'grow;
                    }
                }
                h += 1;
            }
            for dy in 0..h {
                for dx in 0..w {
                    if let Some(k) = self.free(cy + dy, cx + dx) {
                        self.covered[k] = true;
                    }
                }
            }
            self.out.push(Rect {
                x: cx * CELL_CHUNKS,
                y: cy * CELL_CHUNKS,
                w: w * CELL_CHUNKS,
                h: h * CELL_CHUNKS,
            });
        }
        Some(&self.out)
    }

    fn free(&self, cy: i32, cx: i32) -> Option<usize> {
        match self.cells.binary_search(&(cy, cx)) {
            Ok(k) if !self.covered[k] => Some(k),
            _ => None,
        }
    }
}

/// Test oracle (allocates, so not used on the server's tick).
///
/// True when `rects` are pairwise disjoint, each within the `add` clamp, and together cover
/// exactly the cells of `cells` (8 x 8-chunk cells, duplicates allowed): no cell missing, none extra.
#[cfg(test)]
pub fn covers_exactly(rects: &[Rect], cells: &[Rect]) -> bool {
    let mut want: Vec<(i32, i32)> = cells.iter().map(|c| (c.y / CELL_CHUNKS, c.x / CELL_CHUNKS)).collect();
    want.sort_unstable();
    want.dedup();
    let mut got = Vec::new();
    for r in rects {
        if r.w < 1 || r.h < 1 || r.w > MAX_SPAN_CHUNKS || r.h > MAX_SPAN_CHUNKS || r.w % CELL_CHUNKS != 0 || r.h % CELL_CHUNKS != 0 {
            return false;
        }
        for cy in (r.y / CELL_CHUNKS)..((r.y + r.h) / CELL_CHUNKS) {
            for cx in (r.x / CELL_CHUNKS)..((r.x + r.w) / CELL_CHUNKS) {
                got.push((cy, cx));
            }
        }
    }
    let n = got.len();
    got.sort_unstable();
    got.dedup();
    // A duplicate means two rectangles overlap.
    got.len() == n && got == want
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cell(cx: i32, cy: i32) -> Rect {
        Rect {
            x: cx * CELL_CHUNKS,
            y: cy * CELL_CHUNKS,
            w: CELL_CHUNKS,
            h: CELL_CHUNKS,
        }
    }

    #[test]
    fn player_blocks_merge_to_one_area_each_and_the_cover_is_exact() {
        let mut cells = Vec::new();
        // Three players far apart, each loading a 3 x 3 block of cells (the spread probe's shape).
        for (bx, by) in [(10, 10), (40, 12), (25, 60)] {
            for dy in 0..3 {
                for dx in 0..3 {
                    cells.push(cell(bx + dx, by + dy));
                }
            }
        }
        // Two players whose blocks touch: an L-shaped union, which needs two rectangles.
        for dy in 0..3 {
            for dx in 0..3 {
                cells.push(cell(80 + dx, 80 + dy));
                cells.push(cell(82 + dx, 82 + dy));
            }
        }
        // A 30-cell row: wider than the 16-cell clamp, so it splits.
        for dx in 0..30 {
            cells.push(cell(100 + dx, 5));
        }
        let mut m = CellMerger::with_capacity(256);
        let rects = m.merge(&cells).expect("aligned cells").to_vec();
        assert!(covers_exactly(&rects, &cells), "{rects:?}");
        // 3 isolated blocks + the overlap pair (3 rects) + the split row (2 rects).
        assert_eq!(rects.len(), 3 + 3 + 2, "{rects:?}");
        let unique = {
            let mut v: Vec<_> = cells.iter().map(|c| (c.x, c.y)).collect();
            v.sort_unstable();
            v.dedup();
            v.len()
        };
        assert!(unique > 64 && rects.len() <= 64, "{unique} cells -> {} areas", rects.len());

        // Controls: the checker rejects a cover with a rectangle missing, one grown by a cell,
        // and two overlapping rectangles.
        assert!(!covers_exactly(&rects[1..], &cells));
        let mut grown = rects.clone();
        grown[0].w += CELL_CHUNKS;
        assert!(!covers_exactly(&grown, &cells));
        let mut overlap = rects.clone();
        overlap.push(rects[0]);
        assert!(!covers_exactly(&overlap, &cells));
    }

    #[test]
    fn non_cell_areas_are_refused_and_random_cell_sets_are_covered_exactly() {
        let mut m = CellMerger::with_capacity(64);
        assert!(m.merge(&[Rect { x: 0, y: 0, w: 13, h: 13 }]).is_none());
        assert!(m.merge(&[Rect { x: 4, y: 0, w: 8, h: 8 }]).is_none());
        assert_eq!(m.merge(&[]).map(|r| r.len()), Some(0));

        let mut state = 0x9E37_79B9_7F4A_7C15u64;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        for _ in 0..300 {
            let n = (next() % 400) as usize;
            let span = 2 + (next() % 40) as i32;
            let cells: Vec<Rect> = (0..n)
                .map(|_| cell((next() % span as u64) as i32 - span / 2, (next() % span as u64) as i32))
                .collect();
            let rects = m.merge(&cells).expect("aligned").to_vec();
            assert!(covers_exactly(&rects, &cells));
            assert!(rects.len() <= cells.len());
        }
    }
}
