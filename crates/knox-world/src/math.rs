//! Deterministic, platform-independent arithmetic and hashing.
//!
//! Avoids libm `sin`, `cos`, and `powf` in simulation hot paths so single-thread,
//! multi-thread, and saved-state runs agree bit-for-bit.

/// SplitMix64 / Murmur3-style bijective 64-bit mixer.
#[inline]
pub fn mix64(mut z: u64) -> u64 {
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// Uniform float in `[0.0, 1.0)` from top 24 bits of `z`.
#[inline]
pub fn unit_f32(z: u64) -> f32 {
    (z >> 40) as f32 * (1.0 / ((1u64 << 24) as f32))
}

/// Deterministic `2^x`: exact integer exponent shift times a degree-6 series for `2^f` on
/// `f` in `[-0.5, 0.5]` (truncation error below 1.3e-7 relative; measured max error in the
/// test `exp2_det_is_accurate_to_f32`). No platform `exp`, so every machine gets the same bits.
#[inline]
pub fn exp2_det(x: f32) -> f32 {
    if x.is_nan() || x <= -126.0 {
        return 0.0;
    }
    let x = x.min(126.0);
    let i = (x + 0.5).floor();
    let f = x - i;
    let p = 1.0
        + f * (std::f32::consts::LN_2 // = 0.693_147_2 in f32: the same bits
            + f * (0.240_226_5
                + f * (0.055_504_11 + f * (0.009_618_129 + f * (0.001_333_355_8 + f * 0.000_154_035_3)))));
    let bits = (((i as i32) + 127) as u32) << 23;
    p * f32::from_bits(bits)
}

/// Deterministic `10^(-db / 20)` = `2^(-db * log2(10)/20)`.
#[inline]
pub fn db_attenuation(db: f32) -> f32 {
    exp2_det(-db * 0.166_096_4)
}

/// Deterministic `(sin, cos)` for `rad` in radians via range-reduced minimax polynomial.
#[inline]
pub fn sin_cos_det(rad: f32) -> (f32, f32) {
    const INV_TAU: f32 = 1.0 / core::f32::consts::TAU;
    const PI: f32 = core::f32::consts::PI;
    const FRAC_PI_2: f32 = core::f32::consts::FRAC_PI_2;
    let turns = (rad * INV_TAU + 0.5).floor();
    let angle = (rad - turns * core::f32::consts::TAU).clamp(-PI, PI);
    let sin_poly = |mut a: f32| -> f32 {
        let sign = if a < 0.0 {
            a = -a;
            -1.0
        } else {
            1.0
        };
        if a > FRAC_PI_2 {
            a = PI - a;
        }
        let a2 = a * a;
        sign * a * (1.0 + a2 * (-0.166_666_67 + a2 * (0.008_333_331 + a2 * -0.000_198_408_74)))
    };
    let s = sin_poly(angle);
    let mut c_arg = angle + FRAC_PI_2;
    if c_arg > PI {
        c_arg -= core::f32::consts::TAU;
    }
    let c = sin_poly(c_arg);
    (s, c)
}

#[inline]
pub fn length2(dx: f32, dy: f32) -> f32 {
    (dx * dx + dy * dy).sqrt()
}

const CRC32_TABLE: [u32; 256] = {
    let mut table = [0u32; 256];
    let mut i = 0usize;
    while i < 256 {
        let mut c = i as u32;
        let mut bit = 0;
        while bit < 8 {
            c = if c & 1 != 0 {
                0xEDB8_8320 ^ (c >> 1)
            } else {
                c >> 1
            };
            bit += 1;
        }
        table[i] = c;
        i += 1;
    }
    table
};

/// Fast table-driven IEEE CRC32 for snapshot and packet integrity.
#[inline]
pub fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in bytes {
        let idx = ((crc ^ (b as u32)) & 0xFF) as usize;
        crc = (crc >> 8) ^ CRC32_TABLE[idx];
    }
    !crc
}

/// Pure-Rust FIPS 180-4 SHA-256 (used for snapshots, world caches, and ferric manifests).
pub fn sha256(data: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
        0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
        0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
        0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
        0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
        0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
        0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a,
        0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
    ];
    let process_block = |h: &mut [u32; 8], block: &[u8; 64]| {
        let mut w = [0u32; 64];
        for (i, wi) in w.iter_mut().enumerate().take(16) {
            let j = i * 4;
            *wi = u32::from_be_bytes([block[j], block[j + 1], block[j + 2], block[j + 3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = *h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh.wrapping_add(s1).wrapping_add(ch).wrapping_add(K[i]).wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        for (dst, src) in h.iter_mut().zip([a, b, c, d, e, f, g, hh]) {
            *dst = dst.wrapping_add(src);
        }
    };

    let mut chunks = data.chunks_exact(64);
    for chunk in &mut chunks {
        let mut blk = [0u8; 64];
        blk.copy_from_slice(chunk);
        process_block(&mut h, &blk);
    }
    let rem = chunks.remainder();
    let mut tail = [0u8; 128];
    tail[..rem.len()].copy_from_slice(rem);
    tail[rem.len()] = 0x80;
    let total_bits = (data.len() as u64).wrapping_mul(8);
    let blocks = if rem.len() < 56 { 1 } else { 2 };
    tail[blocks * 64 - 8..blocks * 64].copy_from_slice(&total_bits.to_be_bytes());
    for b in 0..blocks {
        let mut blk = [0u8; 64];
        blk.copy_from_slice(&tail[b * 64..(b + 1) * 64]);
        process_block(&mut h, &blk);
    }
    let mut out = [0u8; 32];
    for (i, word) in h.iter().enumerate() {
        out[i * 4..(i + 1) * 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}
