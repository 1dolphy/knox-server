//! Offline replay of a real-server capture: a `knox-udp-recorder relay` log, one datagram per
//! line (`<ms> <c2s|s2c> <client#> <len> <hex>`), or a message log in the same format with
//! whole messages (`tests/fixtures/real-server-login.msgs`).
//!
//! Two checks, neither needing a server:
//!
//! - **Server side.** The real server's messages to one client, in capture order and at their
//!   capture times, go through this crate's player state machine ([`Brain`]). Every message
//!   type the player reads must parse, and the login must walk the same phases to the world
//!   as the captured client did.
//! - **Client side.** The captured client's messages (the game's own load tester, when the
//!   capture is of `FakeClientManager`) go through the strict parser of the offline mock
//!   server, which was written from the same notes as this client. A parse error there means
//!   the notes, and so this client, disagree with what the game itself sends.
//!
//! Neither check proves the server accepts what *this* client sends; only a live run does.

use crate::player::{Brain, Phase, PlayerConfig};
use crate::pz::{self, id};
use crate::raknet::client::Event;
use crate::raknet::reliability::{Session, FLAG_VALID};
use crate::wire::{hex, unhex};
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::net::{Ipv4Addr, SocketAddrV4};

pub struct Datagram {
    pub ms: u64,
    pub c2s: bool,
    pub client: usize,
    pub data: Vec<u8>,
}

/// One whole message: an offline (unconnected) RakNet datagram, or a message reassembled from
/// the connected datagrams of one (client, direction).
pub struct Message {
    pub ms: u64,
    pub c2s: bool,
    pub client: usize,
    pub offline: bool,
    pub bytes: Vec<u8>,
}

/// Parses log lines `<ms> <c2s|s2c> <client#> <len> <hex>`; `#` lines and malformed lines are
/// skipped. Works for datagram logs and message logs alike.
pub fn parse_log(text: &str) -> Vec<Datagram> {
    let mut v = Vec::new();
    for line in text.lines() {
        if line.starts_with('#') {
            continue;
        }
        let p: Vec<&str> = line.split_whitespace().collect();
        if p.len() < 5 {
            continue;
        }
        let (Ok(ms), Ok(client), Some(data)) = (p[0].parse(), p[2].parse(), unhex(p[4])) else { continue };
        v.push(Datagram { ms, c2s: p[1] == "c2s", client, data });
    }
    v
}

/// Reassembles whole messages from datagrams: one receiving RakNet session per (client,
/// direction). Returns the messages and the number of datagrams that did not decode.
pub fn messages(dgs: &[Datagram]) -> (Vec<Message>, u64) {
    let mut sessions: BTreeMap<(usize, bool), Session> = BTreeMap::new();
    let mut out = Vec::new();
    for d in dgs {
        if d.data.is_empty() {
            continue;
        }
        if d.data[0] & FLAG_VALID == 0 {
            out.push(Message { ms: d.ms, c2s: d.c2s, client: d.client, offline: true, bytes: d.data.clone() });
            continue;
        }
        let s = sessions.entry((d.client, d.c2s)).or_insert_with(|| Session::new(1492, d.ms));
        s.on_datagram(d.ms, &d.data, &mut |m| {
            out.push(Message { ms: d.ms, c2s: d.c2s, client: d.client, offline: false, bytes: m.to_vec() })
        });
        s.poll_transmit(d.ms, &mut |_| {}); // drains the receive-side ACK bookkeeping
    }
    let bad = sessions.values().map(|s| s.stats.decode_errors).sum();
    (out, bad)
}

/// Message log lines (the fixture format): whole messages as `<ms> <dir> <client> <len> <hex>`.
pub fn parse_messages(text: &str) -> Vec<Message> {
    parse_log(text)
        .into_iter()
        .map(|d| Message { ms: d.ms, c2s: d.c2s, client: d.client, offline: false, bytes: d.data })
        .collect()
}

pub fn write_message_line(out: &mut String, m: &Message) {
    let _ = writeln!(out, "{} {} {} {} {}", m.ms, if m.c2s { "c2s" } else { "s2c" }, m.client, m.bytes.len(), hex(&m.bytes));
}

#[derive(Default, Debug, Clone)]
pub struct TypeCount {
    pub n: u64,
    pub errors: u64,
    /// The checker does not model this type (not an error).
    pub unmodelled: bool,
    pub first_error: Option<String>,
}

#[derive(Debug, Default)]
pub struct ServerReplay {
    /// Phase changes, ms after the captured client's Login.
    pub phases: Vec<(u64, Phase)>,
    /// The player's position as each phase began.
    pub positions: Vec<(Phase, f32, f32, f32)>,
    /// The server's PZ messages fed to the player, by type.
    pub by_type: BTreeMap<u16, TypeCount>,
    /// What the player queued in answer, by type.
    pub sent: BTreeMap<u16, u64>,
    /// The first sends in order: (ms after Login, type).
    pub first_sent: Vec<(u64, u16)>,
    /// The first message of each type the player sent, whole.
    pub first_bytes: BTreeMap<u16, Vec<u8>>,
    /// The player's own answers through the mock server's strict parser, by type.
    pub answers: BTreeMap<u16, TypeCount>,
    pub online_id: i16,
    /// The bare hands' item id the server gave the player at the join (for Equip).
    pub bare_hands_id: Option<i32>,
    pub position: (f32, f32, f32),
    pub owned_after_first_list: Option<usize>,
    /// Owned zombies after the first non-empty ZombieList (the game's load tester logs only
    /// changes, so this is its first "owns N zombies" line).
    pub owned_first_nonempty: Option<usize>,
    pub owned: usize,
    pub known: usize,
    pub chunks: u64,
    pub chunk_parts: u64,
}

impl ServerReplay {
    pub fn reached(&self, p: Phase) -> bool {
        self.phases.iter().any(|&(_, q)| q == p)
    }
    pub fn decode_errors(&self) -> u64 {
        self.by_type.values().map(|t| t.errors).sum()
    }
    /// The player's own packets that the strict parser refused.
    pub fn answer_errors(&self) -> u64 {
        self.answers.values().map(|t| t.errors).sum()
    }
}

/// Feeds the server's messages to `client` through a [`Brain`] configured by `cfg`.
pub fn replay_server_side(msgs: &[Message], client: usize, cfg: PlayerConfig) -> ServerReplay {
    let mut rep = ServerReplay::default();
    // The captured client sends Login as soon as RakNet connects: the replay starts there.
    let Some(t0) = msgs
        .iter()
        .find(|m| m.client == client && m.c2s && !m.offline && m.bytes.first() == Some(&crate::raknet::id::USER_PACKET))
        .map(|m| m.ms)
    else {
        return rep;
    };
    let mut b = Brain::new(cfg, SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0), None);
    let mut last_phase = b.phase;
    // Everything the player sends also goes through the mock server's strict parser.
    let peer = SocketAddrV4::new(Ipv4Addr::LOCALHOST, 1);
    let mut mock = crate::pz::mock::MockPzServer::new(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
    let mut note = |rep: &mut ServerReplay, b: &mut Brain, now: u64, last: &mut Phase| {
        if b.phase != *last {
            *last = b.phase;
            rep.phases.push((now - t0, b.phase));
            rep.positions.push((b.phase, b.x, b.y, b.z));
        }
        b.drain_outbox(|_, m| {
            let Some((t, body)) = pz::split(m) else { return };
            *rep.sent.entry(t).or_default() += 1;
            if rep.first_sent.len() < 64 {
                rep.first_sent.push((now - t0, t));
            }
            rep.first_bytes.entry(t).or_insert_with(|| m.to_vec());
            let e = rep.answers.entry(t).or_default();
            e.n += 1;
            if let Err(err) = mock.on_packet(now, peer, t, body) {
                e.errors += 1;
                if e.first_error.is_none() {
                    e.first_error = Some(format!("{err} ({} bytes)", body.len()));
                }
            }
            mock.discard_replies();
        });
    };
    b.set_epoch(t0);
    b.on_event(t0, Event::Connected { system_index: 0, mtu: 1492 });
    note(&mut rep, &mut b, t0, &mut last_phase);
    let mut clock = t0;
    for m in msgs.iter().filter(|m| m.client == client && !m.c2s && !m.offline) {
        let Some((t, body)) = pz::split(&m.bytes) else { continue }; // RakNet's own messages
        // The player's timers run between messages, as they would live.
        if b.phase == Phase::InWorld {
            while clock + 10 <= m.ms {
                clock += 10;
                b.in_world_tick(clock);
                note(&mut rep, &mut b, clock, &mut last_phase);
            }
        }
        clock = clock.max(m.ms);
        let e = rep.by_type.entry(t).or_default();
        e.n += 1;
        if let Err(err) = b.on_packet(m.ms, t, body) {
            e.errors += 1;
            if e.first_error.is_none() {
                e.first_error = Some(format!("{err} ({} bytes, starts {})", body.len(), hex(&body[..body.len().min(16)])));
            }
        }
        if t == id::ZOMBIE_LIST {
            let n = b.zombies.owned();
            rep.owned_after_first_list.get_or_insert(n);
            if n > 0 && rep.owned_first_nonempty.is_none() {
                rep.owned_first_nonempty = Some(n);
            }
        }
        note(&mut rep, &mut b, m.ms, &mut last_phase);
    }
    rep.online_id = b.online_id;
    rep.bare_hands_id = b.bare_hands_id;
    rep.position = (b.x, b.y, b.z);
    rep.owned = b.zombies.owned();
    rep.known = b.zombies.known();
    rep.chunks = b.stats.chunks_received;
    rep.chunk_parts = b.stats.chunk_parts;
    rep
}

#[derive(Debug, Default)]
pub struct ClientReplay {
    pub by_type: BTreeMap<u16, TypeCount>,
    pub in_world: bool,
    pub updates: u64,
    pub max_speed: f32,
    pub speed_violations: u64,
}

impl ClientReplay {
    pub fn errors(&self) -> u64 {
        self.by_type.values().filter(|t| !t.unmodelled).map(|t| t.errors).sum()
    }
}

/// Feeds the captured client's PZ messages to the offline mock server's strict parser.
pub fn replay_client_side(msgs: &[Message], client: usize) -> ClientReplay {
    let mut rep = ClientReplay::default();
    let peer = SocketAddrV4::new(Ipv4Addr::LOCALHOST, 1);
    let mut mock = crate::pz::mock::MockPzServer::new(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
    for m in msgs.iter().filter(|m| m.client == client && m.c2s && !m.offline) {
        let Some((t, body)) = pz::split(&m.bytes) else { continue };
        let e = rep.by_type.entry(t).or_default();
        e.n += 1;
        if let Err(err) = mock.on_packet(m.ms, peer, t, body) {
            let text = err.to_string();
            if text.contains("unexpected packet type") {
                e.unmodelled = true;
            } else {
                e.errors += 1;
                if e.first_error.is_none() {
                    e.first_error = Some(format!("{text} ({} bytes, starts {})", body.len(), hex(&body[..body.len().min(16)])));
                }
            }
        }
        mock.discard_replies();
    }
    if let Some(p) = mock.peers.get(&peer) {
        rep.in_world = p.in_world;
        rep.updates = p.updates;
        rep.max_speed = p.max_speed;
    }
    rep.speed_violations = mock.totals.speed_violations;
    rep
}

/// Names of the packet types seen in real-server captures (`PacketTypes$PacketType`
/// constants, ordinal = id), for reports.
pub fn type_name(t: u16) -> &'static str {
    match t {
        1 => "Login",
        2 => "LoginQueueRequest",
        3 => "LoginQueueDone",
        4 => "LoadPlayerProfile",
        5 => "CreatePlayer",
        6 => "PlayerConnect",
        7 => "ConnectedPlayer",
        13 => "PlayerUpdateReliable",
        14 => "PlayerUpdateUnreliable",
        39 => "ServerMap",
        40 => "SentChunk",
        41 => "RequestZipList",
        42 => "NotRequiredInZip",
        43 => "RequestData",
        44 => "ChunkNotReady",
        45 => "ZombieList",
        46 => "ZombieSimulationUnreliable",
        48 => "ZombieSynchronizationUnreliable",
        49 => "ZombieSynchronizationReliable",
        50 => "ZombieDeleteOnClient",
        51 => "ZombieRequest",
        55 => "ZombieControl",
        70 => "VehicleUpdate",
        75 => "VehicleTowingState",
        94 => "AddBlood",
        100 => "TimeSync",
        102 => "AccessDenied",
        106 => "SyncClock",
        108 => "ServerQuit",
        110 => "MetaData",
        115 => "Kicked",
        117 => "SpawnRegion",
        125 => "AddInventoryItemToContainer",
        126 => "RemoveInventoryItemFromContainer",
        129 => "AddItemToMap",
        131 => "AddCorpseToMap",
        132 => "RemoveItemFromSquare",
        144 => "GlobalObjects",
        152 => "PlayerHit",
        167 => "PlayerDamage",
        168 => "PlayerStats",
        169 => "PlayerHealth",
        170 => "PlayerInjuries",
        171 => "PlayerEffects",
        172 => "PlayerXp",
        188 => "Weather",
        191 => "ClimateManagerPacket",
        192 => "SyncPuddles",
        194 => "IsoRegionClientRequestFullUpdate",
        197 => "SyncIsoObject",
        199 => "ObjectModData",
        200 => "ObjectChange",
        205 => "UpdateItemSprite",
        211 => "UpdateOverlaySprite",
        215 => "ChunkObjectStateResponse",
        216 => "ChunkObjectStateRequest",
        222 => "ExtraInfo",
        223 => "Teleport",
        269 => "InitPlayerChat",
        270 => "PlayerJoinChat",
        275 => "AddChatTab",
        277 => "PlayerConnectedToChat",
        295 => "RadioDeviceDataState",
        297 => "SyncRadioData",
        301 => "GameEntity",
        _ => "?",
    }
}

fn type_lines(out: &mut String, m: &BTreeMap<u16, TypeCount>) {
    for (t, c) in m {
        let _ = write!(out, "    {t:4} {:34} n={:5}", type_name(*t), c.n);
        if c.unmodelled {
            let _ = write!(out, "  (not modelled by the checker)");
        }
        if c.errors > 0 {
            let _ = write!(out, "  ERRORS={} first: {}", c.errors, c.first_error.as_deref().unwrap_or(""));
        }
        out.push('\n');
    }
}

pub fn report(s: &ServerReplay, c: &ClientReplay) -> String {
    let mut o = String::new();
    let _ = writeln!(o, "server side: the real server's messages through this client's player state machine");
    let phases: Vec<String> = s.phases.iter().map(|(ms, p)| format!("{p:?}@{ms}ms")).collect();
    let _ = writeln!(o, "  phases: {}", phases.join(" -> "));
    let _ = writeln!(
        o,
        "  online id {}; position as each phase began: {}",
        s.online_id,
        s.positions.iter().map(|(p, x, y, z)| format!("{p:?}=({x:.1},{y:.1},{z:.0})")).collect::<Vec<_>>().join(" ")
    );
    let _ = writeln!(
        o,
        "  zombies owned after the first ZombieList {:?}, after the first non-empty one {:?}, at the end {} owned of {} known",
        s.owned_after_first_list, s.owned_first_nonempty, s.owned, s.known
    );
    let _ = writeln!(
        o,
        "  SentChunk parts parsed {} (complete chunks {}: the server answered the captured client's requests, so this count is not this client's)",
        s.chunk_parts, s.chunks
    );
    let _ = writeln!(o, "  decode errors: {}", s.decode_errors());
    let _ = writeln!(o, "  messages fed, by type:");
    type_lines(&mut o, &s.by_type);
    let sent: Vec<String> = s.sent.iter().map(|(t, n)| format!("{}({t})x{n}", type_name(*t))).collect();
    let _ = writeln!(o, "  this client answered with: {}", sent.join(", "));
    let first: Vec<String> = s.first_sent.iter().take(12).map(|(ms, t)| format!("{}@{ms}", type_name(*t))).collect();
    let _ = writeln!(o, "  first answers: {}", first.join(", "));
    let _ = writeln!(o, "  those answers through the mock server's strict parser: {} refused", s.answer_errors());
    for (t, c) in s.answers.iter().filter(|(_, c)| c.errors > 0) {
        let _ = writeln!(o, "    {t:4} {:34} ERRORS={} first: {}", type_name(*t), c.errors, c.first_error.as_deref().unwrap_or(""));
    }
    let _ = writeln!(o, "client side: the captured client's messages through the mock server's strict parser");
    let _ = writeln!(
        o,
        "  in world {}; player updates {}; max speed {:.2} tiles/s; speed violations {}; parse errors {}",
        c.in_world, c.updates, c.max_speed, c.speed_violations, c.errors()
    );
    type_lines(&mut o, &c.by_type);
    o
}

/// The username in the captured client's Login, if any.
pub fn captured_username(msgs: &[Message], client: usize) -> Option<String> {
    let m = msgs.iter().find(|m| m.client == client && m.c2s && pz::split(&m.bytes).is_some_and(|(t, _)| t == id::LOGIN))?;
    let (_, body) = pz::split(&m.bytes)?;
    let mut r = crate::wire::Reader::new(body);
    pz::read_utf(&mut r).ok().map(|s| s.to_string())
}

/// The player the replay drives: what the game's load tester logs in as by default.
pub fn replay_config(index: u32, username: &str) -> PlayerConfig {
    PlayerConfig {
        index,
        username: username.into(),
        password: username.into(),
        version: "42.22.2".into(),
        requested_spawn: None,
        path: crate::player::Path::Circle { radius: 12.0 },
        speed: 7.0 / 3.6,
        update_ms: 600,
        zombies: crate::player::ZombieMode::Echo,
        chunk_grid: 13,
        phase: 0.0,
        witness: None,
        voice: Default::default(),
    }
}

/// The part of a capture kept as a test fixture: the messages either check reads, minus
/// bulk. Kept: every client packet the mock models, except that zombie simulations and hits
/// are cut to the first few; and the server packets the player reads, with SentChunk cut to
/// its 24-byte part header (the payload is compressed map data that the player never reads),
/// zombie lists and syncs cut to the first few.
pub fn fixture_subset(msgs: &[Message], client: usize) -> Vec<Message> {
    let mut kept: BTreeMap<(bool, u16), usize> = BTreeMap::new();
    let mut out = Vec::new();
    for m in msgs.iter().filter(|m| m.client == client && !m.offline) {
        let Some((t, body)) = pz::split(&m.bytes) else { continue };
        let limit = if m.c2s {
            match t {
                id::ZOMBIE_SIMULATION_UNRELIABLE => 8,
                152 => 2, // PlayerHit: not modelled, two kept to show it is reported as such
                _ => usize::MAX,
            }
        } else {
            match t {
                id::LOGIN_QUEUE_REQUEST | id::LOGIN_QUEUE_DONE | id::LOAD_PLAYER_PROFILE | id::CREATE_PLAYER
                | id::CONNECTED_PLAYER | id::EXTRA_INFO | id::ACCESS_DENIED | id::KICKED | id::TELEPORT
                | id::NOT_REQUIRED_IN_ZIP | id::CHUNK_NOT_READY | id::TIME_SYNC | id::ZOMBIE_DELETE_ON_CLIENT => usize::MAX,
                id::SENT_CHUNK => 400,
                id::ZOMBIE_LIST => 24,
                id::ZOMBIE_SYNC_UNRELIABLE => 6,
                id::ZOMBIE_SYNC_RELIABLE => 2,
                _ => 0,
            }
        };
        let k = kept.entry((m.c2s, t)).or_default();
        if *k >= limit {
            continue;
        }
        *k += 1;
        let bytes = if !m.c2s && t == id::SENT_CHUNK {
            m.bytes[..3 + body.len().min(24)].to_vec()
        } else {
            m.bytes.clone()
        };
        out.push(Message { ms: m.ms, c2s: m.c2s, client: m.client, offline: false, bytes });
    }
    out
}
