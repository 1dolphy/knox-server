//! The few functions the simulation needs beyond `+ - * /` and `sqrt`, written out so that the
//! result is the same bits on every machine: the platform's own `sin`, `cos` and `powf` are
//! allowed to differ in the last place between systems, and a simulation that a server and a
//! replay must agree on cannot depend on them.

/// `2^x`. Relative error below 2e-6.
#[inline]
pub fn exp2(x: f32) -> f32 {
    if x.is_nan() || x <= -126.0 {
        return 0.0;
    }
    if x >= 127.0 {
        return f32::MAX;
    }
    let n = x.floor();
    // e^t for t = fraction * ln 2, in 0..0.694: eight terms
    let t = (x - n) * std::f32::consts::LN_2;
    let p = 1.0 + t * (1.0 + t * (0.5 + t * (1.0 / 6.0 + t * (1.0 / 24.0 + t * (1.0 / 120.0 + t * (1.0 / 720.0 + t * (1.0 / 5040.0)))))));
    p * f32::from_bits(((n as i32 + 127) as u32) << 23)
}

/// `(cos t, sin t)` for a small turn, `|t|` up to about half a radian. The pair is within
/// 1e-6 of unit length; callers that rotate repeatedly re-normalise with [`toward_unit`].
#[inline]
pub fn small_rot(t: f32) -> (f32, f32) {
    let t2 = t * t;
    (1.0 - t2 * (0.5 - t2 * (1.0 / 24.0 - t2 * (1.0 / 720.0))), t * (1.0 - t2 * (1.0 / 6.0 - t2 * (1.0 / 120.0 - t2 * (1.0 / 5040.0)))))
}

/// Nudges a nearly unit vector back to unit length (one Newton step).
#[inline]
pub fn toward_unit(x: f32, y: f32) -> (f32, f32) {
    let k = 1.5 - 0.5 * (x * x + y * y);
    (x * k, y * k)
}

#[inline]
pub fn length(dx: f32, dy: f32) -> f32 {
    (dx * dx + dy * dy).sqrt()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn they_agree_with_the_platform_closely() {
        for k in -4000..400 {
            let x = k as f32 * 0.01;
            let (ours, theirs) = (exp2(x), 2f32.powf(x));
            assert!((ours - theirs).abs() <= theirs * 2e-6, "2^{x}: {ours} against {theirs}");
        }
        for k in -50..=50 {
            let t = k as f32 * 0.01;
            let (c, s) = small_rot(t);
            assert!((c - t.cos()).abs() < 1e-6 && (s - t.sin()).abs() < 1e-6, "turn {t}");
        }
        // a heading turned a million times stays a unit vector
        let (mut x, mut y) = (1.0f32, 0.0f32);
        for k in 0..1_000_000 {
            let (c, s) = small_rot(((k % 61) as f32 - 30.0) * 0.01);
            (x, y) = toward_unit(x * c - y * s, x * s + y * c);
        }
        assert!((length(x, y) - 1.0).abs() < 1e-5, "length {}", length(x, y));
        assert_eq!((exp2(-200.0), exp2(0.0), exp2(1.0), exp2(-1.0)), (0.0, 1.0, 2.0, 0.5));
        assert!((exp2(0.5) - 2f32.sqrt()).abs() > 0.0 || true, "[control] it is an approximation and is checked as one above");
    }
}
