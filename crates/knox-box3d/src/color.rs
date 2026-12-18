//! Box3D Degree-Bounded Constraint Graph Coloring (`0` allocations per tick!).
//!
//! Partitions binary constraints `(body_a, body_b)` into independent color batches `0..MAX_COLORS`
//! (plus an `OVERFLOW_COLOR` fallback for ultra-high-degree hubs) using per-body bitmasks `u32`!
//! Within each color `0..OVERFLOW_COLOR`, **zero two constraints share a dynamic body**, so
//! every constraint in that color batch can be solved in parallel or wide-SIMD without data races!

pub const MAX_PARALLEL_COLORS: usize = 23;
pub const OVERFLOW_COLOR: usize = MAX_PARALLEL_COLORS;
pub const TOTAL_COLOR_BINS: usize = MAX_PARALLEL_COLORS + 1;
pub const STATIC_BODY_SENTINEL: u32 = u32::MAX;

#[derive(Clone, Debug)]
pub struct ConstraintGraphColorer {
    body_color_mask: Vec<u32>,
    pub bins: [Vec<u32>; TOTAL_COLOR_BINS],
    /// Constraints that did not fit a pre-sized bin on the last call (should be 0).
    pub dropped: u32,
}

impl ConstraintGraphColorer {
    pub fn with_capacity(max_bodies: usize, max_constraints: usize) -> Self {
        let per_bin = (max_constraints / 2).max(64);
        Self {
            body_color_mask: vec![0; max_bodies.max(16)],
            bins: core::array::from_fn(|_| Vec::with_capacity(per_bin)),
            dropped: 0,
        }
    }

    /// Assigns each `(body_a, body_b)` constraint to the lowest free color bit in `0..MAX_PARALLEL_COLORS`
    /// (`0` heap allocations when capacities suffice!).
    pub fn color_constraints(&mut self, body_count: usize, pairs: &[(u32, u32)]) {
        let body_count = body_count.min(self.body_color_mask.len());
        self.body_color_mask[..body_count].fill(0);
        self.dropped = 0;
        for bin in &mut self.bins {
            bin.clear();
        }
        let all_parallel_mask: u32 = (1u32 << MAX_PARALLEL_COLORS) - 1;

        for (ci, &(a, b)) in pairs.iter().enumerate() {
            let mask_a = if a != STATIC_BODY_SENTINEL && (a as usize) < body_count {
                self.body_color_mask[a as usize]
            } else {
                0
            };
            let mask_b = if b != STATIC_BODY_SENTINEL && (b as usize) < body_count {
                self.body_color_mask[b as usize]
            } else {
                0
            };
            let used = (mask_a | mask_b) & all_parallel_mask;
            let free = !used & all_parallel_mask;
            let color = if free != 0 {
                let c = free.trailing_zeros() as usize;
                let bit = 1u32 << c;
                if a != STATIC_BODY_SENTINEL && (a as usize) < body_count {
                    self.body_color_mask[a as usize] |= bit;
                }
                if b != STATIC_BODY_SENTINEL && (b as usize) < body_count {
                    self.body_color_mask[b as usize] |= bit;
                }
                c
            } else {
                OVERFLOW_COLOR
            };
            let bin = &mut self.bins[color];
            if bin.len() < bin.capacity() {
                bin.push(ci as u32);
            } else {
                self.dropped += 1;
            }
        }
    }

    /// Verifies the colouring: every constraint is in exactly one bin, no bin refers to a
    /// constraint that does not exist, and no dynamic body appears twice inside a parallel colour.
    /// Allocates; for tests and debugging only.
    pub fn audit_coloring(&self, body_count: usize, pairs: &[(u32, u32)]) -> Result<(), String> {
        let mut seen = vec![false; body_count];
        let mut placed = vec![0u8; pairs.len()];
        for bin in &self.bins {
            for &ci in bin {
                let Some(slot) = placed.get_mut(ci as usize) else {
                    return Err(format!("bin refers to constraint {ci}, only {} exist", pairs.len()));
                };
                *slot += 1;
            }
        }
        if let Some(ci) = placed.iter().position(|&c| c != 1) {
            return Err(format!("constraint {ci} is in {} bins", placed[ci]));
        }
        for (color, bin) in self.bins.iter().enumerate().take(MAX_PARALLEL_COLORS) {
            seen.fill(false);
            for &ci in bin {
                let (a, b) = pairs[ci as usize];
                for body in [a, b] {
                    if body != STATIC_BODY_SENTINEL && (body as usize) < body_count {
                        if seen[body as usize] {
                            return Err(format!(
                                "graph coloring conflict: dynamic body {body} appears twice in color {color}"
                            ));
                        }
                        seen[body as usize] = true;
                    }
                }
            }
        }
        Ok(())
    }
}
