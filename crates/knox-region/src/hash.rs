//! Deterministic hashing: a fixed hasher for the section map and a fold for state digests.
//!
//! `std`'s default `HashMap` hasher is seeded randomly per process. The section map never has
//! its iteration order relied on, but a fixed hasher also keeps its layout (and so its
//! capacity history) the same from run to run.

use std::hash::Hasher;

/// SplitMix64 finaliser: a bijective 64-bit mixer.
#[inline]
pub const fn mix64(mut z: u64) -> u64 {
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// Folds `v` into the running digest `h`. Order-sensitive: `fold(fold(h, a), b)` and
/// `fold(fold(h, b), a)` differ, and folding zeros still changes the digest.
#[inline]
pub const fn fold(h: u64, v: u64) -> u64 {
    mix64(h ^ mix64(v ^ 0x9E37_79B9_7F4A_7C15))
}

/// A value that can be folded into [`crate::Regions::state_hash`]. Implement it so that two
/// values hash alike exactly when they are the same state (hash floats by `to_bits`).
pub trait StateHash {
    /// A 64-bit digest of this value.
    fn state_hash(&self) -> u64;
}

impl StateHash for () {
    fn state_hash(&self) -> u64 {
        0
    }
}

macro_rules! int_state_hash {
    ($($t:ty),*) => {$(
        impl StateHash for $t {
            fn state_hash(&self) -> u64 {
                *self as u64
            }
        }
    )*};
}
int_state_hash!(u8, u16, u32, u64, usize, i8, i16, i32, i64, bool);

/// Hasher for [`crate::SectionKey`]: packs the two `i32`s and mixes once.
#[derive(Clone, Copy, Default)]
pub(crate) struct KeyHasher(u64);

impl Hasher for KeyHasher {
    #[inline]
    fn finish(&self) -> u64 {
        mix64(self.0)
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 = self.0.rotate_left(8) ^ b as u64;
        }
    }

    #[inline]
    fn write_i32(&mut self, v: i32) {
        self.0 = self.0.rotate_left(32) ^ (v as u32 as u64);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::hash::{Hash, Hasher};

    #[test]
    fn fold_is_order_sensitive_and_sees_zeros() {
        assert_ne!(fold(fold(1, 2), 3), fold(fold(1, 3), 2));
        assert_ne!(fold(0, 0), 0);
        assert_ne!(fold(fold(0, 0), 0), fold(0, 0));
    }

    #[test]
    fn key_hasher_distinguishes_swapped_coordinates() {
        let h = |x: i32, y: i32| {
            let mut s = KeyHasher::default();
            crate::SectionKey { x, y }.hash(&mut s);
            s.finish()
        };
        assert_ne!(h(1, 2), h(2, 1));
        assert_ne!(h(-1, 0), h(0, -1));
        assert_eq!(h(5, -7), h(5, -7));
    }
}
