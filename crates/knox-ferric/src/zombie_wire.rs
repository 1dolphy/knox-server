//! The Knox zombie wire (B2), shared by the server (`knox_zombies.rs`) and the client mod
//! (`crates/knox-client`, which includes this file by path). See `knox_zombies.rs` for the format.

pub const MAGIC_HELLO: &[u8; 4] = b"KNXH";
pub const MAGIC_SNAP: &[u8; 4] = b"KNXZ";
pub const VERSION: u16 = 1;
pub const HEADER: usize = 20;
pub const PER_ZOMBIE: usize = 20;

/// One zombie in a snapshot.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Zombie {
    pub id: u32,
    pub state: u8,
    pub z: u8,
    pub x: f32,
    pub y: f32,
    pub heading: f32,
}

/// Writes a snapshot datagram into `out` (cleared first).
pub fn encode(seq: u32, unix_ms: u64, zombies: &[Zombie], out: &mut Vec<u8>) {
    out.clear();
    out.extend_from_slice(MAGIC_SNAP);
    out.extend_from_slice(&VERSION.to_le_bytes());
    out.extend_from_slice(&(zombies.len().min(u16::MAX as usize) as u16).to_le_bytes());
    out.extend_from_slice(&seq.to_le_bytes());
    out.extend_from_slice(&unix_ms.to_le_bytes());
    for z in zombies.iter().take(u16::MAX as usize) {
        out.extend_from_slice(&z.id.to_le_bytes());
        out.push(z.state);
        out.push(z.z);
        out.extend_from_slice(&[0, 0]);
        out.extend_from_slice(&z.x.to_le_bytes());
        out.extend_from_slice(&z.y.to_le_bytes());
        out.extend_from_slice(&z.heading.to_le_bytes());
    }
}

/// Reads a snapshot datagram: (seq, unix ms, zombies), or `None` if it is not one.
pub fn decode(b: &[u8], zombies: &mut Vec<Zombie>) -> Option<(u32, u64)> {
    zombies.clear();
    if b.len() < HEADER || &b[0..4] != MAGIC_SNAP || u16::from_le_bytes([b[4], b[5]]) != VERSION {
        return None;
    }
    let n = u16::from_le_bytes([b[6], b[7]]) as usize;
    if b.len() != HEADER + n * PER_ZOMBIE {
        return None;
    }
    let seq = u32::from_le_bytes(b[8..12].try_into().ok()?);
    let ms = u64::from_le_bytes(b[12..20].try_into().ok()?);
    for k in 0..n {
        let r = &b[HEADER + k * PER_ZOMBIE..HEADER + (k + 1) * PER_ZOMBIE];
        let f = |o: usize| f32::from_le_bytes([r[o], r[o + 1], r[o + 2], r[o + 3]]);
        zombies.push(Zombie {
            id: u32::from_le_bytes([r[0], r[1], r[2], r[3]]),
            state: r[4],
            z: r[5],
            x: f(8),
            y: f(12),
            heading: f(16),
        });
    }
    Some((seq, ms))
}

