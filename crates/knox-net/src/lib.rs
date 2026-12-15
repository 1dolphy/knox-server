//! `knox-net`: Quantized delta AOI wire protocol, RLE chunk streaming, and UDP server transport.

#![forbid(unsafe_code)]

pub mod aoi;
pub mod transport;
pub mod wire;

pub use aoi::{AoiScratch, BASELINE_SLOTS, BaselineEntry, ClientAoiState, ParallelAoiPacker};
pub use transport::{ClientSession, NetStats, UdpServerNode};
pub use wire::{
    DecodedEntity, DecodedSnapshot, ENT_DELTA_PLAYER, ENT_DELTA_ZOMBIE, ENT_FULL_PLAYER,
    ENT_FULL_ZOMBIE, MTU_SAFE_BYTES, MegaRadar, PKT_CHUNK_DATA, PKT_CHUNK_REQ, PKT_DISCONNECT,
    PKT_HELLO, PKT_INPUT, PKT_PING, PKT_PONG, PKT_SNAPSHOT,
    PKT_VEHICLE_SNAPSHOT, PKT_WELCOME, PROTOCOL_VERSION, SUBTILE_SCALE, VEHICLE_WIRE_BYTES,
    VehicleWire, WIRE_MAGIC, WireError, begin_packet, decode_chunk_data, decode_chunk_req,
    decode_hello, decode_input, decode_ping_pong, decode_snapshot, decode_vehicle_snapshot,
    decode_welcome, dequantize_angle, dequantize_coord, encode_chunk_data, encode_chunk_req,
    encode_hello, encode_input, encode_ping_pong, encode_vehicle_snapshot, encode_welcome,
    finish_packet, quantize_angle, quantize_coord, verify_frame,
};

#[cfg(test)]
mod tests {
    use super::*;
    use knox_horde::World as HordeWorld;
    use knox_sim::{KnoxSim, PlayerInput, SimConfig};
    use knox_world::ChunkStore;
    use std::sync::Arc;

    #[test]
    fn wire_framing_and_delta_aoi_suppresses_idle_and_bounds_mtu() {
        let world = Arc::new(HordeWorld::open(512));
        let mut sim = KnoxSim::new(world, ChunkStore::new(true), 42, 1, SimConfig::default());
        sim.upsert_player(1, 128.0, 128.0, 0).unwrap();
        sim.upsert_player(2, 132.0, 130.0, 0).unwrap();

        for i in 0..300 {
            let x = 120.0 + (i % 20) as f32 * 0.8;
            let y = 120.0 + (i / 20) as f32 * 0.8;
            sim.spawn_active_direct(x, y, 0, (i % 4) as u8, 1);
        }
        sim.step();

        let mut aoi_state = ClientAoiState::default();
        let mut scratch = AoiScratch::new();
        let mut pkt = Vec::new();

        let (written1, supp1) = scratch.pack_snapshot_for_player(
            sim.core(),
            &sim.horde,
            0,
            6,
            &mut aoi_state,
            &mut pkt,
        );
        assert!(pkt.len() <= MTU_SAFE_BYTES, "packet exceeded MTU: {}", pkt.len());
        assert!(written1 > 50);
        assert_eq!(supp1, 0);

        let (kind, body) = verify_frame(&pkt).unwrap();
        assert_eq!(kind, PKT_SNAPSHOT);
        let snap1 = decode_snapshot(body).unwrap();
        assert_eq!(snap1.entities.len(), written1 as usize);

        let mut corrupted = pkt.clone();
        corrupted[16] ^= 0x40;
        assert_eq!(verify_frame(&corrupted), Err(WireError::BadChecksum));

        aoi_state.acked_tick = snap1.server_tick;
        let (_written2, supp2) = scratch.pack_snapshot_for_player(
            sim.core(),
            &sim.horde,
            0,
            6,
            &mut aoi_state,
            &mut pkt,
        );
        assert!(supp2 > 0, "expected stationary ACKed entities to be suppressed");
    }

    #[test]
    fn input_codec_round_trips_and_rejects_truncation() {
        let mut buf = Vec::new();
        let inp = PlayerInput {
            player_id: 777,
            seq: 99,
            move_x: 0.5,
            move_y: -0.5,
            aim_rad: 1.25,
            aim_pitch: 0.25,
            actions: 0x05,
            door_north: true,
        };
        encode_input(&mut buf, 0xDEAD_BEEF_CAFE_1234, 42, &inp);
        let (k, body) = verify_frame(&buf).unwrap();
        assert_eq!(k, PKT_INPUT);
        let (tok, ack, dec) = decode_input(body).unwrap();
        assert_eq!(tok, 0xDEAD_BEEF_CAFE_1234);
        assert_eq!(ack, 42);
        assert_eq!(dec.player_id, 777);
        assert_eq!(dec.seq, 99);
        assert_eq!(dec.actions, 0x05);
        assert!(dec.door_north);
        assert!(decode_input(&body[..body.len() - 1]).is_err());
    }

    #[test]
    fn vehicle_snapshot_round_trips_respects_mtu_and_rejects_corruption() {
        let mut vehicles = Vec::new();
        for i in 0..80u32 {
            vehicles.push(VehicleWire {
                id: 1000 + i,
                x: 10500.25 + i as f32 * 3.5,
                y: 9800.75 - i as f32 * 2.25,
                z: 0.25,
                yaw_rad: 1.1,
                pitch_rad: -0.05,
                roll_rad: 0.08,
                speed_mps: 18.5,
                steer_rad: -0.35,
                flags: 0x2F,
            });
        }
        let mut buf = Vec::with_capacity(MTU_SAFE_BYTES);
        let written = encode_vehicle_snapshot(&mut buf, 4242, &vehicles);
        assert!(buf.len() <= MTU_SAFE_BYTES, "exceeded MTU: {}", buf.len());
        assert!((40..80).contains(&written), "expected MTU cap, wrote {written}");

        let (kind, body) = verify_frame(&buf).unwrap();
        assert_eq!(kind, PKT_VEHICLE_SNAPSHOT);
        let (tick, dec) = decode_vehicle_snapshot(body).unwrap();
        assert_eq!(tick, 4242);
        assert_eq!(dec.len(), written);
        assert_eq!(dec[0].id, 1000);
        assert!((dec[0].x - vehicles[0].x).abs() < 0.02);
        assert!((dec[0].y - vehicles[0].y).abs() < 0.02);
        assert!((dec[0].speed_mps - 18.5).abs() < 0.02);
        assert_eq!(dec[0].flags, 0x2F);

        let mut bad = buf.clone();
        bad[10] ^= 0xFF;
        assert_eq!(verify_frame(&bad), Err(WireError::BadChecksum));
    }
}
