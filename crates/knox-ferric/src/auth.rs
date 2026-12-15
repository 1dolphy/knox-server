//! Which connections could own each zombie this tick: the candidates the ownership filter
//! (`auth_hook.rs`, `java/knox/ferric/AuthRedirect.java`) hands the stock decision.
//!
//! The stock `NetworkZombieManager.updateAuth(zombie)` (42.22.2) looks at a connection's players
//! only through `IsoPlayer.getRelevantAndDistance(zx, zy, r)` with `r = getRelevantRange() - 2`.
//! That is finite only when `|px - zx| <= r * 8` and `|py - zy| <= r * 8`, in `f32`. A
//! connection none of whose players passes contributes nothing to the decision. So for every
//! zombie this keeps the connections with a player that passes the same test, with `margin`
//! tiles added to the box (0 gives exactly the stock set), in ascending list order. That is the
//! order the stock loop visits them in. A negative margin shrinks the boxes: the negative
//! control, which must then miss connections the stock test accepts.
#![forbid(unsafe_code)]

/// Reused buffers for [`build`].
#[derive(Default)]
pub struct Scratch {
    /// Players that can pass the test, sorted by x: (x, y, half side of the box, connection).
    players: Vec<(f32, f32, f32, u32)>,
    /// Per connection: 1 + the last zombie it was taken for.
    stamp: Vec<u32>,
    tmp: Vec<i32>,
}

/// The result: zombie `j`'s candidates are `cand[start[j] as usize .. start[j + 1] as usize]`.
#[derive(Default)]
pub struct Candidates {
    pub start: Vec<i32>,
    pub cand: Vec<i32>,
}

/// How far past the widest box the x window reaches, so `f32` rounding in the window bounds
/// can only add players to the exact test, never drop one.
const WINDOW_SLACK: f32 = 1.0;

/// For `zxy.len() / 2` zombies (`zxy[2j], zxy[2j + 1]`) and `pxy.len() / 2` players
/// (`pxy[2k], pxy[2k + 1]`; `pinfo[2k]` the player's connection index, `pinfo[2k + 1]` that
/// connection's relevant range), fills `out` with every zombie's candidate connections among
/// `0 .. conns`. Players with a connection index outside that range or a non-finite position
/// are left out (the stock test fails for a NaN or infinite position too).
pub fn build(zxy: &[f32], pxy: &[f32], pinfo: &[i32], conns: usize, margin: f32, s: &mut Scratch, out: &mut Candidates) {
    let nz = zxy.len() / 2;
    let np = (pxy.len() / 2).min(pinfo.len() / 2);
    s.players.clear();
    let mut hmax = f32::NEG_INFINITY;
    for k in 0..np {
        let (px, py) = (pxy[2 * k], pxy[2 * k + 1]);
        let (c, range) = (pinfo[2 * k], pinfo[2 * k + 1]);
        let half = (range - 2) as f32 * 8.0 + margin;
        if c < 0 || c as usize >= conns || !px.is_finite() || !py.is_finite() || half.is_nan() || half < 0.0 {
            continue;
        }
        hmax = hmax.max(half);
        s.players.push((px, py, half, c as u32));
    }
    s.players.sort_by(|a, b| a.0.total_cmp(&b.0));
    s.stamp.clear();
    s.stamp.resize(conns, 0);
    out.start.clear();
    out.cand.clear();
    out.start.reserve(nz + 1);
    let reach = hmax + WINDOW_SLACK;
    for j in 0..nz {
        out.start.push(out.cand.len() as i32);
        let (zx, zy) = (zxy[2 * j], zxy[2 * j + 1]);
        if s.players.is_empty() || !zx.is_finite() || !zy.is_finite() {
            continue;
        }
        let from = s.players.partition_point(|p| p.0 < zx - reach);
        s.tmp.clear();
        let tag = j as u32 + 1;
        for &(px, py, half, c) in &s.players[from..] {
            if px > zx + reach {
                break;
            }
            if (px - zx).abs() <= half && (py - zy).abs() <= half && s.stamp[c as usize] != tag {
                s.stamp[c as usize] = tag;
                s.tmp.push(c as i32);
            }
        }
        s.tmp.sort_unstable();
        out.cand.extend_from_slice(&s.tmp);
    }
    out.start.push(out.cand.len() as i32);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The stock relevance test, `IsoPlayer.getRelevantAndDistance(zx, zy, range - 2)` is finite
    /// (42.22.2: `|getX() - x| <= r * 8.0f && |getY() - y| <= r * 8.0f`).
    fn stock_relevant(px: f32, py: f32, range: i32, zx: f32, zy: f32) -> bool {
        let r = (range - 2) as f32 * 8.0;
        (px - zx).abs() <= r && (py - zy).abs() <= r
    }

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

    /// The stock set for zombie (zx, zy): connections with a player passing the stock test.
    fn brute(zx: f32, zy: f32, pxy: &[f32], pinfo: &[i32], conns: usize) -> Vec<i32> {
        let mut v: Vec<i32> = (0..pxy.len() / 2)
            .filter(|&k| {
                let c = pinfo[2 * k];
                c >= 0 && (c as usize) < conns && stock_relevant(pxy[2 * k], pxy[2 * k + 1], pinfo[2 * k + 1], zx, zy)
            })
            .map(|k| pinfo[2 * k])
            .collect();
        v.sort_unstable();
        v.dedup();
        v
    }

    struct World {
        zxy: Vec<f32>,
        pxy: Vec<f32>,
        pinfo: Vec<i32>,
        conns: usize,
    }

    /// Players clustered around a few spots at world coordinates near `base` (large ones stress
    /// `f32` rounding), up to four per connection, ranges 0..12. Half the zombies sit on or right
    /// next to a box edge.
    fn world(r: &mut Rng, base: f32) -> World {
        let conns = 1 + (r.next() % 60) as usize;
        let spots: Vec<(f32, f32)> = (0..1 + r.next() % 5).map(|_| (base + r.f(0.0, 400.0), base + r.f(0.0, 400.0))).collect();
        let (mut pxy, mut pinfo) = (Vec::new(), Vec::new());
        for c in 0..conns {
            let range = (r.next() % 12) as i32;
            for _ in 0..1 + r.next() % 4 {
                let (sx, sy) = spots[(r.next() % spots.len() as u64) as usize];
                pxy.extend([sx + r.f(-80.0, 80.0), sy + r.f(-80.0, 80.0)]);
                pinfo.extend([c as i32, range]);
            }
        }
        let mut zxy = Vec::new();
        for _ in 0..200 {
            if r.next() % 2 == 0 && !pxy.is_empty() {
                let k = (r.next() % (pxy.len() as u64 / 2)) as usize;
                let half = (pinfo[2 * k + 1] - 2) as f32 * 8.0;
                let sign = if r.next() % 2 == 0 { 1.0 } else { -1.0 };
                let nudge = [0.0, f32::EPSILON * base, -f32::EPSILON * base, 0.01, -0.01][(r.next() % 5) as usize];
                zxy.extend([pxy[2 * k] + sign * half + nudge, pxy[2 * k + 1] + r.f(-half.abs(), half.abs())]);
            } else {
                let (sx, sy) = spots[(r.next() % spots.len() as u64) as usize];
                zxy.extend([sx + r.f(-150.0, 150.0), sy + r.f(-150.0, 150.0)]);
            }
        }
        World { zxy, pxy, pinfo, conns }
    }

    fn cands(c: &Candidates, j: usize) -> &[i32] {
        &c.cand[c.start[j] as usize..c.start[j + 1] as usize]
    }

    /// Margin 0 gives exactly the stock set, ascending, for every zombie; margin 1 a superset,
    /// still ascending without repeats. Worlds near 0, 10 000 and 19 000 (rounding at real map
    /// coordinates), with zombies placed on box edges.
    #[test]
    fn margin_zero_is_the_stock_set_and_a_margin_only_adds() {
        let mut r = Rng(0x2545_F491_4F6C_DD1D);
        let (mut s, mut out, mut wide) = (Scratch::default(), Candidates::default(), Candidates::default());
        let mut nonempty = 0;
        let mut extra = 0;
        for &base in &[0.0f32, 10_000.0, 19_000.0] {
            for _ in 0..60 {
                let w = world(&mut r, base);
                build(&w.zxy, &w.pxy, &w.pinfo, w.conns, 0.0, &mut s, &mut out);
                build(&w.zxy, &w.pxy, &w.pinfo, w.conns, 1.0, &mut s, &mut wide);
                assert_eq!(out.start.len(), w.zxy.len() / 2 + 1);
                for j in 0..w.zxy.len() / 2 {
                    let want = brute(w.zxy[2 * j], w.zxy[2 * j + 1], &w.pxy, &w.pinfo, w.conns);
                    assert_eq!(cands(&out, j), want.as_slice(), "base {base} zombie {j}");
                    let got = cands(&wide, j);
                    assert!(got.windows(2).all(|p| p[0] < p[1]), "ascending, no repeats: {got:?}");
                    assert!(want.iter().all(|c| got.contains(c)), "margin 1 dropped one: {want:?} vs {got:?}");
                    nonempty += !want.is_empty() as usize;
                    extra += got.len() - want.len();
                }
            }
        }
        assert!(nonempty > 1000, "worlds too sparse to test anything: {nonempty}");
        assert!(extra > 0, "margin 1 never added a connection: the superset case is untested");
    }

    /// Negative control: boxes shrunk by 4 tiles must miss connections the stock test accepts.
    #[test]
    fn a_shrunk_box_misses_stock_candidates() {
        let mut r = Rng(0x9E37_79B9_7F4A_7C15);
        let (mut s, mut out) = (Scratch::default(), Candidates::default());
        let mut missed = 0;
        for _ in 0..30 {
            let w = world(&mut r, 5_000.0);
            build(&w.zxy, &w.pxy, &w.pinfo, w.conns, -4.0, &mut s, &mut out);
            for j in 0..w.zxy.len() / 2 {
                let want = brute(w.zxy[2 * j], w.zxy[2 * j + 1], &w.pxy, &w.pinfo, w.conns);
                missed += want.iter().filter(|c| !cands(&out, j).contains(c)).count();
            }
        }
        assert!(missed > 100, "shrunk boxes missed only {missed}");
    }

    #[test]
    fn odd_inputs() {
        let (mut s, mut out) = (Scratch::default(), Candidates::default());
        // Two players of connection 3 near the zombie: one entry. A NaN and an infinite player,
        // a connection index out of range, and range 1 (a negative box): none.
        let pxy = [10.0, 10.0, 11.0, 11.0, f32::NAN, 10.0, f32::INFINITY, 10.0, 10.0, 10.0, 10.0, 10.0];
        let pinfo = [3, 6, 3, 6, 1, 6, 2, 6, 9, 6, 0, 1];
        build(&[12.0, 12.0, f32::NAN, 5.0, 1000.0, 1000.0], &pxy, &pinfo, 4, 0.0, &mut s, &mut out);
        assert_eq!(out.start, vec![0, 1, 1, 1]);
        assert_eq!(out.cand, vec![3]);
        // Range 2: a box of half side 0, so only the exact position.
        build(&[5.0, 5.0, 5.0, 5.5], &[5.0, 5.0], &[0, 2], 1, 0.0, &mut s, &mut out);
        assert_eq!(out.start, vec![0, 1, 1]);
        // No players, no zombies.
        build(&[1.0, 1.0], &[], &[], 0, 0.0, &mut s, &mut out);
        assert_eq!((out.start.as_slice(), out.cand.len()), (&[0, 0][..], 0));
        build(&[], &pxy, &pinfo, 4, 0.0, &mut s, &mut out);
        assert_eq!(out.start, vec![0]);
        assert!(stock_relevant(0.0, 0.0, 8, 48.0, -48.0) && !stock_relevant(0.0, 0.0, 8, 48.01, 0.0));
    }
}
