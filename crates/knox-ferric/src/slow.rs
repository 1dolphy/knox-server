//! The slowest measured ticks, and what was different in them.
//!
//! The probe's medians say where a typical tick goes; the p99 says how bad the worst ones are,
//! not why. For the slowest ticks (by world update), every per-tick series the bridge keeps
//! (profiled methods, hook costs) is compared with its own median: a series whose values in the
//! slow ticks are far above its median is what grew in them. A spike none of the series explains
//! happened outside them (garbage collection, a safepoint, another process): `mmo_probe.sh` then
//! looks for it in the JVM's GC and safepoint log, by the slow ticks' wall-clock times.
#![forbid(unsafe_code)]

/// Indices of the `k` largest values in `v`, largest first; equal values keep tick order.
pub fn slowest(v: &[u64], k: usize) -> Vec<usize> {
    let mut idx: Vec<usize> = (0..v.len()).collect();
    idx.sort_by(|&a, &b| v[b].cmp(&v[a]).then(a.cmp(&b)));
    idx.truncate(k);
    idx
}

/// How many slow ticks to look at: 1% of the ticks, at least 3 (fewer only if there are fewer).
pub fn slow_count(ticks: usize) -> usize {
    (ticks / 100).max(3).min(ticks)
}

/// The median of `v` (the upper one for an even count), 0 for an empty slice.
pub fn median(v: &[u64]) -> u64 {
    let mut s = v.to_vec();
    s.sort_unstable();
    s.get(s.len() / 2).copied().unwrap_or(0)
}

/// One series in the slow ticks: its mean there minus its median over all ticks.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Excess<'a> {
    pub name: &'a str,
    pub excess: i64,
    pub median: u64,
    pub slow_mean: u64,
}

/// For every series long enough to cover all of `slow`: its mean over the `slow` ticks against
/// its median, largest excess first (ties by name).
pub fn excess<'a>(series: &[(&'a str, &[u64])], slow: &[usize]) -> Vec<Excess<'a>> {
    let mut out = Vec::new();
    if slow.is_empty() {
        return out;
    }
    for &(name, v) in series {
        if slow.iter().any(|&t| t >= v.len()) {
            continue;
        }
        let median = median(v);
        let slow_mean = slow.iter().map(|&t| v[t]).sum::<u64>() / slow.len() as u64;
        out.push(Excess { name, excess: slow_mean as i64 - median as i64, median, slow_mean });
    }
    out.sort_by(|a, b| b.excess.cmp(&a.excess).then(a.name.cmp(b.name)));
    out
}

/// For one tick `t`: the `n` series furthest above their own median in it, largest first.
pub fn top_in_tick<'a>(series: &[(&'a str, &[u64])], t: usize, n: usize) -> Vec<(&'a str, i64)> {
    let mut v: Vec<(&'a str, i64)> = series
        .iter()
        .filter(|(_, s)| t < s.len())
        .map(|&(name, s)| (name, s[t] as i64 - median(s) as i64))
        .collect();
    v.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
    v.truncate(n);
    v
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
    }

    #[test]
    fn slowest_orders_by_value_then_tick() {
        assert_eq!(slowest(&[5, 9, 1, 9, 7], 3), vec![1, 3, 4]);
        assert_eq!(slowest(&[1, 2], 5), vec![1, 0]);
        assert_eq!(slow_count(300), 3);
        assert_eq!(slow_count(1000), 10);
        assert_eq!(slow_count(2), 2);
        assert_eq!(median(&[3, 1, 2, 10]), 3);
        assert_eq!(median(&[]), 0);
    }

    /// 300 ticks of noise in four series; in three ticks one series ("spiky") jumps by 40 ms
    /// and the world update with it. The breakdown must name it first, with about that excess.
    /// Control: the same jump moved to three other ticks (so it is not what made the slow ticks
    /// slow) must not be named first.
    #[test]
    fn the_series_that_grew_in_the_slow_ticks_is_named_first() {
        let mut r = Rng(0x9E37_79B9_7F4A_7C15);
        let n = 300;
        let mut base: Vec<Vec<u64>> = (0..4).map(|_| (0..n).map(|_| 1_000_000 + r.next() % 2_000_000).collect()).collect();
        let spikes = [40usize, 150, 260];
        let elsewhere = [10usize, 100, 200];
        let build = |series: &mut Vec<Vec<u64>>, at: &[usize]| {
            for &t in at {
                series[2][t] += 40_000_000;
            }
        };
        let mut moved = base.clone();
        build(&mut base, &spikes[..]);
        build(&mut moved, &elsewhere[..]);
        let mut update: Vec<u64> = (0..n).map(|t| (0..4).map(|k| base[k][t]).sum::<u64>() + r.next() % 3_000_000).collect();
        // The slow ticks are the spiky ones, plus some noise elsewhere.
        update[77] += 1_000_000;
        let slow = slowest(&update, slow_count(n));
        let mut sorted = slow.clone();
        sorted.sort_unstable();
        assert_eq!(sorted, spikes.to_vec());
        let names = ["a", "b", "spiky", "d"];
        let series: Vec<(&str, &[u64])> = names.iter().zip(&base).map(|(n, v)| (*n, v.as_slice())).collect();
        let e = excess(&series, &slow);
        assert_eq!(e[0].name, "spiky");
        assert!((e[0].excess - 40_000_000).abs() < 2_000_000, "{:?}", e[0]);
        assert!(e[1].excess.abs() < 2_000_000, "{:?}", e[1]);
        for &t in &slow {
            assert_eq!(top_in_tick(&series, t, 2)[0].0, "spiky");
        }
        // Control: the jump in other ticks than the slow ones.
        let series: Vec<(&str, &[u64])> = names.iter().zip(&moved).map(|(n, v)| (*n, v.as_slice())).collect();
        let e = excess(&series, &slow);
        let spiky = e.iter().find(|x| x.name == "spiky").unwrap();
        assert!(spiky.excess.abs() < 2_000_000, "{spiky:?}");
        // A series too short to cover the slow ticks is left out rather than read past its end.
        let short = [1u64; 10];
        assert!(excess(&[("short", &short[..])], &slow).is_empty());
    }
}
