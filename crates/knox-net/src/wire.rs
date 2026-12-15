//! Binary wire protocol (`KX` v1), sub-tile quantization (`1/64` tile = `1.56 cm`),
//! delta-compressed snapshot records, RLE chunk streaming, and CRC32 packet framing.

use knox_sim::PlayerInput;
use knox_world::Chunk;
use knox_world::ChunkStore;
use knox_world::math::crc32;

pub const WIRE_MAGIC: [u8; 2] = *b"KX";
pub const PROTOCOL_VERSION: u8 = 1;
/// Conservative UDP payload ceiling avoiding IP fragmentation across Internet paths.
pub const MTU_SAFE_BYTES: usize = 1_200;
/// Sub-tile quantization scale (`64` units = `1.0` tile).
pub const SUBTILE_SCALE: f32 = 64.0;
pub const INV_SUBTILE_SCALE: f32 = 1.0 / 64.0;

pub const PKT_HELLO: u8 = 0x01;
pub const PKT_WELCOME: u8 = 0x02;
pub const PKT_INPUT: u8 = 0x03;
pub const PKT_SNAPSHOT: u8 = 0x04;
pub const PKT_CHUNK_REQ: u8 = 0x05;
pub const PKT_CHUNK_DATA: u8 = 0x06;
pub const PKT_PING: u8 = 0x07;
pub const PKT_PONG: u8 = 0x08;
pub const PKT_DISCONNECT: u8 = 0x09;
pub const PKT_VEHICLE_SNAPSHOT: u8 = 0x0B;

// Snapshot entity record tags
pub const ENT_FULL_ZOMBIE: u8 = 0x10;
pub const ENT_DELTA_ZOMBIE: u8 = 0x11;
pub const ENT_FULL_PLAYER: u8 = 0x20;
pub const ENT_DELTA_PLAYER: u8 = 0x21;

#[inline]
pub fn quantize_coord(v: f32) -> i32 {
    if v.is_finite() {
        (v * SUBTILE_SCALE).round() as i32
    } else {
        0
    }
}

#[inline]
pub fn dequantize_coord(q: i32) -> f32 {
    q as f32 * INV_SUBTILE_SCALE
}

#[inline]
pub fn quantize_angle(rad: f32) -> u8 {
    if !rad.is_finite() {
        return 0;
    }
    let u = (rad / core::f32::consts::TAU).rem_euclid(1.0);
    ((u * 256.0) as u32 & 0xFF) as u8
}

#[inline]
pub fn dequantize_angle(b: u8) -> f32 {
    (b as f32 * (1.0 / 256.0)) * core::f32::consts::TAU
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WireError {
    TooShort,
    BadMagic,
    BadVersion,
    BadChecksum,
    BadKind,
    MalformedPayload,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DecodedEntity {
    pub is_player: bool,
    pub is_delta: bool,
    pub id: u32,
    pub x: f32,
    pub y: f32,
    pub z: i8,
    pub meta: u8, // for zombie: `(kind << 5) | (state & 0x1F)`; for player: `flags as u8`
    pub hp_pct: u8,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct MegaRadar {
    pub x: f32,
    pub y: f32,
    pub count: u32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct DecodedSnapshot {
    pub server_tick: u32,
    pub baseline_tick: u32,
    pub ack_input_seq: u32,
    pub self_x: f32,
    pub self_y: f32,
    pub self_z: i8,
    pub self_hp: u16,
    pub self_stamina: u16,
    pub self_kills: u32,
    pub entities: Vec<DecodedEntity>,
    pub megas: Vec<MegaRadar>,
}

#[inline]
pub fn begin_packet(buf: &mut Vec<u8>, kind: u8) {
    buf.clear();
    buf.extend_from_slice(&WIRE_MAGIC);
    buf.push(PROTOCOL_VERSION);
    buf.push(kind);
}

#[inline]
pub fn finish_packet(buf: &mut Vec<u8>) {
    let crc = crc32(buf);
    buf.extend_from_slice(&crc.to_le_bytes());
}

#[inline]
pub fn verify_frame(pkt: &[u8]) -> Result<(u8, &[u8]), WireError> {
    if pkt.len() < 8 {
        return Err(WireError::TooShort);
    }
    if pkt[0..2] != WIRE_MAGIC {
        return Err(WireError::BadMagic);
    }
    if pkt[2] != PROTOCOL_VERSION {
        return Err(WireError::BadVersion);
    }
    let body_end = pkt.len() - 4;
    let expected = u32::from_le_bytes([
        pkt[body_end],
        pkt[body_end + 1],
        pkt[body_end + 2],
        pkt[body_end + 3],
    ]);
    if crc32(&pkt[..body_end]) != expected {
        return Err(WireError::BadChecksum);
    }
    Ok((pkt[3], &pkt[4..body_end]))
}

pub fn encode_hello(buf: &mut Vec<u8>, client_nonce: u64, requested_player_id: u32) {
    begin_packet(buf, PKT_HELLO);
    buf.extend_from_slice(&client_nonce.to_le_bytes());
    buf.extend_from_slice(&requested_player_id.to_le_bytes());
    finish_packet(buf);
}

pub fn decode_hello(body: &[u8]) -> Result<(u64, u32), WireError> {
    if body.len() != 12 {
        return Err(WireError::MalformedPayload);
    }
    let nonce = u64::from_le_bytes(body[0..8].try_into().unwrap());
    let pid = u32::from_le_bytes(body[8..12].try_into().unwrap());
    Ok((nonce, pid))
}

pub fn encode_welcome(
    buf: &mut Vec<u8>,
    player_id: u32,
    session_token: u64,
    server_tick: u64,
    spawn: (f32, f32, i8),
) {
    begin_packet(buf, PKT_WELCOME);
    buf.extend_from_slice(&player_id.to_le_bytes());
    buf.extend_from_slice(&session_token.to_le_bytes());
    buf.extend_from_slice(&server_tick.to_le_bytes());
    buf.extend_from_slice(&spawn.0.to_le_bytes());
    buf.extend_from_slice(&spawn.1.to_le_bytes());
    buf.push(spawn.2 as u8);
    finish_packet(buf);
}

/// A decoded welcome: (player id, session token, server tick, spawn (x, y, z)).
pub type Welcome = (u32, u64, u64, (f32, f32, i8));

pub fn decode_welcome(body: &[u8]) -> Result<Welcome, WireError> {
    if body.len() != 29 {
        return Err(WireError::MalformedPayload);
    }
    let pid = u32::from_le_bytes(body[0..4].try_into().unwrap());
    let tok = u64::from_le_bytes(body[4..12].try_into().unwrap());
    let tick = u64::from_le_bytes(body[12..20].try_into().unwrap());
    let sx = f32::from_le_bytes(body[20..24].try_into().unwrap());
    let sy = f32::from_le_bytes(body[24..28].try_into().unwrap());
    let sz = body[28] as i8;
    Ok((pid, tok, tick, (sx, sy, sz)))
}

/// Encodes a 60 Hz client `PlayerInput` + `session_token` + `ack_snapshot_tick` into 31 bytes total!
pub fn encode_input(
    buf: &mut Vec<u8>,
    session_token: u64,
    ack_snapshot_tick: u32,
    inp: &PlayerInput,
) {
    begin_packet(buf, PKT_INPUT);
    buf.extend_from_slice(&inp.player_id.to_le_bytes());
    buf.extend_from_slice(&session_token.to_le_bytes());
    buf.extend_from_slice(&ack_snapshot_tick.to_le_bytes());
    buf.extend_from_slice(&inp.seq.to_le_bytes());
    let qmx = (inp.move_x.clamp(-1.0, 1.0) * 127.0).round() as i8;
    let qmy = (inp.move_y.clamp(-1.0, 1.0) * 127.0).round() as i8;
    buf.push(qmx as u8);
    buf.push(qmy as u8);
    buf.push(quantize_angle(inp.aim_rad));
    let qpitch = (inp.aim_pitch.clamp(-1.5, 1.5) / 1.5 * 127.0).round() as i8;
    buf.push(qpitch as u8);
    buf.extend_from_slice(&inp.actions.to_le_bytes());
    buf.push(inp.door_north as u8);
    finish_packet(buf);
}

pub fn decode_input(body: &[u8]) -> Result<(u64, u32, PlayerInput), WireError> {
    if body.len() != 27 {
        return Err(WireError::MalformedPayload);
    }
    let player_id = u32::from_le_bytes(body[0..4].try_into().unwrap());
    let token = u64::from_le_bytes(body[4..12].try_into().unwrap());
    let ack_tick = u32::from_le_bytes(body[12..16].try_into().unwrap());
    let seq = u32::from_le_bytes(body[16..20].try_into().unwrap());
    let move_x = (body[20] as i8 as f32) / 127.0;
    let move_y = (body[21] as i8 as f32) / 127.0;
    let aim_rad = dequantize_angle(body[22]);
    let aim_pitch = (body[23] as i8 as f32) / 127.0 * 1.5;
    let actions = u16::from_le_bytes([body[24], body[25]]);
    let door_north = body[26] != 0;
    Ok((
        token,
        ack_tick,
        PlayerInput {
            player_id,
            seq,
            move_x,
            move_y,
            aim_rad,
            aim_pitch,
            actions,
            door_north,
        },
    ))
}

pub fn encode_ping_pong(buf: &mut Vec<u8>, is_pong: bool, token: u64, client_time_us: u64, server_tick: u64) {
    begin_packet(buf, if is_pong { PKT_PONG } else { PKT_PING });
    buf.extend_from_slice(&token.to_le_bytes());
    buf.extend_from_slice(&client_time_us.to_le_bytes());
    buf.extend_from_slice(&server_tick.to_le_bytes());
    finish_packet(buf);
}

pub fn decode_ping_pong(body: &[u8]) -> Result<(u64, u64, u64), WireError> {
    if body.len() != 24 {
        return Err(WireError::MalformedPayload);
    }
    Ok((
        u64::from_le_bytes(body[0..8].try_into().unwrap()),
        u64::from_le_bytes(body[8..16].try_into().unwrap()),
        u64::from_le_bytes(body[16..24].try_into().unwrap()),
    ))
}

pub fn encode_chunk_req(buf: &mut Vec<u8>, token: u64, cx: i32, cy: i32, known_rev: u32) {
    begin_packet(buf, PKT_CHUNK_REQ);
    buf.extend_from_slice(&token.to_le_bytes());
    buf.extend_from_slice(&cx.to_le_bytes());
    buf.extend_from_slice(&cy.to_le_bytes());
    buf.extend_from_slice(&known_rev.to_le_bytes());
    finish_packet(buf);
}

pub fn decode_chunk_req(body: &[u8]) -> Result<(u64, i32, i32, u32), WireError> {
    if body.len() != 20 {
        return Err(WireError::MalformedPayload);
    }
    Ok((
        u64::from_le_bytes(body[0..8].try_into().unwrap()),
        i32::from_le_bytes(body[8..12].try_into().unwrap()),
        i32::from_le_bytes(body[12..16].try_into().unwrap()),
        u32::from_le_bytes(body[16..20].try_into().unwrap()),
    ))
}

pub fn encode_chunk_data(buf: &mut Vec<u8>, chunk: &Chunk) {
    begin_packet(buf, PKT_CHUNK_DATA);
    ChunkStore::encode_chunk_rle(chunk, buf);
    finish_packet(buf);
}

pub fn decode_chunk_data(body: &[u8]) -> Result<Chunk, WireError> {
    ChunkStore::decode_chunk_rle(body)
        .map(|(ch, _)| ch)
        .map_err(|_| WireError::MalformedPayload)
}

/// Decodes a `PKT_SNAPSHOT` payload (`verify_frame` body) using optional baseline entity positions.
/// For delta entities, `(dx, dy)` in `DecodedEntity` holds the sub-tile offset in tiles from baseline.
pub fn decode_snapshot(body: &[u8]) -> Result<DecodedSnapshot, WireError> {
    if body.len() < 32 {
        return Err(WireError::MalformedPayload);
    }
    let server_tick = u32::from_le_bytes(body[0..4].try_into().unwrap());
    let baseline_tick = u32::from_le_bytes(body[4..8].try_into().unwrap());
    let ack_input_seq = u32::from_le_bytes(body[8..12].try_into().unwrap());
    let self_qx = i32::from_le_bytes(body[12..16].try_into().unwrap());
    let self_qy = i32::from_le_bytes(body[16..20].try_into().unwrap());
    let self_z = body[20] as i8;
    let self_hp = u16::from_le_bytes([body[21], body[22]]);
    let self_stamina = u16::from_le_bytes([body[23], body[24]]);
    let self_kills = u32::from_le_bytes(body[25..29].try_into().unwrap());
    let ent_count = u16::from_le_bytes([body[29], body[30]]) as usize;
    let mega_count = body[31] as usize;

    let mut p = 32usize;
    let mut entities = Vec::with_capacity(ent_count.min(256));
    for _ in 0..ent_count {
        let tag = *body.get(p).ok_or(WireError::MalformedPayload)?;
        p += 1;
        match tag {
            ENT_FULL_ZOMBIE | ENT_FULL_PLAYER => {
                let s = body.get(p..p + 11).ok_or(WireError::MalformedPayload)?;
                p += 11;
                let id = u32::from_le_bytes([s[0], s[1], s[2], s[3]]);
                let rel_qx = i16::from_le_bytes([s[4], s[5]]) as i32;
                let rel_qy = i16::from_le_bytes([s[6], s[7]]) as i32;
                let z = s[8] as i8;
                let meta = s[9];
                let hp_pct = s[10];
                entities.push(DecodedEntity {
                    is_player: tag == ENT_FULL_PLAYER,
                    is_delta: false,
                    id,
                    x: dequantize_coord(self_qx + rel_qx),
                    y: dequantize_coord(self_qy + rel_qy),
                    z,
                    meta,
                    hp_pct,
                });
            }
            ENT_DELTA_ZOMBIE | ENT_DELTA_PLAYER => {
                let s = body.get(p..p + 6).ok_or(WireError::MalformedPayload)?;
                p += 6;
                let id = u32::from_le_bytes([s[0], s[1], s[2], s[3]]);
                let dqx = s[4] as i8 as i32;
                let dqy = s[5] as i8 as i32;
                entities.push(DecodedEntity {
                    is_player: tag == ENT_DELTA_PLAYER,
                    is_delta: true,
                    id,
                    x: dequantize_coord(dqx),
                    y: dequantize_coord(dqy),
                    z: 0,
                    meta: 0,
                    hp_pct: 100,
                });
            }
            _ => return Err(WireError::MalformedPayload),
        }
    }

    let mut megas = Vec::with_capacity(mega_count);
    for _ in 0..mega_count {
        let s = body.get(p..p + 12).ok_or(WireError::MalformedPayload)?;
        p += 12;
        megas.push(MegaRadar {
            x: f32::from_le_bytes([s[0], s[1], s[2], s[3]]),
            y: f32::from_le_bytes([s[4], s[5], s[6], s[7]]),
            count: u32::from_le_bytes([s[8], s[9], s[10], s[11]]),
        });
    }
    if p != body.len() {
        return Err(WireError::MalformedPayload);
    }

    Ok(DecodedSnapshot {
        server_tick,
        baseline_tick,
        ack_input_seq,
        self_x: dequantize_coord(self_qx),
        self_y: dequantize_coord(self_qy),
        self_z,
        self_hp,
        self_stamina,
        self_kills,
        entities,
        megas,
    })
}

/// Compact quantized vehicle state for `PKT_VEHICLE_SNAPSHOT` (`24` bytes per vehicle, fitting
/// up to `49` vehicles in one `1,200`-byte MTU-safe datagram).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct VehicleWire {
    pub id: u32,
    pub x: f32,
    pub y: f32,
    pub z: f32,
    pub yaw_rad: f32,
    pub pitch_rad: f32,
    pub roll_rad: f32,
    pub speed_mps: f32,
    pub steer_rad: f32,
    /// Bit 0..3: wheel contact mask; bit 4: braking; bit 5: throttle active; bit 6..7: reserved.
    pub flags: u8,
}

pub const VEHICLE_WIRE_BYTES: usize = 24;

/// Encodes up to as many vehicles as fit strictly within `MTU_SAFE_BYTES` into `buf` (zero alloc
/// when `buf` already has `MTU_SAFE_BYTES` capacity). Returns how many vehicles were written.
pub fn encode_vehicle_snapshot(buf: &mut Vec<u8>, server_tick: u32, vehicles: &[VehicleWire]) -> usize {
    begin_packet(buf, PKT_VEHICLE_SNAPSHOT);
    buf.extend_from_slice(&server_tick.to_le_bytes());
    let count_pos = buf.len();
    buf.extend_from_slice(&0u16.to_le_bytes());
    let mut written = 0usize;
    // Reserve 4 bytes for trailing CRC32.
    let max_body = MTU_SAFE_BYTES.saturating_sub(4);
    for v in vehicles {
        if buf.len() + VEHICLE_WIRE_BYTES > max_body || written >= u16::MAX as usize {
            break;
        }
        buf.extend_from_slice(&v.id.to_le_bytes());
        buf.extend_from_slice(&quantize_coord(v.x).to_le_bytes());
        buf.extend_from_slice(&quantize_coord(v.y).to_le_bytes());
        let qz = (v.z.clamp(-327.0, 327.0) * SUBTILE_SCALE).round() as i16;
        buf.extend_from_slice(&qz.to_le_bytes());
        let q_ang = |r: f32| -> i16 {
            let norm = (r / core::f32::consts::PI).clamp(-1.0, 1.0);
            (norm * 32767.0).round() as i16
        };
        buf.extend_from_slice(&q_ang(v.yaw_rad).to_le_bytes());
        buf.extend_from_slice(&q_ang(v.pitch_rad).to_le_bytes());
        buf.extend_from_slice(&q_ang(v.roll_rad).to_le_bytes());
        let spd = (v.speed_mps.clamp(-327.0, 327.0) * 100.0).round() as i16;
        buf.extend_from_slice(&spd.to_le_bytes());
        let steer = (v.steer_rad.clamp(-1.0, 1.0) * 127.0).round() as i8;
        buf.push(steer as u8);
        buf.push(v.flags);
        written += 1;
    }
    let cnt = (written as u16).to_le_bytes();
    buf[count_pos] = cnt[0];
    buf[count_pos + 1] = cnt[1];
    finish_packet(buf);
    written
}

pub fn decode_vehicle_snapshot(body: &[u8]) -> Result<(u32, Vec<VehicleWire>), WireError> {
    if body.len() < 6 {
        return Err(WireError::MalformedPayload);
    }
    let server_tick = u32::from_le_bytes(body[0..4].try_into().unwrap());
    let count = u16::from_le_bytes([body[4], body[5]]) as usize;
    if body.len() != 6 + count * VEHICLE_WIRE_BYTES {
        return Err(WireError::MalformedPayload);
    }
    let mut out = Vec::with_capacity(count);
    let mut p = 6usize;
    let dq_ang = |q: i16| -> f32 { (q as f32 / 32767.0) * core::f32::consts::PI };
    for _ in 0..count {
        let s = &body[p..p + VEHICLE_WIRE_BYTES];
        p += VEHICLE_WIRE_BYTES;
        out.push(VehicleWire {
            id: u32::from_le_bytes(s[0..4].try_into().unwrap()),
            x: dequantize_coord(i32::from_le_bytes(s[4..8].try_into().unwrap())),
            y: dequantize_coord(i32::from_le_bytes(s[8..12].try_into().unwrap())),
            z: i16::from_le_bytes([s[12], s[13]]) as f32 * INV_SUBTILE_SCALE,
            yaw_rad: dq_ang(i16::from_le_bytes([s[14], s[15]])),
            pitch_rad: dq_ang(i16::from_le_bytes([s[16], s[17]])),
            roll_rad: dq_ang(i16::from_le_bytes([s[18], s[19]])),
            speed_mps: i16::from_le_bytes([s[20], s[21]]) as f32 * 0.01,
            steer_rad: (s[22] as i8) as f32 / 127.0,
            flags: s[23],
        });
    }
    Ok((server_tick, out))
}
