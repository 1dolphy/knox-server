//! Calcite-style `LentState` (`D2273` / Knox `D8`): lock-free, collision-free per-region entity
//! ID allocation and forked deterministic RNG streams that preserve exact `1T == NT` digests
//! across region merges, splits, and arbitrary worker schedules.

use std::collections::BTreeMap;

use crate::{RegionId, fold, mix64};

const GOLDEN: u64 = 0x9E37_79B9_7F4A_7C15;
const MIN_ID_BLOCK: u64 = 256;

/// Stafford variant 13 finalizer (exact bit-mixer for forked region seed streams).
#[inline]
pub fn mix_stafford13(mut z: u64) -> u64 {
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// Global canonical state lent out to parallel regions before each tick and folded back at the
/// barrier in ascending [`RegionId`] order.
#[derive(Clone, Debug)]
pub struct LentPool {
    next_id: u64,
    seed_cursor: u64,
    prev_drawn: BTreeMap<RegionId, u64>,
}

impl LentPool {
    /// Creates a new pool starting entity IDs at `first_id` and RNG streams at `seed`.
    pub fn new(first_id: u64, seed: u64) -> Self {
        Self {
            next_id: first_id,
            seed_cursor: seed,
            prev_drawn: BTreeMap::new(),
        }
    }

    /// Next global entity ID to be allocated.
    pub fn next_id(&self) -> u64 {
        self.next_id
    }

    /// Current global seed cursor.
    pub fn seed_cursor(&self) -> u64 {
        self.seed_cursor
    }

    /// Deterministic hash of the global lent pool state.
    pub fn state_hash(&self) -> u64 {
        let mut h = fold(0x4C45_4E54_504F_4F4C, self.next_id);
        h = fold(h, self.seed_cursor);
        h
    }

    /// Lends disjoint ID blocks and forked RNG streams to `region_ids` (sorted ascending).
    ///
    /// When `region_ids.len() == 1`, that single region holds the exact serial counter and seed
    /// stream directly (`solo = true`), giving exact single-region serial equivalence.
    pub fn lend(&mut self, region_ids: &[RegionId]) -> BTreeMap<RegionId, RegionShare> {
        let mut sorted: Vec<RegionId> = region_ids.to_vec();
        sorted.sort_unstable();
        sorted.dedup();

        let mut out = BTreeMap::new();
        if sorted.is_empty() {
            return out;
        }
        if sorted.len() == 1 {
            let rid = sorted[0];
            out.insert(
                rid,
                RegionShare {
                    region_id: rid,
                    solo: true,
                    block_cur: self.next_id,
                    block_end: u64::MAX,
                    stride_base: 0,
                    stride_step: 1,
                    stride_count: 0,
                    drawn: 0,
                    rng_state: self.seed_cursor,
                },
            );
            return out;
        }

        // Allocate contiguous non-overlapping ID blocks of >= 256 (or 2x last tick's draws).
        let mut cursor = self.next_id;
        let mut ranges = Vec::with_capacity(sorted.len());
        for &rid in &sorted {
            let prev = self.prev_drawn.get(&rid).copied().unwrap_or(0);
            let size = prev.saturating_mul(2).max(MIN_ID_BLOCK);
            let start = cursor;
            let end = cursor.saturating_add(size);
            cursor = end;
            ranges.push((rid, start, end));
        }
        let overflow_base = cursor;
        let actors = sorted.len() as u64;

        for (idx, (rid, start, end)) in ranges.into_iter().enumerate() {
            let forked_seed = mix_stafford13(
                self.seed_cursor ^ rid.0.packed().wrapping_mul(GOLDEN),
            );
            out.insert(
                rid,
                RegionShare {
                    region_id: rid,
                    solo: false,
                    block_cur: start,
                    block_end: end,
                    stride_base: overflow_base.saturating_add(idx as u64),
                    stride_step: actors,
                    stride_count: 0,
                    drawn: 0,
                    rng_state: if forked_seed == 0 { 1 } else { forked_seed },
                },
            );
        }
        out
    }

    /// Reclaims all lent shares at the barrier in ascending [`RegionId`] order.
    pub fn reclaim(&mut self, shares: BTreeMap<RegionId, RegionShare>) {
        if shares.is_empty() {
            return;
        }
        if shares.len() == 1 && shares.values().next().is_some_and(|s| s.solo) {
            let (rid, s) = shares.into_iter().next().unwrap();
            self.next_id = s.block_cur;
            self.seed_cursor = s.rng_state;
            self.prev_drawn.clear();
            self.prev_drawn.insert(rid, s.drawn);
            return;
        }

        let mut highest_used = self.next_id;
        let mut max_overflow_next = self.next_id;
        let mut folded_seed = self.seed_cursor;
        self.prev_drawn.clear();

        for (rid, s) in shares {
            self.prev_drawn.insert(rid, s.drawn);
            if s.block_cur > highest_used {
                highest_used = s.block_cur;
            }
            if s.stride_count > 0 {
                let last_stride = s
                    .stride_base
                    .saturating_add((s.stride_count - 1).saturating_mul(s.stride_step));
                let after = last_stride.saturating_add(1);
                if after > max_overflow_next {
                    max_overflow_next = after;
                }
            }
            folded_seed = mix64(folded_seed ^ mix_stafford13(s.rng_state ^ rid.0.packed()));
        }

        self.next_id = highest_used.max(max_overflow_next);
        self.seed_cursor = folded_seed;
    }
}

/// One region's exclusive lent slice for a single parallel tick.
#[derive(Clone, Debug)]
pub struct RegionShare {
    pub region_id: RegionId,
    solo: bool,
    block_cur: u64,
    block_end: u64,
    stride_base: u64,
    stride_step: u64,
    stride_count: u64,
    drawn: u64,
    rng_state: u64,
}

impl RegionShare {
    /// Allocates a globally unique entity ID with zero locks or atomics.
    #[inline]
    pub fn alloc_id(&mut self) -> u64 {
        self.drawn += 1;
        if self.block_cur < self.block_end {
            let id = self.block_cur;
            self.block_cur += 1;
            id
        } else {
            let id = self
                .stride_base
                .saturating_add(self.stride_count.saturating_mul(self.stride_step));
            self.stride_count += 1;
            id
        }
    }

    /// Draws the next deterministic 64-bit pseudo-random value from this region's stream.
    #[inline]
    pub fn next_u64(&mut self) -> u64 {
        let mut x = self.rng_state;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.rng_state = if x == 0 { 1 } else { x };
        self.rng_state
    }

    /// Number of entity IDs drawn during this tick.
    pub fn drawn(&self) -> u64 {
        self.drawn
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SectionKey;
    use std::collections::HashSet;

    #[test]
    fn solo_region_matches_serial_reference_bit_for_bit() {
        let mut pool = LentPool::new(100, 0xCAFE_BABE_1234_5678);
        let r0 = RegionId(SectionKey::new(0, 0));
        let mut serial_id = 100u64;
        let mut serial_rng = 0xCAFE_BABE_1234_5678u64;
        for _tick in 0..20 {
            let mut shares = pool.lend(&[r0]);
            let s = shares.get_mut(&r0).unwrap();
            for _ in 0..17 {
                assert_eq!(s.alloc_id(), serial_id);
                serial_id += 1;
                serial_rng ^= serial_rng << 13;
                serial_rng ^= serial_rng >> 7;
                serial_rng ^= serial_rng << 17;
                assert_eq!(s.next_u64(), serial_rng);
            }
            pool.reclaim(shares);
        }
        assert_eq!(pool.next_id(), serial_id);
    }

    #[test]
    fn parallel_blocks_and_overflow_strides_never_collide_across_merges_and_splits() {
        let mut pool = LentPool::new(1, 0xDEAD_BEEF_4242);
        let mut all_ids = HashSet::new();
        let regions: Vec<RegionId> = (0..8).map(|i| RegionId(SectionKey::new(i * 4, 0))).collect();

        for tick in 0..15 {
            // Alternate between 8 split regions and 3 merged regions.
            let active = if tick % 3 == 0 {
                &regions[..3]
            } else {
                &regions[..]
            };
            let mut shares = pool.lend(active);
            for (idx, rid) in active.iter().enumerate() {
                let s = shares.get_mut(rid).unwrap();
                // Force overflow into stride path on region 0 (> 256 draws).
                let count = if idx == 0 { 400 } else { 50 };
                for _ in 0..count {
                    let id = s.alloc_id();
                    assert!(all_ids.insert(id), "duplicate lent ID {id} on tick {tick}");
                }
            }
            pool.reclaim(shares);
        }
        assert!(all_ids.len() > 8_000);
    }
}
