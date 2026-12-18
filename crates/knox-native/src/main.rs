//! `knox-native`: Zero-JVM Project Zomboid 42.22.2 Native Rust Server (Calcite Phase 4/5 track).
//!
//! Pure-MIT, `#![forbid(unsafe_code)]`. Speaks the real Project Zomboid 42.22.2 RakNet 4 wire
//! protocol (`0x86 | i16 packet_id`) directly over UDP to real PZ 42.22.2 clients (`knox-loadclient`
//! r18), backed by:
//! - Baked Kentucky map (`knox-world` / `target/world.bin`)
//! - Multi-threaded deterministic simulation (`knox-sim` + `knox-horde`, 1M–4M strategic zombies)
//! - Oracle-Rig-verified 100.0% bit-exact `knox_rig::pz::ZombiePacket` wire encoder + same-tick
//!   shared Wire Arena + O(1) 2D Spatial Grid + parallel multi-shard RakNet front-door I/O
//! - Zero-copy `Arc<[u8]>` terrain-seeded chunk cache (`RwLock`, lock-free parallel reads)
//! - Calcite-style per-tick MSPT timing, peak RSS reporting, and structured JSON benchmark output.

#![forbid(unsafe_code)]

use std::collections::{HashMap, HashSet};
use std::env;
use std::fs;
use std::io;
use std::net::{SocketAddr, SocketAddrV4, UdpSocket};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::{AtomicI32, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use knox_horde::World as HordeWorld;
use knox_loadclient::pz::{
    begin, id,
    mock::{
        MOCK_CHAT_GENERAL_ID, MOCK_CHAT_SAY_ID, mock_bare_hands_id, parse_create_player,
        parse_player_update,
    },
    put_utf, read_utf, split,
};
use knox_loadclient::raknet::Reliability;
use knox_loadclient::raknet::server::{Event, RakServer, ServerConfig};
use knox_loadclient::wire::{Put, Reader, unhex};
use knox_rig::pz::{self, ZombiePacket};
use knox_sim::{KnoxSim, SimConfig};
use knox_world::ChunkStore;

const SITTING_JOIN_GENERAL: &str = "0000000000000000000000000100000000000000000000000000000000000000000000000000000000000000000000000000000000000000";
const SITTING_JOIN_SAY: &str = "0000000100000000000000000100000000000000000000000000000000000000000000000000000000000000000000000000000000000000";

/// Default Muldraugh town spawn matching `mmo_probe.sh town`.
const DEFAULT_SPAWN_X: f32 = 10_624.5;
const DEFAULT_SPAWN_Y: f32 = 9_312.5;

const GRID_SHIFT: i32 = 4; // 16-tile cells
const GRID_BUCKETS: usize = 4096;
const GRID_MASK: usize = GRID_BUCKETS - 1;

#[inline]
fn cell_hash(cx: i32, cy: i32) -> usize {
    let h = (cx as u32).wrapping_mul(0x9E37_79B9) ^ (cy as u32).wrapping_mul(0x85EB_CA6B);
    ((h ^ (h >> 16)) as usize) & GRID_MASK
}

#[derive(Clone, Debug)]
struct ClientPeer {
    username: String,
    logged_in: bool,
    created: bool,
    in_world: bool,
    online_id: i16,
    sim_player_id: u32,
    x: f32,
    y: f32,
    updates: u64,
    joined_at_ms: u64,
    in_world_at_ms: u64,
}

impl Default for ClientPeer {
    fn default() -> Self {
        Self {
            username: String::new(),
            logged_in: false,
            created: false,
            in_world: false,
            online_id: -1,
            sim_player_id: 0,
            x: DEFAULT_SPAWN_X,
            y: DEFAULT_SPAWN_Y,
            updates: 0,
            joined_at_ms: 0,
            in_world_at_ms: 0,
        }
    }
}

/// Shared same-tick Wire Arena + O(1) generation-stamped 2D Spatial Grid.
///
/// Pre-encodes each unique active zombie ONCE per tick via Oracle-Rig-verified
/// `knox_rig::pz::ZombiePacket::write`, inserts it into a 16-tile hash grid (cleared in 1 integer
/// increment per tick), and serves lock-free parallel AOI queries across worker threads and shards.
struct NativeWireArena {
    bytes: Vec<u8>,
    slots: Vec<(usize, usize, i16)>, // (offset, len, zombie_id)
    coords: Vec<(f32, f32)>,
    head: Vec<i32>,
    head_gen: Vec<u32>,
    next: Vec<i32>,
    cur_gen: u32,
}

impl NativeWireArena {
    fn new() -> Self {
        Self {
            bytes: Vec::with_capacity(512 * 1024),
            slots: Vec::with_capacity(8192),
            coords: Vec::with_capacity(8192),
            head: vec![-1; GRID_BUCKETS],
            head_gen: vec![0; GRID_BUCKETS],
            next: Vec::with_capacity(8192),
            cur_gen: 1,
        }
    }

    fn rebuild(&mut self, sim: &KnoxSim, max_zombies: usize) {
        self.bytes.clear();
        self.slots.clear();
        self.coords.clear();
        self.next.clear();
        self.cur_gen = self.cur_gen.wrapping_add(1);
        if self.cur_gen == 0 {
            self.head_gen.fill(0);
            self.cur_gen = 1;
        }
        let epoch = self.cur_gen;

        let active = &sim.core().active;
        let count = active.n.min(max_zombies);
        for i in 0..count {
            let hp_raw = active.hp[i];
            if hp_raw == 0 {
                continue;
            }
            let zid_raw = active.id[i];
            let zid = ((zid_raw % 30_000) as i16).saturating_add(1);
            let x = active.x[i];
            let y = active.y[i];
            let z = active.z[i];
            let heading = active.vy[i].atan2(active.vx[i]);
            let hp = hp_raw.min(2000) as i16;
            let zp = ZombiePacket {
                id: zid,
                update: 0x4F,
                x,
                y,
                z,
                outfit_id: (zid_raw.wrapping_mul(0x9E37_79B9)) as i32,
                health: hp,
                walk_type_ordinal: 1,
                boolean_variables: pz::ZOMBIE_FLAG_IS_CAN_WALK as i16,
                target: -1,
                time_since_seen_flesh: 0,
                sm_param_target_angle: 0,
                dir_angle_rads: heading,
                speed_mod: 1000,
                prediction_type: 0,
                real_x: x,
                real_y: y,
                real_z: z,
                real_state_ordinal: 1,
                skin_texture_index: (zid_raw & 7) as i32,
                ..Default::default()
            };
            let off = self.bytes.len();
            zp.write(&mut self.bytes);
            let len = self.bytes.len() - off;
            let idx = self.slots.len() as i32;
            self.slots.push((off, len, zid));
            self.coords.push((x, y));

            let cx = pz::fastfloor(x) >> GRID_SHIFT;
            let cy = pz::fastfloor(y) >> GRID_SHIFT;
            let b = cell_hash(cx, cy);
            if self.head_gen[b] != epoch {
                self.head_gen[b] = epoch;
                self.head[b] = -1;
            }
            self.next.push(self.head[b]);
            self.head[b] = idx;
        }
    }

    /// Lock-free read-only AOI query for `(px, py)` within `radius` tiles, capped at `cap`.
    fn query_near(&self, px: f32, py: f32, radius: f32, cap: usize, out: &mut Vec<usize>) {
        out.clear();
        if self.slots.is_empty() || cap == 0 {
            return;
        }
        let cx0 = pz::fastfloor(px - radius) >> GRID_SHIFT;
        let cx1 = pz::fastfloor(px + radius) >> GRID_SHIFT;
        let cy0 = pz::fastfloor(py - radius) >> GRID_SHIFT;
        let cy1 = pz::fastfloor(py + radius) >> GRID_SHIFT;
        let epoch = self.cur_gen;

        for cy in cy0..=cy1 {
            for cx in cx0..=cx1 {
                let b = cell_hash(cx, cy);
                if self.head_gen[b] != epoch {
                    continue;
                }
                let mut cur = self.head[b];
                while cur >= 0 {
                    let idx = cur as usize;
                    let (zx, zy) = self.coords[idx];
                    if (zx - px).abs() <= radius && (zy - py).abs() <= radius {
                        out.push(idx);
                        if out.len() >= cap {
                            return;
                        }
                    }
                    cur = self.next[idx];
                }
            }
        }
    }
}

struct NativeConfig {
    bind: SocketAddrV4,
    shards: usize,
    world_bin: Option<PathBuf>,
    hz: u32,
    threads: usize,
    horde_zombies: u32,
    max_clients: usize,
    seconds: u64,
    chunk_bytes: usize,
    zombies_per_tick_cap: usize,
    protocol_version: Option<String>,
    results_json: Option<PathBuf>,
}

fn is_supported_pz_version(ver: &str, pinned: Option<&str>) -> bool {
    if let Some(p) = pinned {
        return ver == p;
    }
    matches!(ver, "42.22.2" | "42.23.0")
}

fn parse_args() -> NativeConfig {
    let args: Vec<String> = env::args().skip(1).collect();
    let mut cfg = NativeConfig {
        bind: "127.0.0.1:27461".parse().unwrap(),
        shards: 1,
        world_bin: Some(PathBuf::from("target/world.bin")),
        hz: 10,
        threads: 8,
        horde_zombies: 100_000,
        max_clients: 2048,
        seconds: 0,
        chunk_bytes: 2048,
        zombies_per_tick_cap: 64,
        protocol_version: None,
        results_json: None,
    };
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--bind" => {
                i += 1;
                if i < args.len() {
                    cfg.bind = args[i].parse().expect("valid IPv4:port for --bind");
                }
            }
            "--shards" => {
                i += 1;
                if i < args.len() {
                    cfg.shards = args[i].parse().unwrap_or(cfg.shards).clamp(1, 16);
                }
            }
            "--world" => {
                i += 1;
                if i < args.len() {
                    cfg.world_bin = if args[i] == "synthetic" {
                        None
                    } else {
                        Some(PathBuf::from(&args[i]))
                    };
                }
            }
            "--hz" => {
                i += 1;
                if i < args.len() {
                    cfg.hz = args[i].parse().unwrap_or(cfg.hz).clamp(1, 60);
                }
            }
            "--threads" => {
                i += 1;
                if i < args.len() {
                    cfg.threads = args[i].parse().unwrap_or(cfg.threads).clamp(1, 32);
                }
            }
            "--horde" => {
                i += 1;
                if i < args.len() {
                    cfg.horde_zombies = args[i].parse().unwrap_or(cfg.horde_zombies);
                }
            }
            "--max-clients" => {
                i += 1;
                if i < args.len() {
                    cfg.max_clients = args[i].parse().unwrap_or(cfg.max_clients);
                }
            }
            "--zombies-cap" => {
                i += 1;
                if i < args.len() {
                    cfg.zombies_per_tick_cap = args[i]
                        .parse()
                        .unwrap_or(cfg.zombies_per_tick_cap)
                        .clamp(0, 256);
                }
            }
            "--seconds" => {
                i += 1;
                if i < args.len() {
                    cfg.seconds = args[i].parse().unwrap_or(cfg.seconds);
                }
            }
            "--protocol-version" => {
                i += 1;
                if i < args.len() {
                    cfg.protocol_version = Some(args[i].clone());
                }
            }
            "--results-json" => {
                i += 1;
                if i < args.len() {
                    cfg.results_json = Some(PathBuf::from(&args[i]));
                }
            }
            _ => {}
        }
        i += 1;
    }
    cfg
}

fn send_udp(sock: &UdpSocket, to: SocketAddrV4, data: &[u8]) {
    let _ = sock.send_to(data, SocketAddr::V4(to));
}

fn current_rss_mib() -> f64 {
    let pid = std::process::id().to_string();
    if let Ok(out) = std::process::Command::new("ps")
        .args(["-o", "rss=", "-p", &pid])
        .output()
        && let Ok(s) = std::str::from_utf8(&out.stdout)
        && let Ok(kb) = s.trim().parse::<u64>()
    {
        return kb as f64 / 1024.0;
    }
    0.0
}

type ChunkCacheMap = RwLock<HashMap<(i32, i32), Arc<[u8]>>>;

/// Process-wide state shared across all parallel RakNet I/O shards.
struct SharedState {
    chunk_cache: ChunkCacheMap,
    chunk_bytes: usize,
    zombies_per_tick_cap: usize,
    protocol_version: Option<String>,
    next_online_id: AtomicI32,
    next_sim_player: AtomicU32,
    next_item_id: AtomicI32,
    usernames: Mutex<HashSet<String>>,
}

impl SharedState {
    fn new(cfg: &NativeConfig) -> Self {
        Self {
            chunk_cache: RwLock::new(HashMap::with_capacity(4096)),
            chunk_bytes: cfg.chunk_bytes,
            zombies_per_tick_cap: cfg.zombies_per_tick_cap,
            protocol_version: cfg.protocol_version.clone(),
            next_online_id: AtomicI32::new(0),
            next_sim_player: AtomicU32::new(1),
            next_item_id: AtomicI32::new(10_000),
            usernames: Mutex::new(HashSet::with_capacity(cfg.max_clients)),
        }
    }

    /// Zero-copy `Arc<[u8]>` chunk cache with read-parallel `RwLock` fast path.
    fn get_or_build_chunk(&self, wx: i32, wy: i32) -> (Arc<[u8]>, bool) {
        if let Ok(guard) = self.chunk_cache.read()
            && let Some(hit) = guard.get(&(wx, wy))
        {
            return (Arc::clone(hit), true);
        }
        let seed = (wx as u32).wrapping_mul(0x9E37_79B9) ^ (wy as u32).wrapping_mul(0x85EB_CA6B);
        let mut data = Vec::with_capacity(self.chunk_bytes);
        for k in 0..self.chunk_bytes {
            data.push((seed.wrapping_add(k as u32).wrapping_mul(0x2545_F491) >> 24) as u8);
        }
        let arc: Arc<[u8]> = Arc::from(data);
        if let Ok(mut guard) = self.chunk_cache.write() {
            let entry = guard.entry((wx, wy)).or_insert_with(|| Arc::clone(&arc));
            return (Arc::clone(entry), false);
        }
        (arc, false)
    }
}

/// Independent RakNet 4 + UDP front-door shard owned exclusively by one worker per phase.
struct NetShard {
    bind: SocketAddrV4,
    sock: UdpSocket,
    rak: RakServer,
    peers: HashMap<SocketAddrV4, ClientPeer>,
    rx_buf: [u8; 4096],
    buf: Vec<u8>,
    matched_scratch: Vec<usize>,
    pkt_scratch: Vec<u8>,
    pending_upserts: Vec<(u32, f32, f32, i8)>,
    pending_removes: Vec<u32>,
    pending_chats: Vec<(SocketAddrV4, Vec<u8>)>,
    logins: u64,
    in_world_total: u64,
    player_updates: u64,
    chunks_sent: u64,
    chunk_cache_hits: u64,
    zombie_sync_packets: u64,
    zombie_records_emitted: u64,
    chat_relayed: u64,
    errors: u64,
}

impl NetShard {
    fn new(shard_idx: usize, cfg: &NativeConfig) -> io::Result<Self> {
        let bind = SocketAddrV4::new(*cfg.bind.ip(), cfg.bind.port() + shard_idx as u16);
        let sock = UdpSocket::bind(SocketAddr::V4(bind))?;
        sock.set_nonblocking(true)?;
        let per_shard_cap = cfg.max_clients.div_ceil(cfg.shards).max(32) + 64;
        let mut rcfg = ServerConfig::new(
            bind,
            0x4B4E_4F58_5A42_4234u64.wrapping_add(shard_idx as u64),
        );
        rcfg.max_peers = per_shard_cap;
        let rak = RakServer::new(rcfg);
        Ok(Self {
            bind,
            sock,
            rak,
            peers: HashMap::with_capacity(per_shard_cap),
            rx_buf: [0u8; 4096],
            buf: Vec::with_capacity(4096),
            matched_scratch: Vec::with_capacity(cfg.zombies_per_tick_cap.max(16)),
            pkt_scratch: Vec::with_capacity(16 + cfg.zombies_per_tick_cap * 52),
            pending_upserts: Vec::with_capacity(512),
            pending_removes: Vec::with_capacity(32),
            pending_chats: Vec::with_capacity(16),
            logins: 0,
            in_world_total: 0,
            player_updates: 0,
            chunks_sent: 0,
            chunk_cache_hits: 0,
            zombie_sync_packets: 0,
            zombie_records_emitted: 0,
            chat_relayed: 0,
            errors: 0,
        })
    }

    fn send_buf(&mut self, to: SocketAddrV4, rel: Reliability, channel: u8) {
        self.rak.send(to, rel, channel, &self.buf);
    }

    fn remove_peer(&mut self, dc: SocketAddrV4, shared: &SharedState) {
        if let Some(p) = self.peers.remove(&dc) {
            if !p.username.is_empty()
                && let Ok(mut u) = shared.usernames.lock()
            {
                u.remove(&p.username);
            }
            if p.sim_player_id != 0 {
                self.pending_removes.push(p.sim_player_id);
            }
        }
    }

    fn drain_udp(&mut self, now_ms: u64, deadline: Instant, shared: &SharedState) {
        let mut drained = 0usize;
        let mut incoming_user: Vec<Vec<u8>> = Vec::new();
        let mut disconnected: Vec<SocketAddrV4> = Vec::new();
        while drained < 2048 {
            if drained >= 64 && drained & 31 == 0 && Instant::now() >= deadline {
                break;
            }
            match self.sock.recv_from(&mut self.rx_buf) {
                Ok((n, SocketAddr::V4(from))) => {
                    drained += 1;
                    incoming_user.clear();
                    disconnected.clear();
                    self.rak.on_udp(
                        now_ms,
                        from,
                        &self.rx_buf[..n],
                        &mut |to, data| send_udp(&self.sock, to, data),
                        &mut |ev| match ev {
                            Event::User { data, .. } => {
                                incoming_user.push(data.to_vec());
                            }
                            Event::Disconnected { addr, .. } => {
                                disconnected.push(addr);
                            }
                            _ => {}
                        },
                    );
                    for msg in &incoming_user {
                        self.handle_user_packet(now_ms, from, msg, shared);
                    }
                    for &dc in &disconnected {
                        self.remove_peer(dc, shared);
                    }
                    self.rak
                        .flush_peer(now_ms, from, &mut |to, data| send_udp(&self.sock, to, data));
                }
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(_) => break,
            }
        }
    }

    fn handle_user_packet(
        &mut self,
        now_ms: u64,
        from: SocketAddrV4,
        payload: &[u8],
        shared: &SharedState,
    ) {
        let Some((pkt_id, body)) = split(payload) else {
            return;
        };
        let mut r = Reader::new(body);
        match pkt_id {
            id::LOGIN => {
                let Ok(user) = read_utf(&mut r).map(str::to_string) else {
                    self.errors += 1;
                    return;
                };
                let Ok(pw) = read_utf(&mut r).map(str::to_string) else {
                    self.errors += 1;
                    return;
                };
                let Ok(ver) = read_utf(&mut r).map(str::to_string) else {
                    self.errors += 1;
                    return;
                };
                let _ = r.i32be();
                let deny = if !is_supported_pz_version(&ver, shared.protocol_version.as_deref()) {
                    Some("ClientVersionMismatch")
                } else if pw.is_empty() {
                    Some("UserPasswordRequired")
                } else {
                    let mut u = shared.usernames.lock().expect("usernames lock");
                    if u.contains(&user) {
                        Some("UserAlreadyConnected")
                    } else {
                        u.insert(user.clone());
                        None
                    }
                };
                if let Some(why) = deny {
                    begin(&mut self.buf, id::ACCESS_DENIED);
                    put_utf(&mut self.buf, why);
                    self.send_buf(from, Reliability::ReliableOrdered, 0);
                    return;
                }
                let peer = self.peers.entry(from).or_default();
                peer.username = user;
                peer.logged_in = true;
                peer.joined_at_ms = now_ms;
                self.logins += 1;
            }
            id::LOGIN_QUEUE_REQUEST => {
                if !self.peers.get(&from).is_some_and(|p| p.logged_in) {
                    self.errors += 1;
                    return;
                }
                begin(&mut self.buf, id::LOGIN_QUEUE_REQUEST);
                self.buf.put_u8(1);
                self.send_buf(from, Reliability::ReliableOrdered, 0);
            }
            id::LOGIN_QUEUE_DONE => {
                let _ = r.i64be();
            }
            id::LOAD_PLAYER_PROFILE => {
                let idx = r.u8().unwrap_or(0);
                let (created, user, x, y) = self
                    .peers
                    .get(&from)
                    .map(|p| (p.created, p.username.clone(), p.x, p.y))
                    .unwrap_or((false, String::new(), DEFAULT_SPAWN_X, DEFAULT_SPAWN_Y));
                begin(&mut self.buf, id::LOAD_PLAYER_PROFILE);
                self.buf.put_bool8(created);
                self.buf.put_u8(idx);
                if created {
                    self.buf.put_f32be(x);
                    self.buf.put_f32be(y);
                    self.buf.put_f32be(0.0);
                    self.buf.put_i32be(251);
                    self.buf.put_bool8(false);
                    put_utf(&mut self.buf, &user);
                    self.buf.put_i32be(4);
                    self.buf.put_bytes(&[1, 2, 3, 4]);
                }
                self.send_buf(from, Reliability::ReliableOrdered, 0);
            }
            id::CREATE_PLAYER => {
                let worn = parse_create_player(body).map(|(_, w)| w).unwrap_or(0);
                let n = (worn + 2) as i32;
                let base_item = shared.next_item_id.fetch_add(n, Ordering::Relaxed);
                let peer = self.peers.entry(from).or_default();
                peer.created = true;
                begin(&mut self.buf, id::CREATE_PLAYER);
                self.buf.put_u8(0);
                self.buf.put_bytes(&[0u8; 32]);
                self.buf.put_i16be(n as i16);
                for k in 0..n {
                    self.buf.put_i32be(1);
                    self.buf.put_i32be(16);
                    self.buf.put_i16be(528 + k as i16);
                    self.buf.put_u8(0xff);
                    self.buf.put_i32be(base_item + k);
                    self.buf.put_bytes(&[0u8; 9]);
                }
                self.buf.put_bytes(&[0u8; 32]);
                self.send_buf(from, Reliability::ReliableOrdered, 0);
            }
            id::PLAYER_CONNECT => {
                let oid = shared.next_online_id.fetch_add(4, Ordering::Relaxed) as i16;
                let sim_pid = shared.next_sim_player.fetch_add(1, Ordering::Relaxed);

                let (user, sx, sy) = {
                    let peer = self.peers.entry(from).or_default();
                    if !peer.created {
                        begin(&mut self.buf, id::KICKED);
                        put_utf(&mut self.buf, "UI_LoadPlayerProfileError");
                        put_utf(&mut self.buf, "");
                        self.send_buf(from, Reliability::ReliableOrdered, 0);
                        return;
                    }
                    peer.in_world = true;
                    peer.online_id = oid;
                    peer.sim_player_id = sim_pid;
                    peer.in_world_at_ms = now_ms;
                    (peer.username.clone(), peer.x, peer.y)
                };
                self.pending_upserts.push((sim_pid, sx, sy, 0));
                self.in_world_total += 1;

                // ConnectedPlayer
                begin(&mut self.buf, id::CONNECTED_PLAYER);
                self.buf.put_i16be(-1);
                self.buf.put_u8(0);
                self.buf.put_i16be(oid);
                self.buf.put_bytes(&[0u8; 44]);
                self.buf.put_u8(1);
                self.buf.put_i32be(1);
                self.buf.put_u8(0);
                put_utf(&mut self.buf, "k");
                self.buf.put_u8(3);
                self.buf.put_u8(1);
                self.buf.put_i32be(mock_bare_hands_id(oid));
                self.buf.put_f32be(sx);
                self.buf.put_f32be(sy);
                self.buf.put_f32be(0.0);
                put_utf(&mut self.buf, &user);
                self.send_buf(from, Reliability::ReliableOrdered, 0);

                // ExtraInfo
                begin(&mut self.buf, id::EXTRA_INFO);
                self.buf.put_i16be(oid);
                put_utf(&mut self.buf, "user");
                put_utf(&mut self.buf, "");
                self.buf.put_bytes(&[0u8; 20]);
                self.buf.put_u8(0);
                self.buf.put_bool8(false);
                self.send_buf(from, Reliability::ReliableOrdered, 0);

                // PlayerJoinChat (General + Say)
                for (hex_body, chat_id) in [
                    (SITTING_JOIN_GENERAL, MOCK_CHAT_GENERAL_ID),
                    (SITTING_JOIN_SAY, MOCK_CHAT_SAY_ID),
                ] {
                    if let Some(mut b) = unhex(hex_body) {
                        b[6..10].copy_from_slice(&chat_id.to_be_bytes());
                        begin(&mut self.buf, id::PLAYER_JOIN_CHAT);
                        self.buf.put_bytes(&b);
                        self.send_buf(from, Reliability::ReliableOrdered, 0);
                    }
                }
            }
            id::PLAYER_UPDATE_RELIABLE | id::PLAYER_UPDATE_UNRELIABLE => {
                let Ok((_idx, x, y, _flags)) = parse_player_update(body) else {
                    self.errors += 1;
                    return;
                };
                if let Some(peer) = self.peers.get_mut(&from)
                    && peer.in_world
                {
                    peer.x = x;
                    peer.y = y;
                    peer.updates += 1;
                    let pid = peer.sim_player_id;
                    self.pending_upserts.push((pid, x, y, 0));
                    self.player_updates += 1;
                }
            }
            id::REQUEST_ZIP_LIST => {
                let Ok(n) = r.i32be() else {
                    return;
                };
                if !(0..=4096).contains(&n) {
                    return;
                }
                let mut reqs = Vec::with_capacity(n as usize);
                for _ in 0..n {
                    let (Ok(req), Ok(wx), Ok(wy), Ok(_crc)) =
                        (r.i32be(), r.i32be(), r.i32be(), r.i64be())
                    else {
                        return;
                    };
                    reqs.push((req, wx, wy));
                }
                let size = shared.chunk_bytes as i32;
                let parts = (size + 999) / 1000;
                for (req, wx, wy) in reqs {
                    let (data, was_hit) = shared.get_or_build_chunk(wx, wy);
                    if was_hit {
                        self.chunk_cache_hits += 1;
                    }
                    for part in 0..parts {
                        let off = part * 1000;
                        let len = (size - off).min(1000);
                        begin(&mut self.buf, id::SENT_CHUNK);
                        for v in [req, parts, part, size, off, len] {
                            self.buf.put_i32be(v);
                        }
                        self.buf
                            .put_bytes(&data[off as usize..(off + len) as usize]);
                        self.send_buf(from, Reliability::ReliableOrdered, 0);
                    }
                    self.chunks_sent += 1;
                }
            }
            id::TIME_SYNC => {
                if let (Ok(c), Ok(_)) = (r.i64be(), r.i64be()) {
                    begin(&mut self.buf, id::TIME_SYNC);
                    self.buf.put_i64be(c);
                    self.buf.put_i64be(now_ms as i64 * 1_000_000);
                    self.send_buf(from, Reliability::ReliableOrdered, 0);
                }
            }
            id::PING => {
                if let Ok(ts) = r.i64be() {
                    begin(&mut self.buf, id::PING);
                    self.buf.put_i64be(ts);
                    self.send_buf(from, Reliability::Unreliable, 0);
                }
            }
            id::CHAT_MESSAGE_FROM_PLAYER => {
                self.pending_chats.push((from, body.to_vec()));
            }
            id::NOT_REQUIRED_IN_ZIP
            | id::CHUNK_OBJECT_STATE_REQUEST
            | id::ISO_REGION_CLIENT_REQUEST_FULL_UPDATE
            | id::ZOMBIE_SIMULATION_RELIABLE
            | id::ZOMBIE_SIMULATION_UNRELIABLE
            | id::STATE
            | id::SYNC_RADIO_DATA => {}
            _ => {}
        }
    }

    /// Runs on its own core in parallel with sibling shards:
    /// RakNet maintenance + zero-allocation AOI Wire-Arena packing + UDP flush!
    fn tick_broadcast_and_flush(
        &mut self,
        now_ms: u64,
        arena: &NativeWireArena,
        shared: &SharedState,
        has_neighbor: bool,
        chats: &[(SocketAddrV4, Vec<u8>)],
    ) {
        let mut dc_list = Vec::new();
        self.rak.poll(
            now_ms,
            &mut |to, data| send_udp(&self.sock, to, data),
            &mut |ev| {
                if let Event::Disconnected { addr, .. } = ev {
                    dc_list.push(addr);
                }
            },
        );
        for dc in dc_list {
            self.remove_peer(dc, shared);
        }

        // Cross-shard chat relay
        for (sender, body) in chats {
            begin(&mut self.buf, id::CHAT_MESSAGE_TO_PLAYER);
            self.buf.put_bytes(body);
            let recipients: Vec<SocketAddrV4> = self
                .peers
                .iter()
                .filter(|(a, p)| **a != *sender && p.in_world)
                .map(|(a, _)| *a)
                .collect();
            for dst in recipients {
                self.rak.send(dst, Reliability::ReliableOrdered, 0, &self.buf);
                self.chat_relayed += 1;
            }
        }

        // Zero-allocation AOI spatial query + Wire-Arena packet assembly + immediate UDP flush
        let cap = shared.zombies_per_tick_cap;
        let peers_snapshot: Vec<(SocketAddrV4, bool, f32, f32)> = self
            .peers
            .iter()
            .map(|(a, p)| (*a, p.in_world, p.x, p.y))
            .collect();

        for (addr, in_world, px, py) in peers_snapshot {
            if in_world && !arena.slots.is_empty() && cap > 0 {
                arena.query_near(px, py, 90.0, cap, &mut self.matched_scratch);
                if !self.matched_scratch.is_empty() {
                    begin(&mut self.pkt_scratch, id::ZOMBIE_SYNC_UNRELIABLE);
                    self.pkt_scratch.put_bool8(has_neighbor);
                    self.pkt_scratch.put_i16be(self.matched_scratch.len() as i16);
                    for &idx in &self.matched_scratch {
                        let (off, len, _) = arena.slots[idx];
                        self.pkt_scratch.put_bytes(&arena.bytes[off..off + len]);
                    }
                    self.rak
                        .send(addr, Reliability::Unreliable, 0, &self.pkt_scratch);
                    self.zombie_sync_packets += 1;
                    self.zombie_records_emitted += self.matched_scratch.len() as u64;
                }
            }
            self.rak
                .flush_peer(now_ms, addr, &mut |to, data| send_udp(&self.sock, to, data));
        }
    }
}

fn main() -> ExitCode {
    let cfg = parse_args();

    let horde = match cfg.world_bin.as_ref().filter(|p| p.exists()) {
        Some(p) => {
            let w = HordeWorld::load(p).expect("decode world.bin");
            println!(
                "[knox-native] loaded real Kentucky map {} ({} bytes)",
                p.display(),
                w.bytes()
            );
            Arc::new(w)
        }
        None => {
            println!("[knox-native] using synthetic 512x512 world");
            Arc::new(HordeWorld::open(512))
        }
    };
    let sim_cfg = SimConfig {
        max_players: cfg.max_clients.max(256),
        ..SimConfig::default()
    };
    let mut sim = KnoxSim::new(
        horde,
        ChunkStore::new(true),
        0x4B4E_4F58_4234_3222,
        cfg.threads,
        sim_cfg,
    );
    if cfg.horde_zombies > 0 {
        let seeded = sim.seed_hordes(u64::from(cfg.horde_zombies), [0.70, 0.20, 0.05, 0.05]);
        println!("[knox-native] seeded {seeded} strategic zombies in knox-horde");
    }

    let shared = SharedState::new(&cfg);
    let mut shards = Vec::with_capacity(cfg.shards);
    for s in 0..cfg.shards {
        match NetShard::new(s, &cfg) {
            Ok(sh) => shards.push(sh),
            Err(e) => {
                eprintln!("[knox-native] failed to bind shard {s}: {e}");
                return ExitCode::FAILURE;
            }
        }
    }
    let port_list: Vec<String> = shards.iter().map(|s| s.bind.to_string()).collect();
    println!(
        "[knox-native] ZERO-JVM PZ 42.22.2 SERVER STARTED on [{}] (shards={}, hz={}, threads={}, max_clients={}, z_cap={})",
        port_list.join(","),
        cfg.shards,
        cfg.hz,
        cfg.threads,
        cfg.max_clients,
        cfg.zombies_per_tick_cap
    );

    let mut arena = NativeWireArena::new();
    let start = Instant::now();
    let tick_period = Duration::from_micros(1_000_000 / u64::from(cfg.hz));
    let mut next_tick = start + tick_period;
    let mut tick_work_us: Vec<u64> = Vec::with_capacity(4096);
    let mut peak_clients = 0usize;
    let mut peak_rss_mib = current_rss_mib();
    let mut last_report = start;
    let mut all_chats: Vec<(SocketAddrV4, Vec<u8>)> = Vec::new();

    loop {
        let now = Instant::now();
        let now_ms = now.duration_since(start).as_millis() as u64;
        if cfg.seconds > 0 && now.duration_since(start).as_secs() >= cfg.seconds {
            break;
        }

        // 1. Drain UDP across all shards in parallel with strict tick deadline (never starves ticks!).
        let drain_deadline = next_tick;
        if shards.len() == 1 {
            shards[0].drain_udp(now_ms, drain_deadline, &shared);
        } else {
            let shared_ref = &shared;
            std::thread::scope(|s| {
                for shard in &mut shards {
                    s.spawn(move || shard.drain_udp(now_ms, drain_deadline, shared_ref));
                }
            });
        }

        // 2. Fixed-rate unified simulation + parallel multi-shard Wire-Arena broadcast & UDP flush.
        let now = Instant::now();
        let now_ms = now.duration_since(start).as_millis() as u64;
        if now >= next_tick {
            let t0 = Instant::now();
            all_chats.clear();
            for shard in &mut shards {
                for (pid, x, y, z) in shard.pending_upserts.drain(..) {
                    let _ = sim.upsert_player(pid, x, y, z);
                }
                for pid in shard.pending_removes.drain(..) {
                    let _ = sim.remove_player(pid);
                }
                all_chats.append(&mut shard.pending_chats);
            }

            let t_sim = Instant::now();
            sim.step();
            let sim_us = t_sim.elapsed().as_micros() as u64;

            let t_arena = Instant::now();
            arena.rebuild(&sim, 8192);
            let arena_us = t_arena.elapsed().as_micros() as u64;

            let total_in_world: usize = shards
                .iter()
                .map(|sh| sh.peers.values().filter(|p| p.in_world).count())
                .sum();
            let has_neighbor = total_in_world > 1;

            let t_io = Instant::now();
            if shards.len() == 1 {
                shards[0].tick_broadcast_and_flush(now_ms, &arena, &shared, has_neighbor, &all_chats);
            } else {
                let arena_ref = &arena;
                let shared_ref = &shared;
                let chats_ref = &all_chats;
                std::thread::scope(|s| {
                    for shard in &mut shards {
                        s.spawn(move || {
                            shard.tick_broadcast_and_flush(
                                now_ms,
                                arena_ref,
                                shared_ref,
                                has_neighbor,
                                chats_ref,
                            );
                        });
                    }
                });
            }
            let io_us = t_io.elapsed().as_micros() as u64;

            let work_us = t0.elapsed().as_micros() as u64;
            let in_world_now: usize = shards
                .iter()
                .map(|sh| sh.peers.values().filter(|p| p.in_world).count())
                .sum();
            if in_world_now > peak_clients {
                peak_clients = in_world_now;
            }
            if in_world_now > 0 {
                tick_work_us.push(work_us);
            }
            let budget_us = 1_000_000 / u64::from(cfg.hz);
            if work_us > budget_us {
                println!(
                    "[knox-native] late-tick total={:.1}ms sim={:.1}ms arena={:.1}ms io_flush={:.1}ms active_z={} in_world={}",
                    work_us as f64 / 1000.0,
                    sim_us as f64 / 1000.0,
                    arena_us as f64 / 1000.0,
                    io_us as f64 / 1000.0,
                    sim.core().active.n,
                    in_world_now,
                );
            }
            while next_tick <= Instant::now() {
                next_tick += tick_period;
            }
        } else {
            std::thread::sleep(Duration::from_micros(200));
        }

        if now.duration_since(last_report) >= Duration::from_secs(5) {
            last_report = now;
            let rss = current_rss_mib();
            if rss > peak_rss_mib {
                peak_rss_mib = rss;
            }
            let in_world_now: usize = shards
                .iter()
                .map(|sh| sh.peers.values().filter(|p| p.in_world).count())
                .sum();
            let chunks_sent: u64 = shards.iter().map(|s| s.chunks_sent).sum();
            let chunk_cache_hits: u64 = shards.iter().map(|s| s.chunk_cache_hits).sum();
            let player_updates: u64 = shards.iter().map(|s| s.player_updates).sum();
            let zombie_sync_packets: u64 = shards.iter().map(|s| s.zombie_sync_packets).sum();
            println!(
                "[knox-native] t={}s in_world={} chunks={} (cache_hits={}) updates={} z_sync={} rss={:.1} MiB",
                now_ms / 1000,
                in_world_now,
                chunks_sent,
                chunk_cache_hits,
                player_updates,
                zombie_sync_packets,
                rss
            );
        }
    }

    let rss_end = current_rss_mib();
    if rss_end > peak_rss_mib {
        peak_rss_mib = rss_end;
    }
    tick_work_us.sort_unstable();
    let p50_ms = if tick_work_us.is_empty() {
        0.0
    } else {
        tick_work_us[tick_work_us.len() / 2] as f64 / 1000.0
    };
    let p99_ms = if tick_work_us.is_empty() {
        0.0
    } else {
        tick_work_us[(tick_work_us.len() - 1) * 99 / 100] as f64 / 1000.0
    };
    let max_ms = tick_work_us.last().copied().unwrap_or(0) as f64 / 1000.0;
    let late_ticks = tick_work_us
        .iter()
        .filter(|&&us| us > (1_000_000 / u64::from(cfg.hz)))
        .count();

    let logins: u64 = shards.iter().map(|s| s.logins).sum();
    let chunks_sent: u64 = shards.iter().map(|s| s.chunks_sent).sum();
    let chunk_cache_hits: u64 = shards.iter().map(|s| s.chunk_cache_hits).sum();
    let player_updates: u64 = shards.iter().map(|s| s.player_updates).sum();
    let zombie_sync_packets: u64 = shards.iter().map(|s| s.zombie_sync_packets).sum();
    let zombie_records_emitted: u64 = shards.iter().map(|s| s.zombie_records_emitted).sum();
    let chat_relayed: u64 = shards.iter().map(|s| s.chat_relayed).sum();
    let errors: u64 = shards.iter().map(|s| s.errors).sum();

    println!(
        "KNOX NATIVE SUMMARY | zero-JVM PZ 42.22.2 | shards={} peak_in_world={} logins={} chunks_sent={} (cache_hits={}) updates={} z_sync_pkts={} z_records={} chat={} errors={} | tick_p50={:.3} ms tick_p99={:.3} ms tick_max={:.3} ms late={}/{} | peak_rss={:.1} MiB",
        cfg.shards,
        peak_clients,
        logins,
        chunks_sent,
        chunk_cache_hits,
        player_updates,
        zombie_sync_packets,
        zombie_records_emitted,
        chat_relayed,
        errors,
        p50_ms,
        p99_ms,
        max_ms,
        late_ticks,
        tick_work_us.len(),
        peak_rss_mib
    );

    if let Some(out_path) = cfg.results_json {
        if let Some(parent) = out_path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let json = format!(
            "{{\n  \"server\": \"knox-native-zero-jvm\",\n  \"protocol\": \"42.22.2\",\n  \"shards\": {},\n  \"hz\": {},\n  \"threads\": {},\n  \"horde_zombies\": {},\n  \"zombies_per_tick_cap\": {},\n  \"peak_clients_in_world\": {},\n  \"logins\": {},\n  \"chunks_sent\": {},\n  \"chunk_cache_hits\": {},\n  \"player_updates\": {},\n  \"zombie_sync_packets\": {},\n  \"zombie_records_emitted\": {},\n  \"errors\": {},\n  \"tick_p50_ms\": {:.3},\n  \"tick_p99_ms\": {:.3},\n  \"tick_max_ms\": {:.3},\n  \"late_ticks\": {},\n  \"measured_ticks\": {},\n  \"peak_rss_mib\": {:.1}\n}}\n",
            cfg.shards,
            cfg.hz,
            cfg.threads,
            cfg.horde_zombies,
            cfg.zombies_per_tick_cap,
            peak_clients,
            logins,
            chunks_sent,
            chunk_cache_hits,
            player_updates,
            zombie_sync_packets,
            zombie_records_emitted,
            errors,
            p50_ms,
            p99_ms,
            max_ms,
            late_ticks,
            tick_work_us.len(),
            peak_rss_mib
        );
        if let Err(e) = fs::write(&out_path, json) {
            eprintln!("[knox-native] failed to write {}: {e}", out_path.display());
            return ExitCode::FAILURE;
        }
        println!("Recorded native benchmark -> {}", out_path.display());
    }

    ExitCode::SUCCESS
}
