//! `knox-swarm`: Headless multi-client real UDP load generator (`#![forbid(unsafe_code)]`).
//!
//! Spawns `N` distinct non-blocking UDP client sockets against a live `knox-server`, performs
//! `PKT_HELLO`/`PKT_WELCOME` handshakes, sends 60 Hz movement + combat + chunk-request + ping
//! packets, decodes `PKT_SNAPSHOT`s, and reports RTT & throughput.

#![forbid(unsafe_code)]

use std::io::ErrorKind;
use std::net::{SocketAddr, UdpSocket};
use std::time::{Duration, Instant};

use knox_net::{
    PKT_CHUNK_DATA, PKT_PONG, PKT_SNAPSHOT, PKT_WELCOME, decode_chunk_data,
    decode_ping_pong, decode_snapshot, decode_welcome, encode_chunk_req, encode_hello,
    encode_input, encode_ping_pong, verify_frame,
};
use knox_sim::{ACT_FIRE, ACT_KICK, ACT_MELEE, ACT_SPRINT, PlayerInput};
use knox_world::math::sin_cos_det;

struct Bot {
    sock: UdpSocket,
    nonce: u64,
    player_id: u32,
    token: u64,
    joined: bool,
    seq: u32,
    ack_snap_tick: u32,
    requested_chunk: bool,
}

fn parse_arg(args: &[String], flag: &str, default: &str) -> String {
    args.windows(2)
        .find(|w| w[0] == flag)
        .map(|w| w[1].clone())
        .unwrap_or_else(|| default.to_string())
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let server_str = parse_arg(&args, "--server", "127.0.0.1:27410");
    let server_addr: SocketAddr = server_str.parse().expect("valid server SocketAddr");
    let bot_count: usize = parse_arg(&args, "--clients", "256").parse().unwrap_or(256);
    let frames: u32 = parse_arg(&args, "--frames", "180").parse().unwrap_or(180);

    let epoch = Instant::now();
    let mut bots: Vec<Bot> = (0..bot_count)
        .map(|i| {
            let sock = UdpSocket::bind("127.0.0.1:0").expect("bind client UDP socket");
            sock.set_nonblocking(true).expect("nonblocking client");
            Bot {
                sock,
                nonce: 0xB070_0000_0000_0000u64 ^ (i as u64 + 1).wrapping_mul(0x9E37_79B9),
                player_id: 0,
                token: 0,
                joined: false,
                seq: 0,
                ack_snap_tick: 0,
                requested_chunk: false,
            }
        })
        .collect();

    let mut send_buf = Vec::with_capacity(256);
    let mut recv_buf = [0u8; 2048];
    let mut snapshots_ok = 0u64;
    let mut chunks_ok = 0u64;
    let mut invalid_rx = 0u64;
    let mut rtts_us: Vec<u64> = Vec::with_capacity(bot_count * 4);

    let period = Duration::from_millis(16);
    let mut next_tick = Instant::now();

    for f in 0..frames {
        let now_us = epoch.elapsed().as_micros() as u64;
        for (bi, bot) in bots.iter_mut().enumerate() {
            // Drain incoming packets
            loop {
                let len = match bot.sock.recv(&mut recv_buf) {
                    Ok(n) => n,
                    Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                    Err(_) => break,
                };
                match verify_frame(&recv_buf[..len]) {
                    Ok((PKT_WELCOME, body)) => {
                        if let Ok((pid, tok, _, _)) = decode_welcome(body) {
                            bot.player_id = pid;
                            bot.token = tok;
                            bot.joined = true;
                        } else {
                            invalid_rx += 1;
                        }
                    }
                    Ok((PKT_SNAPSHOT, body)) => {
                        if let Ok(snap) = decode_snapshot(body) {
                            bot.ack_snap_tick = bot.ack_snap_tick.max(snap.server_tick);
                            snapshots_ok += 1;
                        } else {
                            invalid_rx += 1;
                        }
                    }
                    Ok((PKT_CHUNK_DATA, body)) => {
                        if decode_chunk_data(body).is_ok() {
                            chunks_ok += 1;
                        } else {
                            invalid_rx += 1;
                        }
                    }
                    Ok((PKT_PONG, body)) => {
                        if let Ok((_, sent_us, _)) = decode_ping_pong(body) {
                            let cur_us = epoch.elapsed().as_micros() as u64;
                            if cur_us >= sent_us {
                                rtts_us.push(cur_us - sent_us);
                            }
                        }
                    }
                    Ok(_) => {}
                    Err(_) => {
                        invalid_rx += 1;
                    }
                }
            }

            if !bot.joined {
                if f % 6 == (bi as u32 % 6) {
                    encode_hello(&mut send_buf, bot.nonce, (bi + 1) as u32);
                    let _ = bot.sock.send_to(&send_buf, server_addr);
                }
                continue;
            }

            bot.seq += 1;
            let ang = ((f as f32 * 0.04) + (bi as f32 * 0.37)).rem_euclid(core::f32::consts::TAU);
            let (sy, cx) = sin_cos_det(ang);
            let mut actions = if bi % 3 == 0 { ACT_SPRINT } else { 0 };
            if (f + bi as u32) % 25 == 0 {
                actions |= ACT_FIRE;
            } else if (f + bi as u32) % 31 == 0 {
                actions |= ACT_MELEE;
            } else if (f + bi as u32) % 47 == 0 {
                actions |= ACT_KICK;
            }

            let inp = PlayerInput {
                player_id: bot.player_id,
                seq: bot.seq,
                move_x: cx,
                move_y: sy,
                aim_rad: ang,
                aim_pitch: if bi % 2 == 0 { 0.18 } else { 0.0 },
                actions,
                door_north: false,
            };
            encode_input(&mut send_buf, bot.token, bot.ack_snap_tick, &inp);
            let _ = bot.sock.send_to(&send_buf, server_addr);

            if !bot.requested_chunk && bi < 16 {
                bot.requested_chunk = true;
                encode_chunk_req(&mut send_buf, bot.token, 0, 0, 0);
                let _ = bot.sock.send_to(&send_buf, server_addr);
            }
            if f % 45 == (bi as u32 % 45) {
                encode_ping_pong(&mut send_buf, false, bot.token, now_us, 0);
                let _ = bot.sock.send_to(&send_buf, server_addr);
            }
        }

        next_tick += period;
        let now = Instant::now();
        if next_tick > now {
            std::thread::sleep(next_tick - now);
        } else {
            next_tick = now;
        }
    }

    let joined_count = bots.iter().filter(|b| b.joined).count();
    rtts_us.sort_unstable();
    let rtt_med = rtts_us.get(rtts_us.len() / 2).copied().unwrap_or(0);
    let rtt_p99 = rtts_us
        .get(rtts_us.len().saturating_sub(1) * 99 / 100)
        .copied()
        .unwrap_or(0);

    println!(
        "{{\"clients\":{},\"joined\":{},\"frames\":{},\"snapshots_ok\":{},\
         \"chunks_ok\":{},\"invalid_rx\":{},\
         \"rtt_median_us\":{},\"rtt_p99_us\":{}}}",
        bot_count,
        joined_count,
        frames,
        snapshots_ok,
        chunks_ok,
        invalid_rx,
        rtt_med,
        rtt_p99,
    );
    if joined_count < (bot_count * 95) / 100 || snapshots_ok == 0 || invalid_rx > 0 {
        std::process::exit(1);
    }
}
