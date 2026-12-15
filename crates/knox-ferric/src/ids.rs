//! Network object IDs that never land on a live object (wall 4).
//!
//! Stock 42.22.2 `zombie.network.IsoObjectID.allocateID()` (read with `javap -c`) is
//! `nextId = (short)(nextId + 1); if (nextId == -1) nextId++; return nextId;`: a 16-bit counter
//! that skips only `-1` and never looks at its own `idToObjectMap`. After 65,535 allocations it
//! hands out the ID of an object that may still be alive, and the caller's `put(id, obj)` then
//! replaces that live object in the map. `ServerMap.zombieMap` is one such map; every other
//! `IsoObjectID` map works the same way.
//!
//! [`first_free`] is the guard: starting from the ID the stock counter produced, the first ID in
//! the stock order that the map does not hold. With no collision it is the stock ID itself, so a
//! server that never wraps onto a live ID sees no change at all.
#![forbid(unsafe_code)]

/// `IsoObjectID.incorrect`: never allocated.
pub const INCORRECT: i16 = -1;
/// Distinct IDs the counter cycles through (all `i16` values but `-1`).
pub const ID_SPACE: u32 = 65_535;

/// The ID stock `allocateID` returns when its counter holds `prev`.
pub fn stock_next(prev: i16) -> i16 {
    let n = prev.wrapping_add(1);
    if n == INCORRECT { n.wrapping_add(1) } else { n }
}

/// The counter value after which stock `allocateID` returns `target` (`target != -1`).
pub fn counter_before(target: i16) -> i16 {
    target.wrapping_sub(1)
}

/// The first ID, in stock allocation order starting at `candidate` itself, for which `live` is
/// false, with how many live IDs were stepped over. `None` when all 65,535 are live.
/// `live` is not asked about `-1`.
pub fn first_free(candidate: i16, mut live: impl FnMut(i16) -> bool) -> Option<(i16, u32)> {
    let mut id = if candidate == INCORRECT { stock_next(candidate) } else { candidate };
    for skipped in 0..ID_SPACE {
        if !live(id) {
            return Some((id, skipped));
        }
        id = stock_next(id);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn the_stock_counter_cycles_through_every_id_but_minus_one_and_aiming_lands_on_the_target() {
        let mut seen = HashSet::new();
        let mut c: i16 = 0;
        for _ in 0..ID_SPACE {
            c = stock_next(c);
            assert_ne!(c, INCORRECT);
            assert!(seen.insert(c), "{c} came round before the cycle ended");
        }
        assert_eq!(seen.len() as u32, ID_SPACE);
        // ... and then it repeats: the wrap that hands out live IDs.
        assert_eq!(stock_next(c), stock_next(0));
        for t in i16::MIN..=i16::MAX {
            if t != INCORRECT {
                assert_eq!(stock_next(counter_before(t)), t);
            }
        }
    }

    #[test]
    fn the_guard_skips_live_ids_and_changes_nothing_when_there_is_no_collision() {
        // No collision: the stock ID itself.
        assert_eq!(first_free(1234, |_| false), Some((1234, 0)));
        // A run of live IDs that crosses the -1 hole and the i16 wrap.
        let live: HashSet<i16> = [32_766, 32_767, -32_768, -3, -2, 0, 1].into_iter().collect();
        assert_eq!(first_free(32_766, |id| live.contains(&id)), Some((-32_767, 3)));
        assert_eq!(first_free(-3, |id| live.contains(&id)), Some((2, 4)));
        let mut asked_minus_one = false;
        let _ = first_free(-2, |id| {
            asked_minus_one |= id == INCORRECT;
            live.contains(&id)
        });
        assert!(!asked_minus_one);
        // Every ID live: no answer rather than a collision.
        assert_eq!(first_free(7, |_| true), None);

        // Control: the stock allocator (no guard) hands out a live ID in the same situation, which
        // is what the guard's answer must differ from.
        let stock = 32_766;
        assert!(live.contains(&stock));
        assert_ne!(first_free(stock, |id| live.contains(&id)).map(|r| r.0), Some(stock));
    }
}
