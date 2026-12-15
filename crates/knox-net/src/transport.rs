//! Non-blocking real UDP server session table and packet pump (`std::net::UdpSocket`, 100% safe Rust).

use std::collections::HashMap;
use std::io::ErrorKind;
use std::net::{SocketAddr, UdpSocket};

use knox_sim::KnoxSim;
use knox_world::math::mix64;

use crate::aoi::{AoiScratch, ClientAoiState};
use crate::wire::{
    MTU_SAFE_BYTES, PKT_CHUNK_REQ, PKT_DISCONNECT, PKT_HELLO, PKT_INPUT, PKT_PING,
    decode_chunk_req, decode_hello, decode_input, decode_ping_pong, encode_chunk_data,
    encode_ping_pong, encode_welcome, verify_frame,
};

#[derive(Clone, Debug)]
pub struct ClientSession {
    pub player_id: u32,
    pub addr: SocketAddr,
    pub token: u64,
    pub last_heard_tick: u64,
    pub aoi: ClientAoiState,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct NetStats {
    pub packets_in: u64,
    pub packets_out: u64,
    pub bytes_in: u64,
    pub bytes_out: u64,
    pub invalid_packets: u64,
    pub auth_failures: u64,
    pub entities_replicated: u64,
    pub entities_suppressed_delta_zero: u64,
    pub chunks_streamed: u64,
}

/// Real non-blocking UDP server endpoint bound to an ephemeral or configured local port.
pub struct UdpServerNode {
    socket: UdpSocket,
    by_addr: HashMap<SocketAddr, u32>,
    sessions: HashMap<u32, ClientSession>,
    next_player_id: u32,
    secret_salt: u64,
    recv_buf: [u8; 2048],
    send_buf: Vec<u8>,
    aoi_scratch: AoiScratch,
    pub aoi_chunks: i32,
    pub snapshot_stride: u64,
    pub timeout_ticks: u64,
    pub stats: NetStats,
}

impl UdpServerNode {
    pub fn bind(addr: &str, max_clients: usize, secret_salt: u64) -> Result<Self, String> {
        let socket = UdpSocket::bind(addr).map_err(|e| format!("bind {addr}: {e}"))?;
        socket
            .set_nonblocking(true)
            .map_err(|e| format!("set_nonblocking: {e}"))?;
        Ok(Self {
            socket,
            by_addr: HashMap::with_capacity(max_clients),
            sessions: HashMap::with_capacity(max_clients),
            next_player_id: 1,
            secret_salt,
            recv_buf: [0u8; 2048],
            send_buf: Vec::with_capacity(MTU_SAFE_BYTES + 64),
            aoi_scratch: AoiScratch::new(),
            aoi_chunks: 6,
            snapshot_stride: 2, // 30 Hz network snapshots on a 60 Hz authoritative tick
            timeout_ticks: 600, // 10 seconds at 60 Hz
            stats: NetStats::default(),
        })
    }

    pub fn local_addr(&self) -> Result<SocketAddr, String> {
        self.socket.local_addr().map_err(|e| e.to_string())
    }

    pub fn connected_clients(&self) -> usize {
        self.sessions.len()
    }

    fn choose_spawn(sim: &KnoxSim, player_id: u32) -> (f32, f32, i8) {
        let world = &sim.core().world;
        if !world.pois.is_empty() {
            let p = world.pois[(player_id as usize) % world.pois.len()];
            let jitter = ((player_id % 17) as f32 - 8.0) * 1.5;
            let (tx, ty) = (p.x + jitter, p.y - jitter);
            if let Some(cell) = world
                .ground
                .nearest(tx, ty, 16, |i| knox_horde::ground::walkable(world.ground.cells[i] & 7))
            {
                let (wx, wy) = world.ground.centre(cell);
                return (wx, wy, 0);
            }
            return (p.x, p.y, 0);
        }
        let (ew, eh) = world.extent();
        (ew * 0.5, eh * 0.5, 0)
    }

    /// Drains up to `max_packets` incoming UDP datagrams and applies them to `sim`.
    pub fn poll_ingress(&mut self, sim: &mut KnoxSim, max_packets: usize) {
        let cur_tick = sim.core().tick;
        for _ in 0..max_packets {
            let (len, src) = match self.socket.recv_from(&mut self.recv_buf) {
                Ok(pair) => pair,
                Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                Err(_) => break,
            };
            self.stats.packets_in += 1;
            self.stats.bytes_in += len as u64;

            let (kind, body) = match verify_frame(&self.recv_buf[..len]) {
                Ok(v) => v,
                Err(_) => {
                    self.stats.invalid_packets += 1;
                    continue;
                }
            };

            match kind {
                PKT_HELLO => {
                    let Ok((nonce, req_id)) = decode_hello(body) else {
                        self.stats.invalid_packets += 1;
                        continue;
                    };
                    let pid = if let Some(&existing) = self.by_addr.get(&src) {
                        existing
                    } else {
                        if req_id != 0 && !self.sessions.contains_key(&req_id) {
                            req_id
                        } else {
                            while self.sessions.contains_key(&self.next_player_id) {
                                self.next_player_id = self.next_player_id.wrapping_add(1).max(1);
                            }
                            let id = self.next_player_id;
                            self.next_player_id = self.next_player_id.wrapping_add(1).max(1);
                            id
                        }
                    };

                    let spawn = Self::choose_spawn(sim, pid);
                    if sim.upsert_player(pid, spawn.0, spawn.1, spawn.2).is_none() {
                        continue;
                    }
                    let token = mix64(self.secret_salt ^ nonce ^ ((pid as u64) << 32));
                    self.by_addr.insert(src, pid);
                    self.sessions
                        .entry(pid)
                        .and_modify(|s| {
                            s.addr = src;
                            s.token = token;
                            s.last_heard_tick = cur_tick;
                        })
                        .or_insert_with(|| ClientSession {
                            player_id: pid,
                            addr: src,
                            token,
                            last_heard_tick: cur_tick,
                            aoi: ClientAoiState::default(),
                        });

                    encode_welcome(&mut self.send_buf, pid, token, cur_tick, spawn);
                    if self.socket.send_to(&self.send_buf, src).is_ok() {
                        self.stats.packets_out += 1;
                        self.stats.bytes_out += self.send_buf.len() as u64;
                    }
                }
                PKT_INPUT => {
                    let Ok((token, ack_tick, inp)) = decode_input(body) else {
                        self.stats.invalid_packets += 1;
                        continue;
                    };
                    let Some(sess) = self.sessions.get_mut(&inp.player_id) else {
                        self.stats.auth_failures += 1;
                        continue;
                    };
                    if sess.token != token {
                        self.stats.auth_failures += 1;
                        continue;
                    }
                    sess.addr = src;
                    sess.last_heard_tick = cur_tick;
                    if ack_tick > sess.aoi.acked_tick {
                        sess.aoi.acked_tick = ack_tick;
                    }
                    let _ = sim.submit_input(inp);
                }
                PKT_PING => {
                    let Ok((token, client_us, _)) = decode_ping_pong(body) else {
                        self.stats.invalid_packets += 1;
                        continue;
                    };
                    let Some(&pid) = self.by_addr.get(&src) else {
                        continue;
                    };
                    if self.sessions.get(&pid).is_some_and(|s| s.token == token) {
                        encode_ping_pong(&mut self.send_buf, true, token, client_us, cur_tick);
                        if self.socket.send_to(&self.send_buf, src).is_ok() {
                            self.stats.packets_out += 1;
                            self.stats.bytes_out += self.send_buf.len() as u64;
                        }
                    }
                }
                PKT_CHUNK_REQ => {
                    let Ok((token, cx, cy, known_rev)) = decode_chunk_req(body) else {
                        self.stats.invalid_packets += 1;
                        continue;
                    };
                    let Some(&pid) = self.by_addr.get(&src) else {
                        continue;
                    };
                    let Some(sess) = self.sessions.get_mut(&pid) else {
                        continue;
                    };
                    if sess.token != token {
                        self.stats.auth_failures += 1;
                        continue;
                    }
                    sess.last_heard_tick = cur_tick;
                    if let Some(chunk) = sim.core().chunks.chunk(cx, cy) {
                        if chunk.revision != known_rev {
                            encode_chunk_data(&mut self.send_buf, chunk);
                            if self.socket.send_to(&self.send_buf, src).is_ok() {
                                self.stats.packets_out += 1;
                                self.stats.bytes_out += self.send_buf.len() as u64;
                                self.stats.chunks_streamed += 1;
                            }
                        }
                    }
                }
                PKT_DISCONNECT => {
                    if let Some(pid) = self.by_addr.remove(&src) {
                        self.sessions.remove(&pid);
                        sim.remove_player(pid);
                    }
                }
                _ => {
                    self.stats.invalid_packets += 1;
                }
            }
        }
    }

    /// Broadcasts quantized delta AOI snapshots to connected clients (staggered smoothly across `snapshot_stride`).
    pub fn broadcast_snapshots(&mut self, sim: &mut KnoxSim) {
        let cur_tick = sim.core().tick;
        let stride = self.snapshot_stride.max(1);

        // Evict timed-out sessions cleanly
        let timeout = self.timeout_ticks;
        let mut stale = Vec::new();
        for (&pid, sess) in &self.sessions {
            if cur_tick.saturating_sub(sess.last_heard_tick) > timeout {
                stale.push((pid, sess.addr));
            }
        }
        for (pid, addr) in stale {
            self.sessions.remove(&pid);
            self.by_addr.remove(&addr);
            sim.remove_player(pid);
        }

        let core = sim.core();
        let horde = &sim.horde;
        for (&pid, sess) in &mut self.sessions {
            if ((pid as u64).wrapping_add(cur_tick)) % stride != 0 {
                continue;
            }
            let Some(v_slot) = core.players.slot_of(pid) else {
                continue;
            };
            let (written, suppressed) = self.aoi_scratch.pack_snapshot_for_player(
                core,
                horde,
                v_slot,
                self.aoi_chunks,
                &mut sess.aoi,
                &mut self.send_buf,
            );
            if self.socket.send_to(&self.send_buf, sess.addr).is_ok() {
                self.stats.packets_out += 1;
                self.stats.bytes_out += self.send_buf.len() as u64;
                self.stats.entities_replicated += written as u64;
                self.stats.entities_suppressed_delta_zero += suppressed as u64;
            }
        }
    }
}
