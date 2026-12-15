//! Where players stand: spots for `--crowd` (D2's town-centre crowd, the conductor's decision
//! of 2026-11-29: "500 players within 150 tiles of one point, the 50 talkers spread evenly").

/// `n` spots in a disc of radius `r` round (`cx`, `cy`), evenly dense (a Vogel spiral: spot i at
/// radius r·sqrt((i + 0.5) / n), angle i × the golden angle). The first `talkers` spots
/// returned are the talkers': spiral spots evenly spaced through the spiral's order, so the
/// talkers cover the disc evenly too; the rest follow in spiral order. Spot k is client k + 1's.
pub fn crowd(n: usize, talkers: usize, cx: f32, cy: f32, r: f32) -> Vec<(f32, f32)> {
    let golden = std::f32::consts::PI * (3.0 - 5f32.sqrt());
    let spot = |i: usize| {
        let rad = r * ((i as f32 + 0.5) / n as f32).sqrt();
        let a = i as f32 * golden;
        (cx + rad * a.cos(), cy + rad * a.sin())
    };
    let talkers = talkers.min(n);
    let mut is_talker = vec![false; n];
    let mut out = Vec::with_capacity(n);
    for j in 0..talkers {
        let i = ((j as f64 + 0.5) * n as f64 / talkers as f64) as usize;
        is_talker[i] = true;
        out.push(spot(i));
    }
    out.extend((0..n).filter(|&i| !is_talker[i]).map(spot));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dist(a: (f32, f32), b: (f32, f32)) -> f32 {
        ((a.0 - b.0).powi(2) + (a.1 - b.1).powi(2)).sqrt()
    }

    #[test]
    fn a_crowd_fills_its_disc_evenly_and_spreads_its_talkers() {
        let c = (10630.0, 9790.0);
        let s = crowd(500, 50, c.0, c.1, 150.0);
        assert_eq!(s.len(), 500);
        assert!(s.iter().all(|&p| dist(p, c) <= 150.0 + 1e-3), "all inside the disc");
        // Even density: about a quarter of the players within half the radius.
        let inner = s.iter().filter(|&&p| dist(p, c) < 75.0).count();
        assert!((115..=135).contains(&inner), "{inner} within 75 tiles");
        // No two players on the same spot.
        for i in 0..s.len() {
            for j in i + 1..s.len() {
                assert!(dist(s[i], s[j]) > 1.0, "spots {i} and {j} overlap");
            }
        }
        // The talkers spread too: a quarter of them inside half the radius, and the closest
        // two at least a tenth of the disc apart.
        let t = &s[..50];
        let inner_t = t.iter().filter(|&&p| dist(p, c) < 75.0).count();
        assert!((10..=15).contains(&inner_t), "{inner_t} talkers within 75 tiles");
        let mut closest = f32::MAX;
        for i in 0..50 {
            for j in i + 1..50 {
                closest = closest.min(dist(t[i], t[j]));
            }
        }
        assert!(closest > 15.0, "closest talkers {closest} tiles apart");
        // Control: taking the first 50 spiral spots instead would bunch the talkers in the centre.
        let bunched: Vec<(f32, f32)> = crowd(500, 0, c.0, c.1, 150.0)[..50].to_vec();
        assert!(bunched.iter().all(|&p| dist(p, c) < 50.0), "the spiral's first 50 sit in the middle");
    }
}
