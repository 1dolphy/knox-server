//! Every animal scanning every moving object on the server (wall 0c).
//!
//! Stock 42.22.2 `IsoAnimal.updateLOS()` (read with `javap -c`) walks `IsoCell.getObjectList()`,
//! every moving object on the server, for every animal on every tick. For each zombie that is
//! not reanimated-for-grapple-only, stands on a floor within 1 of the animal ([`same_floor`]) and
//! has a square, it calls `BaseAnimalBehavior.spotted(zombie, false, distance)`; it does the same
//! for each visible non-animal player. Other animals, vehicles and physics objects get no call.
//! Nothing else in the loop changes state, except adding the animal to its own `spottedList`.
//!
//! On the server, `spotted` starts with a prefix it runs for every call:
//! `parent.spottedChr = null; if (lastAlerted > 0) lastAlerted -= multiplier;
//! if (lastAlerted < 0) lastAlerted = 0;` ([`decay`]). For a zombie, everything after the prefix
//! needs `distance < 3` (wild animals flee), `distance <= 10` (stress, flee under 6, and the only
//! place `seen` is set for a zombie) or `seen` (the alert branch). So a zombie farther than
//! [`ZOMBIE_EFFECT_DIST`] does only the prefix. (The prefix runs once for every eligible zombie on
//! the server, so a stock animal's alert cool-down shrinks by the server's zombie count each tick.
//! That stock oddity is kept unchanged.)
//!
//! Nothing a `spotted` call reaches raises `lastAlerted`: it is set only by
//! `IsoAnimal.respondToSound` (called only from `IsoAnimal.updateInternal`) and
//! `AnimalAlertedState.execute` (a state-machine update, not reached from `spotted`). So while it
//! is settled ([`settled`]: zero or NaN) when the loop starts, no prefix step changes it, and the
//! dropped zombies' only effect is on `spottedChr`: each eligible one clears it. The filter
//! therefore hands the loop every player, every other character, the animal itself and the
//! zombies within reach, and then:
//!
//! * before the loop, clears `spottedChr` if any dropped zombie is eligible ([`dropped_after`]
//!   with no start). The stock loop clears it at that zombie's call at the latest, and nothing in
//!   the loop reads it before a call of its own sets it;
//! * after the loop, if `spottedChr` holds an object, that object's call was the last to run
//!   (every call clears it and sets it only to its own object), so it is cleared if an eligible
//!   dropped zombie comes after that object in the stock order.
//!
//! An animal whose `lastAlerted` is not settled gets the stock set (rare: right after it heard a
//! sound).
#![forbid(unsafe_code)]

/// Beyond this distance (tiles) `spotted` does only its prefix for a zombie.
pub const ZOMBIE_EFFECT_DIST: f32 = 10.0;

/// Players (`KNOX_FERRIC_ANIMAL_PLAYERS=1`). For a player, after the prefix, `spotted` (42.22.2,
/// `javap -c`) has these effects, each behind a distance test on the loop's `distance`:
///
/// * a tame animal: `distance < 10` (acceptance written into `playerAcceptanceList`, stress,
///   attacks);
/// * a wild animal: `distance < 3` (flee); for a moving player it then rolls
///   `Rand.Next(AdjustForFramerate(25000))` against a chance and, if seen, alerts or flees only
///   when `distance < spottingDist`; if not seen, tracking / sneak XP only when
///   `distance <= spottingDist`.
///
/// So a player farther than [`player_effect_dist`] gets only the prefix, plus, from a wild animal
/// when it moves, one random draw whose result nothing uses. Dropping that call skips the draw:
/// later draws come from another place in the game's random stream. That stream
/// (`RandStandard`: a `CellularAutomatonRNG` seeded by `SecureRandomSeedGenerator` at every start)
/// is never the same twice, so no run can tell; it is the one way this filter is not
/// call-for-call the stock loop.
pub const PLAYER_EFFECT_MIN: f32 = 10.0;

/// Beyond this distance a player's `spotted` call does only the prefix (and a discarded draw):
/// `max(10, spottingDist)`.
pub fn player_effect_dist(spotting_dist: i32) -> f32 {
    (spotting_dist as f32).max(PLAYER_EFFECT_MIN)
}

/// `PZMath.abs(x)`: `x * sign(x)`, where `sign` is 1, -1 or 0 (so NaN stays NaN).
pub fn pz_abs(x: f32) -> f32 {
    let sign = if x > 0.0 {
        1
    } else if x < 0.0 {
        -1
    } else {
        0
    };
    x * sign as f32
}

/// The floor test in `IsoAnimal.updateLOS`: an object is skipped when
/// `PZMath.abs(objectZ - animalZ) > 1` (a NaN difference is not skipped, as in stock).
pub fn same_floor(object_z: f32, animal_z: f32) -> bool {
    let d = pz_abs(object_z - animal_z);
    d.is_nan() || d <= 1.0
}

/// One `spotted` prefix step on `lastAlerted` with the call's `GameTime.getMultiplier()`. The hook
/// never applies it (it filters only while `lastAlerted` is settled, where the step is a no-op);
/// the tests use it to model the stock loop.
#[cfg(test)]
pub fn decay(last_alerted: f32, multiplier: f32) -> f32 {
    let mut l = last_alerted;
    if l > 0.0 {
        l -= multiplier;
    }
    if l < 0.0 {
        l = 0.0;
    }
    l
}

/// A `lastAlerted` that no prefix step changes (zero, or NaN).
pub fn settled(last_alerted: f32) -> bool {
    last_alerted.is_nan() || last_alerted == 0.0
}

/// `IsoUtils.DistanceTo(x1, y1, x2, y2)`: `(float) Math.sqrt(Math.pow(x2 - x1, 2) + Math.pow(y2 - y1, 2))`
/// with the differences taken in `float`.
pub fn distance_to(x1: f32, y1: f32, x2: f32, y2: f32) -> f32 {
    let (dx, dy) = (f64::from(x2 - x1), f64::from(y2 - y1));
    (dx * dx + dy * dy).sqrt() as f32
}

/// The dropped zombies (in `zombies` but not in `kept`, both ascending snapshot indices) that come
/// after snapshot index `after` in the stock order, or all of them for `None`.
pub fn dropped_after<'a>(zombies: &'a [u32], kept: &'a [u32], after: Option<u32>) -> impl Iterator<Item = u32> + 'a {
    let start = after.map_or(0, |a| zombies.partition_point(|&z| z <= a));
    let mut k = after.map_or(0, |a| kept.partition_point(|&x| x <= a));
    zombies[start..].iter().copied().filter(move |&z| {
        while k < kept.len() && kept[k] < z {
            k += 1;
        }
        !(k < kept.len() && kept[k] == z)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_floor_and_decay_steps_match_the_stock_arithmetic() {
        assert!(same_floor(1.0, 0.0) && same_floor(-1.0, 0.0) && same_floor(0.5, 0.0));
        assert!(!same_floor(1.0001, 0.0) && !same_floor(-2.0, 0.0) && !same_floor(f32::INFINITY, 0.0));
        assert!(same_floor(f32::NAN, 0.0), "PZMath.abs(NaN) is NaN, and NaN > 1 is false");
        assert_eq!(pz_abs(-0.0).to_bits(), (-0.0f32).to_bits());
        assert_eq!(decay(5.0, 2.0), 3.0);
        assert_eq!(decay(1.0, 2.0), 0.0);
        assert_eq!(decay(-3.0, 2.0), 0.0);
        assert!(decay(f32::NAN, 1.0).is_nan());
        assert!(settled(0.0) && settled(-0.0) && settled(f32::NAN) && !settled(1e-30) && !settled(-1.0));
    }

    /// The player path of `spotted` after its prefix, transcribed from 42.22.2's bytecode: does
    /// the call change anything (`roll_seen`: the draw came out at or under the chance)?
    fn player_call_has_effect(
        wild: bool,
        moving: bool,
        sneaking_outside_tracking: bool,
        roll_seen: bool,
        d: f32,
        spotting: i32,
    ) -> bool {
        let sd = spotting as f32;
        if !wild && d < 10.0 {
            return true; // acceptance, stress, attack
        }
        if wild && d < 3.0 {
            return true; // flee
        }
        let mut seen = false;
        if wild && moving {
            if roll_seen {
                seen = true;
            } else {
                // XP: sneaking, outside, `distance <= spottingDist`, addTrackingXp.
                return sneaking_outside_tracking && d <= sd;
            }
        }
        seen && d < sd
    }

    /// Law: every player call with an effect is within `player_effect_dist`, at the boundaries
    /// too (distance exactly 10 or `spottingDist`, one ulp either side, NaN). Controls: either
    /// term of the `max` alone misses effects (tame animals within 10 when `spottingDist` is
    /// smaller; wild ones out to `spottingDist` beyond 10).
    #[test]
    fn far_players_have_no_effect_beyond_max_of_ten_and_the_spotting_distance_with_controls() {
        let mut r = Rng(0xD1B5_4A32_D192_ED03);
        let (mut effects, mut only_ten_missed, mut only_spotting_missed) = (0u32, 0u32, 0u32);
        for _ in 0..200_000 {
            let spotting = r.below(40) as i32;
            let base = match r.below(4) {
                0 => 10.0,
                1 => spotting as f32,
                2 => 3.0,
                _ => r.f(0.0, 60.0),
            };
            let d = match r.below(8) {
                0 => f32::from_bits(base.to_bits().wrapping_add(1)),
                1 if base > 0.0 => f32::from_bits(base.to_bits() - 1),
                2 => f32::NAN,
                _ => base,
            };
            let (wild, moving, sot, seen) = (r.below(2) == 0, r.below(3) != 0, r.below(2) == 0, r.below(2) == 0);
            if !player_call_has_effect(wild, moving, sot, seen, d, spotting) {
                continue;
            }
            effects += 1;
            // The hook keeps a player unless `distance > reach` (a NaN distance is kept).
            assert!(d.is_nan() || d <= player_effect_dist(spotting), "d={d} spotting={spotting} wild={wild}");
            only_ten_missed += u32::from(d > PLAYER_EFFECT_MIN);
            only_spotting_missed += u32::from(d > spotting as f32);
        }
        assert!(effects > 50_000, "{effects}");
        assert!(only_ten_missed > 1_000, "{only_ten_missed}");
        assert!(only_spotting_missed > 1_000, "{only_spotting_missed}");
        assert_eq!(player_effect_dist(4), 10.0);
        assert_eq!(player_effect_dist(25), 25.0);
    }

    #[test]
    fn the_distance_matches_the_stock_formula_and_dropped_after_skips_kept_zombies() {
        assert_eq!(distance_to(0.0, 0.0, 3.0, 4.0), 5.0);
        assert_eq!(distance_to(10.5, 2.0, 0.5, 2.0), 10.0);
        // Snapshot: 0 Z 1 K 2 Z 3 Z(kept) 4 Z 5 K 6 Z
        let (zombies, kept) = ([0, 2, 3, 4, 6], [1, 3, 5]);
        assert_eq!(dropped_after(&zombies, &kept, None).collect::<Vec<_>>(), [0, 2, 4, 6]);
        assert_eq!(dropped_after(&zombies, &kept, Some(3)).collect::<Vec<_>>(), [4, 6]);
        assert_eq!(dropped_after(&zombies, &kept, Some(5)).collect::<Vec<_>>(), [6]);
        assert_eq!(dropped_after(&zombies, &kept, Some(6)).count(), 0);
        assert_eq!(dropped_after(&zombies, &[], None).collect::<Vec<_>>(), zombies);
    }

    #[derive(Clone, Copy)]
    enum Obj {
        /// A zombie the filter drops; `eligible`: stock would call `spotted` for it.
        Far { eligible: bool },
        /// Handed to the loop. `calls`: it reaches `spotted`; `sets_chr`: the call ends with
        /// `spottedChr` set to this object (a flee).
        Kept { zombie: bool, calls: bool, sets_chr: bool },
        /// Dropped, no call (other animals, vehicles).
        Other,
    }

    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
        fn below(&mut self, n: u64) -> u64 {
            self.next() % n
        }
        fn f(&mut self, lo: f32, hi: f32) -> f32 {
            lo + (self.below(1_000_000) as f32 / 1_000_000.0) * (hi - lo)
        }
    }

    /// The animal state the loop can change: `lastAlerted`, and `spottedChr` as an object index.
    type St = (f32, Option<usize>);

    /// One `spotted` call: the prefix, then the call's own effect.
    fn call(st: &mut St, m: f32, i: usize, sets_chr: bool) {
        st.1 = None;
        st.0 = decay(st.0, m);
        if sets_chr {
            st.1 = Some(i);
        }
    }

    fn stock(objs: &[Obj], st0: St, m: f32) -> St {
        let mut st = st0;
        for (i, o) in objs.iter().enumerate() {
            match *o {
                Obj::Far { eligible: true } => call(&mut st, m, i, false),
                Obj::Kept { calls: true, sets_chr, .. } => call(&mut st, m, i, sets_chr),
                _ => {}
            }
        }
        st
    }

    /// The hook's steps; `pre` / `post` switch the two `spottedChr` fixes (both on for the hook).
    fn filtered(objs: &[Obj], st0: St, m: f32, pre: bool, post: bool) -> St {
        let zombies: Vec<u32> = (0..objs.len() as u32)
            .filter(|&i| matches!(objs[i as usize], Obj::Far { .. } | Obj::Kept { zombie: true, .. }))
            .collect();
        let kept: Vec<u32> = (0..objs.len() as u32).filter(|&i| matches!(objs[i as usize], Obj::Kept { .. })).collect();
        let eligible = |i: u32| match objs[i as usize] {
            Obj::Far { eligible } => eligible,
            _ => panic!("asked about {i}, which the loop handles itself"),
        };
        let mut st = st0;
        if !settled(st.0) {
            return stock(objs, st0, m); // the hook hands such an animal the stock set
        }
        let any_dropped = dropped_after(&zombies, &kept, None).any(eligible);
        if any_dropped && pre {
            st.1 = None;
        }
        for &k in &kept {
            if let Obj::Kept { calls: true, sets_chr, .. } = objs[k as usize] {
                call(&mut st, m, k as usize, sets_chr);
            }
        }
        if any_dropped && post {
            if let Some(i) = st.1 {
                // With the clear before the loop, only a kept call can have set it (the hook counts
                // the other case as `chr_not_kept`); without it, a leftover object stays.
                let Some(at) = kept.iter().position(|&k| k as usize == i) else {
                    assert!(!pre, "set only by a kept call once cleared before the loop");
                    return st;
                };
                if dropped_after(&zombies, &kept, Some(kept[at])).any(eligible) {
                    st.1 = None;
                }
            }
        }
        st
    }

    #[test]
    fn the_filtered_loop_with_both_fixes_ends_where_the_full_stock_loop_does_and_without_either_it_does_not() {
        let mut r = Rng(0x9E37_79B9_7F4A_7C15);
        let (mut no_pre_wrong, mut no_post_wrong, mut drops_mattered) = (0, 0, 0);
        for _ in 0..20_000 {
            let n = 1 + r.below(60) as usize;
            let objs: Vec<Obj> = (0..n)
                .map(|_| match r.below(10) {
                    0..=5 => Obj::Far { eligible: r.below(4) != 0 },
                    6..=8 => Obj::Kept { zombie: r.below(2) == 0, calls: r.below(3) != 0, sets_chr: r.below(3) == 0 },
                    _ => Obj::Other,
                })
                .collect();
            let l0 = match r.below(6) {
                0 => f32::NAN,
                1 => -0.0,
                2 => r.f(0.0, 30.0),
                _ => 0.0,
            };
            let chr0 = (r.below(2) == 0).then_some(usize::MAX);
            let m = r.f(0.3, 2.5);
            let s = stock(&objs, (l0, chr0), m);
            let f = filtered(&objs, (l0, chr0), m, true, true);
            assert_eq!((s.0.to_bits(), s.1), (f.0.to_bits(), f.1), "n={n} l0={l0} chr0={chr0:?}");
            let bits = |st: St| (st.0.to_bits(), st.1);
            no_pre_wrong += usize::from(bits(filtered(&objs, (l0, chr0), m, false, true)) != bits(s));
            no_post_wrong += usize::from(bits(filtered(&objs, (l0, chr0), m, true, false)) != bits(s));
            let without_far: Vec<Obj> = objs.iter().map(|o| if let Obj::Far { .. } = o { Obj::Other } else { *o }).collect();
            drops_mattered += usize::from(bits(stock(&without_far, (l0, chr0), m)) != bits(s));
        }
        // Dropping the far zombies with no fix changes the outcome often, so the equality above is
        // not empty, and each of the two fixes is needed on its own.
        assert!(drops_mattered > 2_000, "{drops_mattered}");
        assert!(no_pre_wrong > 200, "{no_pre_wrong}");
        assert!(no_post_wrong > 200, "{no_post_wrong}");
    }
}
