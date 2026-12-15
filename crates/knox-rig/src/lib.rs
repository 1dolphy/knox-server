//! `knox-rig`: Clean-room bit-exact Oracle Rig & verified Project Zomboid 42.22.2 wire/math
//! primitives (`#![forbid(unsafe_code)]`, zero external dependencies).
//!
//! Every primitive in [`pz`] is scored bit-for-bit against the real signed `projectzomboid.jar`
//! via `oracle/vanilla-adapter/VanillaAdapter.java` and committed SHA-256 expected hashes under
//! `expected/42.22.2/hashes.json`.

#![forbid(unsafe_code)]

use std::collections::BTreeMap;

/// Clean-room PZ 42.22.2 protocol, math, hash, flag, relevance, and wire codecs verified by the rig.
pub mod pz {
    /// `PZMath.fastfloor(float)` — exact bit-for-bit match.
    #[inline]
    pub fn fastfloor(f: f32) -> i32 {
        let i = f as i32;
        if f < i as f32 { i.wrapping_sub(1) } else { i }
    }

    /// `PZMath.clamp(float, float, float)`.
    #[inline]
    pub fn clamp_f32(val: f32, min: f32, max: f32) -> f32 {
        if val < min {
            min
        } else if val > max {
            max
        } else {
            val
        }
    }

    /// `PZMath.lerp(float, float, float)` — `src + (dest - src) * alpha`.
    #[inline]
    pub fn lerp_f32(src: f32, dest: f32, alpha: f32) -> f32 {
        src + (dest - src) * alpha
    }

    /// `PZMath.frac(float)` — `val - (float) fastfloor(val)` (matches PZMath.floor's `-0.0f` sign bit).
    #[inline]
    pub fn frac_f32(val: f32) -> f32 {
        val - (fastfloor(val) as f32)
    }

    /// `PZMath.wrap(float, float)`.
    #[inline]
    pub fn wrap_f32(val: f32, range: f32) -> f32 {
        if range <= 0.0 {
            return 0.0;
        }
        if val < 0.0 {
            let multiple = (-val) / range;
            let remainder = 1.0 - frac_f32(multiple);
            remainder * range
        } else {
            let multiple = val / range;
            let remainder = frac_f32(multiple);
            remainder * range
        }
    }

    /// `PZMath.wrap(float, float, float)`.
    #[inline]
    pub fn wrap_range_f32(val: f32, min_val: f32, max_val: f32) -> f32 {
        let hi = max_val.max(min_val);
        let lo = max_val.min(min_val);
        let span = hi - lo;
        lo + wrap_f32(val - lo, span)
    }

    /// `PZHash.fnv_32_init()`.
    pub const FNV1_32_INIT: i32 = -2128831035;
    /// `PZHash.FNV1_PRIME_32`.
    pub const FNV1_32_PRIME: i32 = 16777619;
    /// `PZHash.FNV1_64_INIT`.
    pub const FNV1_64_INIT: i64 = -3750763034362895579;
    /// `PZHash.FNV1_PRIME_64`.
    pub const FNV1_64_PRIME: i64 = 1099511628211;

    /// `PZHash.fnv_32_hash(int, int)`.
    #[inline]
    pub fn fnv_32_hash(hash: i32, val: i32) -> i32 {
        (hash ^ val).wrapping_mul(FNV1_32_PRIME)
    }

    /// `PZHash.fnv_32(byte[])`.
    pub fn fnv_32_bytes(data: &[u8]) -> i32 {
        let mut h = FNV1_32_INIT;
        for &b in data {
            h = (h ^ (b as i32)).wrapping_mul(FNV1_32_PRIME);
        }
        h
    }

    /// `PZHash.fnv_64(byte[])`.
    pub fn fnv_64_bytes(data: &[u8]) -> i64 {
        let mut h = FNV1_64_INIT;
        for &b in data {
            h = (h ^ (b as i64)).wrapping_mul(FNV1_64_PRIME);
        }
        h
    }

    /// `NetworkZombieVariables.Flag` count and bit masks (ordinal `0..14`).
    pub const ZOMBIE_FLAG_COUNT: usize = 14;
    pub const ZOMBIE_FLAG_IS_FAKE_DEAD: u16 = 1 << 0;
    pub const ZOMBIE_FLAG_IS_LUNGER: u16 = 1 << 1;
    pub const ZOMBIE_FLAG_IS_RUNNING: u16 = 1 << 2;
    pub const ZOMBIE_FLAG_IS_CRAWLING: u16 = 1 << 3;
    pub const ZOMBIE_FLAG_IS_SIT_AGAINST_WALL: u16 = 1 << 4;
    pub const ZOMBIE_FLAG_IS_REANIMATED_PLAYER: u16 = 1 << 5;
    pub const ZOMBIE_FLAG_IS_ON_FIRE: u16 = 1 << 6;
    pub const ZOMBIE_FLAG_IS_USELESS: u16 = 1 << 7;
    pub const ZOMBIE_FLAG_IS_ON_FLOOR: u16 = 1 << 8;
    pub const ZOMBIE_FLAG_IS_REANIMATED_GRAPPLE: u16 = 1 << 9;
    pub const ZOMBIE_FLAG_IS_CAN_WALK: u16 = 1 << 10;
    pub const ZOMBIE_FLAG_IS_SKELETON: u16 = 1 << 11;
    pub const ZOMBIE_FLAG_IS_FALL_ON_FRONT: u16 = 1 << 12;
    pub const ZOMBIE_FLAG_IS_ANIM_RECORDING: u16 = 1 << 13;

    /// `IsoZombie.getSpeedTypeFromWalkType(String)`.
    pub fn speed_type_from_walk_type(walk_type: Option<&str>) -> i32 {
        let Some(s) = walk_type else {
            return 2;
        };
        if s.trim().is_empty() {
            return 2;
        }
        if s.starts_with("sprint") {
            1
        } else if s.starts_with("slow") {
            3
        } else {
            2
        }
    }

    /// `NetworkVariables.WalkType` wire strings in ordinal order (42.22.2).
    pub const WALK_TYPE_WIRE_STRINGS: [&str; 13] = [
        "1", "2", "3", "4", "5", "sprint1", "sprint2", "sprint3", "sprint4", "sprint5", "slow1",
        "slow2", "slow3",
    ];

    /// `NetworkZombiePacker.getZombieData` relevance range: `(relevantRange - 2) * 10`.
    #[inline]
    pub fn zombie_range(relevant_range: i8) -> f32 {
        ((i32::from(relevant_range) - 2).wrapping_mul(10)) as f32
    }

    /// `UdpConnection.RelevantTo` `connectArea` tile box `[x0, x1) x [y0, y1)`.
    #[inline]
    pub fn connect_box(cx: f32, cy: f32, cz: f32) -> (i32, i32, i32, i32) {
        let z = cz as i32;
        let half = (z / 2) as f32;
        let x0 = fastfloor(cx - half).wrapping_mul(8);
        let y0 = fastfloor(cy - half).wrapping_mul(8);
        let span = z.wrapping_mul(8);
        (x0, x0.wrapping_add(span), y0, y0.wrapping_add(span))
    }

    /// Stock `IsoObjectID.allocateID()` step (i16 wrap skipping `-1`).
    #[inline]
    pub fn stock_next_id(cur: i16) -> i16 {
        let mut next = cur.wrapping_add(1);
        if next == -1 {
            next = next.wrapping_add(1);
        }
        next
    }

    /// Bit-exact Project Zomboid 42.22.2 `ZombiePacket` wire representation.
    #[derive(Clone, Debug, PartialEq)]
    pub struct ZombiePacket {
        pub id: i16,
        pub update: u8,
        pub x: f32,
        pub y: f32,
        pub z: i8,
        pub outfit_id: i32,
        pub health: i16,
        pub walk_type_ordinal: u8,
        pub boolean_variables: i16,
        pub target: i16,
        pub time_since_seen_flesh: i16,
        pub sm_param_target_angle: i16,
        pub dir_angle_rads: f32,
        pub speed_mod: i16,
        pub prediction_type: i8,
        pub real_x: f32,
        pub real_y: f32,
        pub real_z: i8,
        pub real_state_ordinal: u8,
        pub reanimated_body_id: i16,
        pub reanimated_body_type_index: u8,
        pub pfb_goal_ordinal: u8,
        pub grappled_by_id: i16,
        pub shared_grapple_type: String,
        pub skin_texture_index: i32,
    }

    impl Default for ZombiePacket {
        fn default() -> Self {
            Self {
                id: 0,
                update: 0,
                x: 0.0,
                y: 0.0,
                z: 0,
                outfit_id: 0,
                health: 1000,
                walk_type_ordinal: 0,
                boolean_variables: 0,
                target: -1,
                time_since_seen_flesh: 0,
                sm_param_target_angle: 0,
                dir_angle_rads: 0.0,
                speed_mod: 1000,
                prediction_type: 0,
                real_x: 0.0,
                real_y: 0.0,
                real_z: 0,
                real_state_ordinal: 0,
                reanimated_body_id: -1,
                reanimated_body_type_index: 4, // ObjectIDType.DeadBody.index
                pfb_goal_ordinal: 0,           // PathFindBehavior2.Goal.None
                grappled_by_id: -1,
                shared_grapple_type: String::new(),
                skin_texture_index: 0,
            }
        }
    }

    impl ZombiePacket {
        /// Encodes this packet using the exact big-endian PZ 42.22.2 `ZombiePacket.write` format.
        pub fn write(&self, out: &mut Vec<u8>) {
            out.extend_from_slice(&self.id.to_be_bytes());
            out.push(self.update);
            out.extend_from_slice(&self.x.to_bits().to_be_bytes());
            out.extend_from_slice(&self.y.to_bits().to_be_bytes());
            out.extend_from_slice(&self.outfit_id.to_be_bytes());
            out.extend_from_slice(&self.health.to_be_bytes());
            out.push(self.walk_type_ordinal);

            if (self.update & 8) != 0 {
                out.extend_from_slice(&self.boolean_variables.to_be_bytes());
            }
            if (self.update & 64) != 0 {
                out.push(self.z as u8);
            }
            if (self.update & 2) != 0 {
                out.extend_from_slice(&self.target.to_be_bytes());
                out.extend_from_slice(&self.time_since_seen_flesh.to_be_bytes());
                out.extend_from_slice(&self.sm_param_target_angle.to_be_bytes());
            }
            out.extend_from_slice(&self.dir_angle_rads.to_bits().to_be_bytes());
            if (self.update & 4) != 0 {
                out.extend_from_slice(&self.speed_mod.to_be_bytes());
                out.push(self.prediction_type as u8);
                out.extend_from_slice(&self.real_x.to_bits().to_be_bytes());
                out.extend_from_slice(&self.real_y.to_bits().to_be_bytes());
                out.push(self.real_z as u8);
            }
            if (self.update & 1) != 0 {
                out.push(self.real_state_ordinal);
            }
            if (self.update & 32) != 0 {
                out.extend_from_slice(&self.reanimated_body_id.to_be_bytes());
                out.push(self.reanimated_body_type_index);
            }
            if (self.update & 16) != 0 {
                out.push(self.pfb_goal_ordinal);
            }
            if (self.update & 128) != 0 {
                out.extend_from_slice(&self.grappled_by_id.to_be_bytes());
                let bytes = self.shared_grapple_type.as_bytes();
                out.extend_from_slice(&(bytes.len() as i16).to_be_bytes());
                out.extend_from_slice(bytes);
            }
            out.extend_from_slice(&self.skin_texture_index.to_be_bytes());
        }
    }
}

/// Zero-dependency FIPS 180-4 SHA-256 for oracle hashing.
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
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut msg = Vec::with_capacity((data.len() + 9 + 63) & !63);
    msg.extend_from_slice(data);
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    let mut w = [0u32; 64];
    for chunk in msg.chunks_exact(64) {
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = hh.wrapping_add(s1).wrapping_add(ch).wrapping_add(K[i]).wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }
    let mut out = [0u8; 32];
    for (i, word) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

pub fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0F) as usize] as char);
    }
    out
}

/// Result of running one oracle probe case.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CaseOutput {
    pub id: String,
    pub sha256: String,
    pub bytes: Vec<u8>,
}

/// Runs all 7 Knox native Rust probes (matching `oracle/vanilla-adapter/VanillaAdapter.java`
/// case for case). Set `corrupt_bit = true` for the built-in negative control.
pub fn run_knox_probes(corrupt_bit: bool) -> BTreeMap<String, CaseOutput> {
    let mut out = BTreeMap::new();
    let mut push = |id: &str, bytes: Vec<u8>| {
        let hash = hex_encode(&sha256(&bytes));
        out.insert(
            id.to_string(),
            CaseOutput {
                id: id.to_string(),
                sha256: hash,
                bytes,
            },
        );
    };

    // 1. pzmath
    {
        let xs: [f32; 16] = [
            0.0, -0.0, 1.0, -1.0, 0.5, -0.5, 1.9999999, -1.9999999,
            10_000.25, -10_000.25, 123456.78, -123456.78, 1e-6, -1e-6,
            f32::from_bits(0x3f7fffff), f32::from_bits(0xbf7fffff),
        ];
        let mut buf = Vec::new();
        for x in xs {
            buf.extend_from_slice(&pz::fastfloor(x).to_be_bytes());
        }
        push("pzmath/fastfloor_sweep", buf);

        let mut buf2 = Vec::new();
        for x in xs {
            buf2.extend_from_slice(&pz::clamp_f32(x, -10.5, 42.25).to_bits().to_be_bytes());
            buf2.extend_from_slice(&pz::lerp_f32(-3.5, 17.25, x).to_bits().to_be_bytes());
            buf2.extend_from_slice(&pz::wrap_f32(x, 6.2831855).to_bits().to_be_bytes());
            buf2.extend_from_slice(&pz::wrap_range_f32(x, -180.0, 180.0).to_bits().to_be_bytes());
        }
        push("pzmath/clamp_lerp_wrap", buf2);
    }

    // 2. pzhash
    {
        let mut buf = Vec::new();
        let mut h = pz::FNV1_32_INIT;
        buf.extend_from_slice(&h.to_be_bytes());
        let ids: [i16; 12] = [0, 1, 2, 42, 127, 128, 1024, 32767, -32768, -2, 1337, 9999];
        for s in ids {
            h = pz::fnv_32_hash(h, i32::from(s));
            buf.extend_from_slice(&h.to_be_bytes());
        }
        push("pzhash/fnv32_zombie_auth", buf);

        let mut buf2 = Vec::new();
        for s in ["", "Knox", "Muldraugh, KY", "ZombieSynchronizationReliable", "42.22.2"] {
            buf2.extend_from_slice(&pz::fnv_32_bytes(s.as_bytes()).to_be_bytes());
            buf2.extend_from_slice(&pz::fnv_64_bytes(s.as_bytes()).to_be_bytes());
        }
        push("pzhash/fnv32_64_bytes", buf2);
    }

    // 3. short_flags
    {
        let mut buf = Vec::new();
        buf.extend_from_slice(&(pz::ZOMBIE_FLAG_COUNT as i32).to_be_bytes());
        for b in 0..pz::ZOMBIE_FLAG_COUNT {
            buf.extend_from_slice(&((1u16 << b) as i16).to_be_bytes());
        }
        for i in 0..256u16 {
            let raw = (i.wrapping_mul(73)) & 0x3FFF;
            buf.extend_from_slice(&(raw as i16).to_be_bytes());
        }
        push("short_flags/zombie_flags_256", buf);
    }

    // 4. walk_speed
    {
        let mut buf = Vec::new();
        buf.extend_from_slice(&(pz::WALK_TYPE_WIRE_STRINGS.len() as i32).to_be_bytes());
        for s in pz::WALK_TYPE_WIRE_STRINGS {
            buf.extend_from_slice(&pz::speed_type_from_walk_type(Some(s)).to_be_bytes());
        }
        let edges: [Option<&str>; 11] = [
            None, Some(""), Some("   "), Some("sprint1"), Some("sprint99"),
            Some("slow1"), Some("slow3"), Some("1"), Some("2"), Some("fast"), Some("SPRINT1"),
        ];
        for e in edges {
            buf.extend_from_slice(&pz::speed_type_from_walk_type(e).to_be_bytes());
        }
        push("walk_speed/all_walk_types_and_edges", buf);
    }

    // 5. relevance
    {
        let mut buf = Vec::new();
        for rr in [0i8, 2, 5, 7, 10, 15, 20] {
            buf.extend_from_slice(&pz::zombie_range(rr).to_bits().to_be_bytes());
        }
        for (cx, cy, cz) in [
            (100.0f32, 200.0f32, 13.0f32),
            (100.4, 200.6, 10.0),
            (-12.3, -45.7, 7.0),
            (1325.0, 1112.5, 16.0),
        ] {
            let (x0, x1, y0, y1) = pz::connect_box(cx, cy, cz);
            buf.extend_from_slice(&x0.to_be_bytes());
            buf.extend_from_slice(&x1.to_be_bytes());
            buf.extend_from_slice(&y0.to_be_bytes());
            buf.extend_from_slice(&y1.to_be_bytes());
        }
        push("relevance/connect_boxes_and_ranges", buf);
    }

    // 6. zombie_packet (3 cases spanning update = 0x00, 0x4F, and 0xFF)
    {
        let mut buf = Vec::new();
        let p = pz::ZombiePacket {
            id: 42,
            update: 0,
            x: 10624.5,
            y: 9312.25,
            outfit_id: 0x12345678,
            health: 1000,
            walk_type_ordinal: 2,
            dir_angle_rads: 1.5707964,
            skin_texture_index: 3,
            ..Default::default()
        };
        p.write(&mut buf);
        push("zombie_packet/minimal_mask_0", buf);

        let mut buf2 = Vec::new();
        let p2 = pz::ZombiePacket {
            id: 1337,
            update: 0x4F,
            x: 10630.75,
            y: 9308.125,
            z: 1,
            outfit_id: -987654321,
            health: 850,
            walk_type_ordinal: 5,
            boolean_variables: 0x0404,
            target: 7,
            time_since_seen_flesh: 120,
            sm_param_target_angle: 3141,
            dir_angle_rads: -std::f32::consts::FRAC_PI_4,
            speed_mod: 1050,
            prediction_type: 2,
            real_x: 10630.5,
            real_y: 9308.0,
            real_z: 1,
            real_state_ordinal: 3,
            skin_texture_index: 5,
            ..Default::default()
        };
        p2.write(&mut buf2);
        push("zombie_packet/moving_mask_4f", buf2);

        let mut buf3 = Vec::new();
        let p3 = pz::ZombiePacket {
            id: 32000,
            update: 0xFF,
            x: 12345.5,
            y: 6789.25,
            z: 2,
            outfit_id: 777,
            health: 1500,
            walk_type_ordinal: 12,
            boolean_variables: 0x2AAA,
            target: -1,
            time_since_seen_flesh: 999,
            sm_param_target_angle: 6283,
            dir_angle_rads: std::f32::consts::PI,
            speed_mod: 950,
            prediction_type: 1,
            real_x: 12345.0,
            real_y: 6789.0,
            real_z: 2,
            real_state_ordinal: 40,
            reanimated_body_id: 555,
            reanimated_body_type_index: 4,
            pfb_goal_ordinal: 0,
            grappled_by_id: 19,
            shared_grapple_type: "Bite".into(),
            skin_texture_index: 7,
        };
        p3.write(&mut buf3);
        if corrupt_bit && let Some(last) = buf3.last_mut() {
            *last ^= 0x01;
        }
        push("zombie_packet/full_mask_ff", buf3);
    }

    // 7. id_alloc
    {
        let mut buf = Vec::new();
        let mut next = 32765i16;
        for _ in 0..8 {
            next = pz::stock_next_id(next);
            buf.extend_from_slice(&next.to_be_bytes());
        }
        next = -3i16;
        for _ in 0..6 {
            next = pz::stock_next_id(next);
            buf.extend_from_slice(&next.to_be_bytes());
        }
        push("id_alloc/stock_i16_wrap_skip_minus_one", buf);
    }

    out
}

/// Parses `expected/42.22.2/hashes.json` (flat canonical JSON object of `"probe/case": "sha256"`).
pub fn parse_expected_hashes(json: &str) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    for line in json.lines() {
        let t = line.trim().trim_end_matches(',');
        if let Some(rest) = t.strip_prefix('"')
            && let Some((k, v)) = rest.split_once("\": \"")
            && let Some(hash) = v.strip_suffix('"')
            && k.contains('/')
        {
            map.insert(k.to_string(), hash.to_string());
        }
    }
    map
}

/// Formats expected hashes into deterministic canonical JSON.
pub fn format_expected_hashes(hashes: &BTreeMap<String, String>) -> String {
    let mut s = String::from("{\n  \"version\": \"42.22.2\",\n  \"cases\": {\n");
    for (i, (k, v)) in hashes.iter().enumerate() {
        s.push_str(&format!(
            "    \"{k}\": \"{v}\"{}\n",
            if i + 1 < hashes.len() { "," } else { "" }
        ));
    }
    s.push_str("  }\n}\n");
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_matches_fips_vectors() {
        assert_eq!(
            hex_encode(&sha256(b"")),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            hex_encode(&sha256(b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn negative_control_flips_exact_case_hash() {
        let good = run_knox_probes(false);
        let bad = run_knox_probes(true);
        assert_eq!(good.len(), 11);
        let diffs: Vec<_> = good
            .iter()
            .filter(|(k, v)| bad[*k].sha256 != v.sha256)
            .map(|(k, _)| k.as_str())
            .collect();
        assert_eq!(diffs, vec!["zombie_packet/full_mask_ff"]);
    }
}
