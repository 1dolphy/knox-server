//! The terminator thread (feature `terminate`): RakNet from `knox_loadclient`.

use super::watch::{self, Watched};
use super::{Cmd, Inbound};
use crate::Shared;
use crate::regions::{HandshakeLimiter, PlayerHomeStore, RegionMap};
use knox_loadclient::pz::{self, id as pzid, recv, send};
use knox_loadclient::raknet::Reliability;
use knox_loadclient::raknet::client::{Event, RakClient};
use knox_loadclient::raknet::server::{Event as FrontEvent, RakServer, ServerConfig};
use std::cell::RefCell;
use knox_loadclient::wire::Reader;
use std::collections::{HashMap, HashSet};
use std::fmt::Display;
use std::fs::File;
use std::io::{BufWriter, ErrorKind, Write};
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, UdpSocket};
use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

/// Give up a login on the new server after this long.
const LOGIN_TIMEOUT_MS: u64 = 20_000;

/// `detach-next`: detach anyway if the server sends the client nothing for this long.
const DETACH_NEXT_WAIT_MS: u64 = 1_000;

/// Where a server session is: forwarding for the player, or logging in on a new server.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Step {
    Relay,
    /// RakNet connecting, then Login and LoginQueueRequest sent (together, as the load client
    /// does); waiting for ConnectionImmediate.
    Queue,
    /// LoadPlayerProfile sent.
    Profile,
    /// CreatePlayer sent (the new server had no character).
    Create,
    /// PlayerConnect sent; waiting for ConnectedPlayer.
    Connected,
    /// `prepare`: the login queue answered; LoginQueueDone and LoadPlayerProfile wait for `go`.
    Held,
}

struct Up {
    backend: usize,
    /// The session's socket, registered with the door's poller (`watch.rs`) while it lives.
    sock: Watched,
    rak: RakClient,
    step: Step,
    opened_ms: u64,
    /// `prepare`: stop at the login queue until `go`.
    hold: bool,
    /// `go` came (before or at the hold).
    go: bool,
    /// When the login reached the hold, and when `go` came.
    held_ms: Option<u64>,
    go_ms: Option<u64>,
    /// When a read of `sock` last found it empty (for the down wait bound).
    drained_at: Option<Instant>,
}

#[derive(Default)]
struct Recorded {
    login: Option<Vec<u8>>,
    queue_done: Option<Vec<u8>>,
    profile: Option<Vec<u8>>,
    create: Option<Vec<u8>>,
    connect: Option<Vec<u8>>,
}

struct Player {
    client: SocketAddrV4,
    username: String,
    cur: Option<Up>,
    next: Option<Up>,
    rec: Recorded,
    online_id: Option<i16>,
    /// Client packets that arrived before the first server session was up.
    waiting: Vec<(Reliability, u8, Vec<u8>)>,
    /// Client packets with no server to go to (detached).
    dropped: u64,
    /// The new server's packets kept back during a login there.
    swallowed: u64,
    up_pkts: u64,
    down_pkts: u64,
    last_down_ms: Option<u64>,
    max_gap_ms: u64,
    max_gap_at_ms: u64,
    /// Set at a switch: the time of the old server's last packet to this client.
    switch_last_down_ms: Option<u64>,
    switch_gap_ms: Option<u64>,
    switches: u32,
    last: String,
    /// During the last login on a new server: it had no character, so the door sent the
    /// client's CreatePlayer and that server made a new one (the character did not move).
    made_new: bool,
    /// `detach-next` asked at this time; answered when it happens.
    detach_next: Option<(u64, std::sync::mpsc::Sender<String>)>,
    /// The client's own position, from its last PlayerUpdate (13/14).
    pos: Option<(f32, f32)>,
    /// A border crossing the door started (docs/BORDER.md).
    crossing: Option<Crossing>,
    /// Events of the current server's session from a poll made at once for the client's
    /// messages (`send_up_now`), with that session's backend; handled in `pump_servers`.
    up_deferred: Vec<(usize, UpEv)>,
    last_switch_ms: Option<u64>,
    /// When this player was first ready to cross but waited for the server's earlier crossings
    /// (`Border::at_once`).
    cross_waiting_ms: Option<u64>,
    /// Crossings at the border that ended on the other server, and those that ended back on
    /// the server the player left (a refusal or an abort after the detach).
    border_switches: u32,
    refusals: u32,
    /// The online ids this client has a description of (open 7).
    known: HashSet<i16>,
    /// Down, exactly: the read time of each server message queued for this client and not yet
    /// seen leave (see `down_sent`), and whether it is movement.
    down_at: std::collections::VecDeque<(ReadAt, bool)>,
    /// Some of `down_at` waited out a send pass in RakNet's window.
    down_windowed: bool,
    /// Lever A: bulk from his servers, waiting in the door for a bulk slice, in arrival order.
    bulk: std::collections::VecDeque<Held>,
    /// `--slot-dir`: the slot the door gave this player on every server.
    slot: Option<u16>,
    /// True while the player is seated in a vehicle (`VehicleEnter` 81 / `VehicleExit` 82).
    in_vehicle: bool,
}

/// A crossing at the border: from the cross to the switch.
#[derive(Clone, Copy, Debug)]
struct Crossing {
    from: usize,
    to: usize,
    at_ms: u64,
    /// The door gave up on `to` and is logging the player back in on `from`.
    fallback: bool,
}

/// Floor 2's rule for a server's result about another player: the server sends the same bytes to
/// every client of his in range (the fan-out), and to one client it may send them twice on
/// purpose (the stock server sends each Equip twice, about 10 ms apart, 2026-11-30 floor-2 run).
/// So the door copies the stream of one client of that server, the carrier: a result seen within
/// `RESULT_DEDUP_MS` from another client is the fan-out and is not copied again; from the carrier
/// itself it is a repeat the server meant, and it is copied.
fn result_to_copy(seen: &mut HashMap<(i16, u16, u64), (u64, SocketAddrV4)>, key: (i16, u16, u64), from: SocketAddrV4, now: u64) -> bool {
    if let Some(&(ms, carrier)) = seen.get(&key) {
        if now.saturating_sub(ms) < RESULT_DEDUP_MS && carrier != from {
            return false;
        }
    }
    seen.insert(key, (now, from));
    if seen.len() > 4096 {
        seen.retain(|_, (ms, _)| now.saturating_sub(*ms) < RESULT_DEDUP_MS);
    }
    true
}

/// A crossing waits while held logins are still opening on the server it goes to (and were
/// opened less than this long ago, so a stuck one does not hold crossings for ever): the new
/// server's login work then runs beside its own, and its go to switch took 52-85 ms against
/// about 15 (2026-11-30 19:29Z rush run with holds 4 at a time). The player is served meanwhile.
const OPENING_BLOCKS_MS: u64 = 2000;

/// The game's chat packets (PacketTypes ordinals, javap of 42.22.2): what a server sends a
/// client when he joins a chat (int ChatType, short tab, int chat id, ...), and a chat message to
/// him (int chat id, UTF author, UTF text).
const PLAYER_JOIN_CHAT: u16 = 270;
const CHAT_MESSAGE_TO_PLAYER: u16 = 273;

/// ChatType values, and how far say and shout carry (SayChat 30 tiles, ShoutChat 60).
const CHAT_GENERAL: i32 = 0;
const CHAT_SAY: i32 = 2;
const CHAT_SHOUT: i32 = 3;

/// A chat message's chat id and author: `(id, author)`.
fn chat_id_author(body: &[u8]) -> Option<(i32, &str)> {
    let mut r = Reader::new(body);
    let id = r.i32be().ok()?;
    let author = pz::read_utf(&mut r).ok()?;
    Some((id, author))
}

/// The same message with another chat id (the chat of the same type on the receiver's server).
fn chat_with_id(m: &[u8], id: i32) -> Vec<u8> {
    let mut c = m.to_vec();
    if c.len() >= 7 {
        c[3..7].copy_from_slice(&id.to_be_bytes());
    }
    c
}

/// `--slot-dir`: the file knox-ferric reads at a Login for this username (lowercase hex of its
/// UTF-8 bytes, so no username names a path), written whole by a rename.
fn slot_path(dir: &std::path::Path, user: &str) -> std::path::PathBuf {
    dir.join(user.bytes().map(|b| format!("{b:02x}")).collect::<String>())
}

fn write_slot(dir: &std::path::Path, user: &str, slot: u16) -> std::io::Result<()> {
    let path = slot_path(dir, user);
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, format!("{slot}\n"))?;
    std::fs::rename(&tmp, &path)
}

/// `--slot-dir`: a slot freed by a player who left is given again only after this long (a
/// server clears its slot only once it drops the old connection; knox-server, 19:3xZ), and then
/// the least recently freed first.
const SLOT_REUSE_MS: u64 = 30_000;
/// The slots below CONN_CAP (1024): past this, freed slots are reused however recent.
const SLOT_MAX: u16 = 1023;

/// A crossing the door gives up on (the helper never answered) after this long.
const CROSSING_TIMEOUT_MS: u64 = 10_000;

/// Client messages kept for the new server while a crossing has no server, at most.
const KEEP_MAX: usize = 2_000;

impl Player {
    fn line(&self) -> String {
        let backend = self.cur.as_ref().map(|u| u.backend.to_string()).unwrap_or_else(|| "none".into());
        format!(
            "player {} | client {} | backend {} | online_id {} | up {} down {} | max server-to-client gap {} ms at t={} ms | switch gap {} | switches {} | waiting {} dropped {} swallowed {} | border switches {} refusals {} pos {} | last: {}",
            if self.username.is_empty() { "?" } else { &self.username },
            self.client,
            backend,
            self.online_id.map(|i| i.to_string()).unwrap_or_else(|| "?".into()),
            self.up_pkts,
            self.down_pkts,
            self.max_gap_ms,
            self.max_gap_at_ms,
            self.switch_gap_ms.map(|g| format!("{g} ms")).unwrap_or_else(|| "-".into()),
            self.switches,
            self.waiting.len(),
            self.dropped,
            self.swallowed,
            self.border_switches,
            self.refusals,
            self.pos.map(|(x, y)| format!("{x:.1},{y:.1}")).unwrap_or_else(|| "-".into()),
            if self.last.is_empty() { "-" } else { &self.last }
        )
    }

    fn matches(&self, who: &str) -> bool {
        who == self.username || who == self.client.to_string() || who.parse::<u16>().ok() == Some(self.client.port())
    }

    /// A packet from this player's server on its way to the client: the gap statistics.
    fn down(&mut self, now: u64, measure_switch: bool) -> Option<u64> {
        if let Some(l) = self.last_down_ms {
            let gap = now.saturating_sub(l);
            if gap > self.max_gap_ms {
                self.max_gap_ms = gap;
                self.max_gap_at_ms = now;
            }
        }
        let mut gap = None;
        if let Some(l) = self.switch_last_down_ms.take_if(|_| measure_switch) {
            gap = Some(now.saturating_sub(l));
            self.switch_gap_ms = gap;
        }
        self.last_down_ms = Some(now);
        self.down_pkts += 1;
        gap
    }
}

enum FrontEv {
    Connected(SocketAddrV4),
    /// A client message with the reliability and ordering channel it came in.
    User(SocketAddrV4, Reliability, u8, Vec<u8>),
    Gone(SocketAddrV4),
}

enum UpEv {
    Connected,
    /// A server message with the reliability and ordering channel it came in, and when the
    /// door read the datagram that carried it (None: not read from the socket in a pass).
    User(Reliability, u8, Vec<u8>, Option<ReadAt>),
    Closed(String),
}

/// When the door read a server datagram, and how long it had waited in the door's socket by
/// the kernel's receive time. That wait exists only in the `socket-time` build (`stamp.rs`).
#[derive(Clone, Copy)]
struct ReadAt {
    at: Instant,
    #[cfg(feature = "socket-time")]
    waited: Duration,
}

/// Lever B: a datagram to a client goes through his own connected socket if he has one, else
/// through the front socket.
fn send_out(listen: &UdpSocket, csocks: &HashMap<SocketAddrV4, Watched>, to: SocketAddrV4, b: &[u8]) {
    match csocks.get(&to) {
        Some(w) => {
            let _ = w.send(b);
        }
        None => {
            let _ = listen.send_to(b, to);
        }
    }
}

/// Lever C: what a send thread is given, one flush to one client: his datagrams in order, and
/// the read stamps of the messages they carry (empty when some are still held by his window).
struct Job {
    sock: Arc<UdpSocket>,
    dgrams: Vec<Vec<u8>>,
    stamps: Vec<(ReadAt, bool)>,
    windowed: bool,
}

/// A send thread's answer: when those datagrams had all left, for the stamps.
struct Done {
    stamps: Vec<(ReadAt, bool)>,
    windowed: bool,
    sent: Instant,
}

/// Lever C: threads that make the send calls to clients with their own connected socket. The
/// loop still frames every datagram (RakNet state stays on one thread); it stages a flush's
/// datagrams per client and hands them, with their messages' read stamps, to the client's
/// thread. One client is always on one thread, so his datagrams leave in their numbered order
/// (the game's RakNet would NAK a gap, and the gap's datagram would be sent again). A burst's
/// send calls, about 3.2 us each on loopback, are then shared.
struct SendPool {
    txs: Vec<mpsc::Sender<Job>>,
    done: Receiver<Done>,
    socks: HashMap<SocketAddrV4, (Arc<UdpSocket>, usize)>,
    staged: HashMap<SocketAddrV4, Vec<Vec<u8>>>,
    next: usize,
    jobs: u64,
    dgrams: u64,
}

impl SendPool {
    fn spawn(n: usize, raise: bool) -> std::io::Result<SendPool> {
        let (dtx, done) = mpsc::channel::<Done>();
        let mut txs = Vec::with_capacity(n);
        for i in 0..n {
            let (tx, rx) = mpsc::channel::<Job>();
            let dtx = dtx.clone();
            std::thread::Builder::new().name(format!("knox-door-send-{i}")).spawn(move || {
                if raise {
                    let _ = crate::priority::raise_this_thread();
                }
                for j in rx {
                    for d in &j.dgrams {
                        let _ = j.sock.send(d);
                    }
                    let sent = Instant::now();
                    if !j.stamps.is_empty() && dtx.send(Done { stamps: j.stamps, windowed: j.windowed, sent }).is_err() {
                        break;
                    }
                }
            })?;
            txs.push(tx);
        }
        Ok(SendPool { txs, done, socks: HashMap::new(), staged: HashMap::new(), next: 0, jobs: 0, dgrams: 0 })
    }
}

/// Lever C: a datagram to a client his send thread serves is staged for it; anything else goes
/// as `send_out` sends it.
fn send_or_stage(listen: &UdpSocket, csocks: &HashMap<SocketAddrV4, Watched>, pool: &mut Option<SendPool>, to: SocketAddrV4, b: &[u8]) {
    if let Some(sp) = pool.as_mut().filter(|sp| sp.socks.contains_key(&to)) {
        sp.staged.entry(to).or_default().push(b.to_vec());
        return;
    }
    send_out(listen, csocks, to, b);
}

/// RakNet's bytes for one message in a datagram: the frame header and the message.
fn frame_len(h: &Held) -> usize {
    let r = h.r;
    h.m.len() + 3 + if r.is_reliable() { 3 } else { 0 } + if r.is_sequenced() { 3 } else { 0 } + if r.is_ordered_or_sequenced() { 4 } else { 0 }
}

/// RakNet's datagram holds at most this many messages.
const FRAMES_PER_DATAGRAM: usize = 16;

/// Lever A's packing: RakNet fills a datagram in send order and starts the next when a message
/// does not fit, so the order decides how full they are. Ordered (and sequenced) messages keep
/// their order; each datagram takes the largest message that still fits, the next ordered one
/// or any unordered one (first fit decreasing, with channel order kept). `room` is the datagram's payload after its 4-byte header. Map chunks of about
/// 1030 bytes never pair, and in arrival order a cell's bulk filled 1.69 messages a datagram at
/// best; this order about 1.87 (2026-11-30 trace of the A+B quiet cell, best fit in batches of 32).
fn pack_order(batch: Vec<Held>, room: usize) -> Vec<Held> {
    let (ordered, mut free): (Vec<Held>, Vec<Held>) = batch.into_iter().partition(|h| h.r.is_ordered_or_sequenced());
    let mut ordered: std::collections::VecDeque<Held> = ordered.into();
    free.sort_by_key(|h| std::cmp::Reverse(frame_len(h)));
    let mut out = Vec::with_capacity(ordered.len() + free.len());
    while !ordered.is_empty() || !free.is_empty() {
        let (mut left, mut frames) = (room, 0usize);
        loop {
            if frames >= FRAMES_PER_DATAGRAM {
                break;
            }
            // The largest that still fits: the next ordered one, or any unordered one.
            let lo = ordered.front().map(frame_len).filter(|&l| l <= left);
            let fi = free.iter().position(|h| frame_len(h) <= left);
            let h = match (lo, fi) {
                (Some(l), Some(i)) if frame_len(&free[i]) > l => free.remove(i),
                (Some(_), _) => ordered.pop_front().expect("front"),
                (None, Some(i)) => free.remove(i),
                (None, None) => break,
            };
            left -= frame_len(&h);
            frames += 1;
            out.push(h);
        }
        if frames == 0 {
            // Larger than a datagram (RakNet splits it): as it comes.
            match ordered.pop_front() {
                Some(h) => out.push(h),
                None => out.push(free.remove(0)),
            }
        }
    }
    out
}

/// Lever A: a bulk server message held in the door for a bulk slice.
struct Held {
    r: Reliability,
    ch: u8,
    m: Vec<u8>,
    read_at: Option<ReadAt>,
}

/// Lever A's bulk (docs/FRONTDOOR.md, the design note): the map and object data servers send in
/// bursts, which no player feels at once. SentChunk (40), RequestData (43), ChunkObjectState-
/// Response (215) and ExtraInfo (222) come Reliable, unordered, so holding them reorders
/// nothing RakNet promises. ObjectModData (199) comes on ordered channel 1: that channel is
/// held whole (AddItemToMap, 129, shares it in border runs), so its order stands.
const BULK_RELIABLE_IDS: [u16; 5] = [40, 43, 199, 215, 222];
const BULK_ORDERED_CHANNEL: u8 = 1;

fn is_bulk(r: Reliability, ch: u8, m: &[u8]) -> bool {
    match r {
        Reliability::Reliable => matches!(pz::split(m), Some((id, _)) if BULK_RELIABLE_IDS.contains(&id)),
        Reliability::ReliableOrdered => ch == BULK_ORDERED_CHANNEL,
        _ => false,
    }
}

/// Lever A: at most this many of one player's bulk messages go into his queue before it is
/// flushed, so one slice is shared round the players.
const BULK_PER_PLAYER: usize = 32;

/// The socket-time build's figures (6.C, the socket wait; the conductor's decision 12:10Z).
#[cfg(feature = "socket-time")]
struct SockTime {
    /// The measured wait in the door's socket: the kernel's receive time to the read.
    wait: Hist,
    /// Each server message, and only movement: the kernel's receive time to the door's send
    /// on, the measured wait added to read-to-sent.
    full_msg: Hist,
    full_move: Hist,
    stamped: u64,
    unstamped: u64,
    /// Up: the measured wait in the front socket (client datagrams), and the kernel's receive
    /// time to the send on to the server, for every client datagram and for those with a game
    /// message.
    up_wait: Hist,
    up_full: Hist,
    up_full_msg: Hist,
    up_unstamped: u64,
    /// Control (b): the measured wait above the upper bound (the socket last found empty to
    /// the read) is a fault in one of the two; counted, with the largest excess.
    over_bound: u64,
    over_max_us: u64,
}

#[cfg(feature = "socket-time")]
impl SockTime {
    fn new() -> SockTime {
        SockTime { wait: Hist::new(), full_msg: Hist::new(), full_move: Hist::new(), stamped: 0, unstamped: 0, up_wait: Hist::new(), up_full: Hist::new(), up_full_msg: Hist::new(), up_unstamped: 0, over_bound: 0, over_max_us: 0 }
    }

    fn datagram(&mut self, waited: Option<Duration>, bound: Option<Duration>) {
        let Some(w) = waited else {
            self.unstamped += 1;
            return;
        };
        self.stamped += 1;
        self.wait.add(w);
        if let Some(b) = bound {
            if w > b {
                self.over_bound += 1;
                self.over_max_us = self.over_max_us.max((w - b).as_micros() as u64);
            }
        }
    }

    fn line(&self) -> String {
        format!(
            " | socket time (measurement build): down, measured wait in the door's socket (kernel receive time to read) {} | down, each server message kernel receive time to sent on to the client {} | down, the same for other players' movement {} | datagrams with a kernel time {}, without {}, measured wait over the upper bound {} (largest excess {} us) | up, measured wait in the door's front socket (kernel receive time to read) {} | up, client datagram kernel receive time to sent on {} | up, the same for datagrams with a game message {} | client datagrams without a kernel time {}",
            self.wait.line(),
            self.full_msg.line(),
            self.full_move.line(),
            self.stamped,
            self.unstamped,
            self.over_bound,
            self.over_max_us,
            self.up_wait.line(),
            self.up_full.line(),
            self.up_full_msg.line(),
            self.up_unstamped
        )
    }
}

/// The class a message travels in, for the trace: RO0 is ReliableOrdered on channel 0.
fn class(r: Reliability, ch: u8) -> String {
    let c = match r {
        Reliability::Unreliable => "U",
        Reliability::UnreliableSequenced => "US",
        Reliability::Reliable => "R",
        Reliability::ReliableOrdered => "RO",
        Reliability::ReliableSequenced => "RS",
    };
    format!("{c}{ch}")
}

/// `--trace FILE`: one tab-separated line per event,
/// `t_us kind client_port backend pz_id len note`, with t_us in microseconds from the door's
/// start and `-` for no backend, pz_id -1 for no message. Kinds:
/// `connect` (the client's session is up; backend picked), `up` (a client message sent to its
/// server), `up-wait` (kept until the server session is up), `up-drop` (no server: detached),
/// `down` (a server message sent to the client), `held` (a reply of the server being logged in
/// on, kept back), `login-send` (a recorded login packet replayed to that server), `rak-up` (a
/// server session connected), `step` (the login's next step), `switch`, `fail`, `closed` (a server
/// closed its session), `close` (the door closed one), `cmd`, `removed`.
/// The trace file under its buffer, timing every write the buffer makes (the system calls), so a
/// slow pass can say how much of it went to the trace's file writes.
struct TimedFile {
    f: File,
    /// Since the last [`Tracer::take_writes`]: time spent in writes, how many, the longest.
    spent: Duration,
    calls: u32,
    longest: Duration,
    /// Every write since the last `latency reset`.
    hist: Hist,
}

impl Write for TimedFile {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        let t = Instant::now();
        let r = self.f.write(b);
        let d = t.elapsed();
        self.spent += d;
        self.calls += 1;
        self.longest = self.longest.max(d);
        self.hist.add(d);
        r
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.f.flush()
    }
}

struct Tracer {
    w: Option<BufWriter<TimedFile>>,
    start: Instant,
    flushed_ms: u64,
}

/// For a vehicle message, " veh <id>" and, where the message carries it, " at <x>,<y>" (and for
/// zombie messages their ids, below): each
/// server gives a vehicle its network id when it loads it (`BaseVehicle.createPhysics` ->
/// `VehicleIDMap.allocateID`), so the same vehicle can have one id on A and another on B. The
/// game's `VehiclePacket` starts with the id (`IDShort`) and then `Position` (three floats);
/// `VehicleRemove` and `VehicleRequest` carry the id alone. Big-endian, as every PZ field.
fn vehicle_note(m: &[u8]) -> Option<String> {
    const VEHICLE_REQUEST: u16 = 68;
    const VEHICLE_FULL_UPDATE: u16 = 69;
    const VEHICLE_UPDATE: u16 = 70;
    const VEHICLE_REMOVE: u16 = 76;
    const ZOMBIE_LIST: u16 = 45;
    const ZOMBIE_SYNC_UNRELIABLE: u16 = 48;
    const ZOMBIE_SYNC_RELIABLE: u16 = 49;
    let (t, b) = pz::split(m)?;
    let i16_at = |i: usize| i16::from_be_bytes([b[i], b[i + 1]]);
    let f32_at = |i: usize| f32::from_be_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]]);
    // PlayerUpdate (13 reliable, 14 unreliable): online id, type, x, y, z.
    if matches!(t, pzid::PLAYER_UPDATE_RELIABLE | pzid::PLAYER_UPDATE_UNRELIABLE) && b.len() >= 15 {
        return Some(format!(" pos {:.2},{:.2}", f32_at(3), f32_at(7)));
    }
    // Zombies, the same question: each server gives its own online ids. ZombieList: a count,
    // then the ids this client is to simulate. ZombieSynchronization: hasNeighborPlayer (1
    // byte), a count, then ZombiePacket entries (id, update byte, x, y, ...); the first is read.
    if t == ZOMBIE_LIST && b.len() >= 2 {
        let n = i16_at(0).max(0) as usize;
        let ids: Vec<String> = (0..n.min(12)).take_while(|k| 2 + 2 * k + 2 <= b.len()).map(|k| i16_at(2 + 2 * k).to_string()).collect();
        return Some(format!(" zlist {n}: {}", ids.join(",")));
    }
    if matches!(t, ZOMBIE_SYNC_UNRELIABLE | ZOMBIE_SYNC_RELIABLE) && b.len() >= 14 && i16_at(1) > 0 {
        return Some(format!(" zid {} at {:.1},{:.1} (of {})", i16_at(3), f32_at(6), f32_at(10), i16_at(1)));
    }
    if !matches!(t, VEHICLE_REQUEST | VEHICLE_FULL_UPDATE | VEHICLE_UPDATE | VEHICLE_REMOVE) || b.len() < 2 {
        return None;
    }
    let vid = i16::from_be_bytes([b[0], b[1]]);
    if matches!(t, VEHICLE_FULL_UPDATE | VEHICLE_UPDATE) && b.len() >= 10 {
        let x = f32::from_be_bytes([b[2], b[3], b[4], b[5]]);
        let y = f32::from_be_bytes([b[6], b[7], b[8], b[9]]);
        Some(format!(" veh {vid} at {x:.1},{y:.1}"))
    } else {
        Some(format!(" veh {vid}"))
    }
}

impl Tracer {
    fn ev(&mut self, kind: &str, port: u16, backend: Option<usize>, m: Option<&[u8]>, note: impl Display) {
        let Some(w) = self.w.as_mut() else { return };
        let us = self.start.elapsed().as_micros();
        let (id, len) = match m {
            Some(m) => (pz::split(m).map(|(i, _)| i as i64).unwrap_or(-1), m.len()),
            None => (-1, 0),
        };
        let veh = m.and_then(vehicle_note).unwrap_or_default();
        let _ = match backend {
            Some(b) => writeln!(w, "{us}\t{kind}\t{port}\t{b}\t{id}\t{len}\t{note}{veh}"),
            None => writeln!(w, "{us}\t{kind}\t{port}\t-\t{id}\t{len}\t{note}{veh}"),
        };
    }

    /// The trace's file writes since the last call: time spent, how many, the longest.
    fn take_writes(&mut self) -> (Duration, u32, Duration) {
        let Some(t) = self.w.as_mut().map(|w| w.get_mut()) else { return (Duration::ZERO, 0, Duration::ZERO) };
        let out = (t.spent, t.calls, t.longest);
        (t.spent, t.calls, t.longest) = (Duration::ZERO, 0, Duration::ZERO);
        out
    }

    /// Every trace file write since the last reset, as a histogram line; `reset` starts it again.
    fn writes_line(&mut self, reset: bool) -> String {
        let Some(t) = self.w.as_mut().map(|w| w.get_mut()) else { return "no trace".to_string() };
        let line = t.hist.line();
        if reset {
            t.hist = Hist::new();
        }
        line
    }

    fn flush_every(&mut self, now: u64, ms: u64) {
        if now.saturating_sub(self.flushed_ms) >= ms {
            self.flushed_ms = now;
            if let Some(w) = self.w.as_mut() {
                let _ = w.flush();
            }
        }
    }
}

pub(crate) struct Terminator {
    sh: Arc<Shared>,
    trace: Tracer,
    /// RakNet toward the clients: the load client's production server side.
    front: RakServer,
    players: HashMap<SocketAddrV4, Player>,
    guid: u64,
    buf: Vec<u8>,
    out: Vec<u8>,
    /// `border on`.
    border_on: bool,
    /// keep_both: per server, the player whose login there (or whose crossing from there) is
    /// under way; no other login reaches that server until it has passed the login queue, so a
    /// server's lowest free slot is the one the player had (docs/BORDER.md, open 1).
    gate: Vec<Option<SocketAddrV4>>,
    /// A socket for datagrams to the hand-off helper.
    helper: Option<UdpSocket>,
    border_tick_ms: u64,
    /// `--slot-dir`: the next slot never given, and slots freed by players who left, oldest first.
    slot_next: u16,
    slot_freed: std::collections::VecDeque<(u16, u64)>,
    /// The door's own delay (`latency` on the control socket). Up: from the receive thread
    /// reading a client datagram to the end of its handling, its messages written to the
    /// server's socket (`send_up_now`). Down, an
    /// upper bound per pass: from the start of the previous read of the server sockets to the
    /// end of this pass's send to the clients, which is the longest a server datagram can have
    /// waited in the door.
    lat_up: Hist,
    lat_down: Hist,
    /// Down, per message (the conductor's ask, 2026-11-30): from the door reading the server
    /// datagram that carried it to the door's send to the client of the datagram that carried it
    /// on. Exact for messages that left in the first send pass after they were queued (the
    /// time of the last datagram sent to that client in that pass, so a few us over at most).
    /// A message held back by RakNet's send window is timed when the client's queue is next
    /// empty: an upper bound, kept apart in `lat_down_windowed`.
    lat_down_msg: Hist,
    /// The same, only other players' movement (PlayerUpdate 13/14).
    lat_down_move: Hist,
    lat_down_windowed: Hist,
    /// The time a server datagram can have waited in the door's socket before the read: from
    /// the socket last found empty to the read. An upper bound (the kernel's own receive time
    /// would need another `unsafe` call).
    lat_down_wait: Hist,
    /// Client datagrams handled in this pass (for the slow-pass line).
    pass_ups: usize,
    pump_started: Option<Instant>,
    /// Up again, only for datagrams that carried a game message (the rest are RakNet's own:
    /// acknowledgements and pings).
    lat_up_msg: Hist,
    /// The client datagram being handled carried a game message (for `lat_up_msg`).
    cur_msg: bool,
    /// Players whose client datagram queued messages for their server: sent at once.
    flush: Vec<SocketAddrV4>,
    /// The work in one pass of the loop, without its wait for a datagram; and the first slow
    /// passes, each printed with what it spent its time on.
    lat_pass: Hist,
    slow_logged: u32,
    /// One player list (docs/BORDER.md, open 7): the last description (ConnectedPlayer, the
    /// "other" form) each server sent of each online id, with its backend, reliability and
    /// channel; and counts since the last `latency reset`.
    desc: HashMap<i16, (usize, Reliability, u8, Vec<u8>)>,
    mirror_tick_ms: u64,
    mirror_updates: u64,
    mirror_descs: u64,
    mirror_held: u64,
    mirror_gone: u64,
    mirror_asked: u64,
    /// Floor 2: State copies from a player's own client, and copies of his server's results
    /// (Equip, SyncClothing, SyncVisuals) to the other server's clients; the results already
    /// copied, by (owner, type, bytes' hash), with when.
    mirror_states: u64,
    mirror_results: u64,
    /// Chat across the line: per server, its chat ids by type (ChatType: general 0, say 2,
    /// shout 3), learnt from the PlayerJoinChat it sends its clients.
    chat_ids: Vec<HashMap<i32, i32>>,
    mirror_chats: u64,
    results_seen: HashMap<(i16, u16, u64), (u64, SocketAddrV4)>,
    /// When each client was last sent a datagram in this pass, for the down figure per message.
    sent_at: HashMap<SocketAddrV4, Instant>,
    /// Readiness (6.C step 2, `watch.rs`): the poller every server socket is registered with,
    /// the next key, and this pass's readable keys.
    poller: Arc<polling::Poller>,
    next_key: usize,
    events: polling::Events,
    ready: Vec<usize>,
    ready_set: HashSet<usize>,
    /// Lever A: work left after this pass (a socket stopped at its read slice, or bulk
    /// waiting), so the next pass starts at once instead of after a wait for a client datagram.
    more: bool,
    /// Lever B: each client's own socket (by his address) and his address by its poller key.
    csocks: HashMap<SocketAddrV4, Watched>,
    ckeys: HashMap<usize, SocketAddrV4>,
    /// Lever A: where the next bulk slice starts in the players, and counts since the last
    /// `latency reset`: bulk messages held, sent, the datagrams they went in, the largest one
    /// player's bulk queue, and slices cut short by the budget.
    bulk_turn: usize,
    bulk_held: u64,
    bulk_sent: u64,
    bulk_dgrams: u64,
    bulk_max_queue: usize,
    bulk_cut: u64,
    /// Lever C (None: off, or no client sockets).
    pool: Option<SendPool>,
    /// 2D region layout for automatic border crossings (None when no `--border`/`--region-grid`).
    region_map: Option<RegionMap>,
    balancer: crate::DynamicBalancer,
    /// Returning-player directory (`username -> last_backend`), persisted when `--state-file` is set.
    homes: PlayerHomeStore,
    /// Per-source-IP handshake flood limiter for unconnected datagrams.
    limiter: HandshakeLimiter,
    #[cfg(feature = "socket-time")]
    st: SockTime,
}

/// A pass of the loop that works this long is printed (`slow pass`), the first few after each
/// `latency reset`.
const SLOW_PASS: Duration = Duration::from_millis(5);
const SLOW_PASS_LINES: u32 = 60;

/// Open 7: how often every client's player list is completed, and how near (in tiles, on each
/// axis) a player on the other server must be for his movement to be copied to a client: the
/// 60-tile strip, about the area a server counts as relevant to a client (`isRelevantTo`).
const MIRROR_TICK_MS: u64 = 500;
const MIRROR_RANGE: f32 = 60.0;

/// PlayerDataRequest (`PlayerDataRequestPacket`, an `IDShort`): a client asking its server for
/// a player it sees moving but does not have (`ConnectionPlayer.isConsistent` failed for him).
/// Its body is that player's online id.
const PLAYER_DATA_REQUEST: u16 = 15;
/// `VehicleEnter` (81) and `VehicleExit` (82) from PZ 42.22.2 `PacketTypes$PacketType`.
const VEHICLE_ENTER: u16 = 81;
const VEHICLE_EXIT: u16 = 82;

/// Delays in buckets of 50 us up to 50 ms (longer ones count in the last bucket; `max` is exact).
struct Hist {
    buckets: Vec<u32>,
    n: u64,
    max_us: u64,
}

impl Hist {
    const STEP_US: u64 = 50;
    const BUCKETS: usize = 1000;

    fn new() -> Hist {
        Hist { buckets: vec![0; Hist::BUCKETS], n: 0, max_us: 0 }
    }

    fn add(&mut self, d: Duration) {
        let us = d.as_micros() as u64;
        let b = ((us / Hist::STEP_US) as usize).min(Hist::BUCKETS - 1);
        self.buckets[b] = self.buckets[b].saturating_add(1);
        self.n += 1;
        self.max_us = self.max_us.max(us);
    }

    /// The upper edge of the bucket that holds the p-th percentile, in us.
    fn pct(&self, p: f64) -> u64 {
        let want = ((self.n as f64) * p / 100.0).ceil().max(1.0) as u64;
        let mut seen = 0u64;
        for (i, c) in self.buckets.iter().enumerate() {
            seen += *c as u64;
            if seen >= want {
                return ((i as u64 + 1) * Hist::STEP_US).min(self.max_us.max(Hist::STEP_US));
            }
        }
        self.max_us
    }

    fn line(&self) -> String {
        if self.n == 0 {
            return "n=0".to_string();
        }
        format!("n={} p50<={} p90<={} p99<={} max={} us", self.n, self.pct(50.0), self.pct(90.0), self.pct(99.0), self.max_us)
    }
}

fn front_ev(e: FrontEvent<'_>) -> FrontEv {
    match e {
        FrontEvent::Connected { addr, .. } => FrontEv::Connected(addr),
        FrontEvent::User { addr, reliability, channel, data } => FrontEv::User(addr, reliability, channel, data.to_vec()),
        FrontEvent::Disconnected { addr, .. } => FrontEv::Gone(addr),
    }
}

/// The player is in the world on session `u`: from now on its ACKs are held up to 10 ms and sent
/// as one run of ranges (decision (c); `--no-coalesce-acks` keeps one ACK per datagram). The
/// live session takes the setting at once (the load client's `set_coalesce_acks`, r12).
/// True when it turned holding on.
fn in_world(sh: &Shared, u: &mut Up) -> bool {
    if sh.cfg.coalesce_acks && !u.rak.coalesces_acks() {
        u.rak.set_coalesce_acks(true);
        return true;
    }
    false
}

/// A client's PlayerUpdate as its server relays it to the other clients: the same bytes, with
/// the player named by his online id `id` in place of the local index the client wrote
/// (the `ConnectionPlayer` short, the first two bytes of the body).
fn as_relayed(m: &[u8], id: i16) -> Vec<u8> {
    let mut copy = m.to_vec();
    if let Some(n) = copy.get_mut(3..5) {
        n.copy_from_slice(&id.to_be_bytes());
    }
    copy
}

/// Floor 2 (docs/BORDER.md, open 7 step 2): the same, for a message that names its player
/// at body offset `at` (State 87: after x, y, z, at 12). Too short: as it is.
fn named_as(m: &[u8], at: usize, id: i16) -> Vec<u8> {
    let mut copy = m.to_vec();
    if let Some(n) = copy.get_mut(3 + at..3 + at + 2) {
        n.copy_from_slice(&id.to_be_bytes());
    }
    copy
}

/// The i16 at body offset `at` of a game message (None: too short).
fn id_at(m: &[u8], at: usize) -> Option<i16> {
    pz::split(m).and_then(|(_, b)| b.get(at..at + 2)).map(|n| i16::from_be_bytes([n[0], n[1]]))
}

/// Floor 2: where a State names its player in the body.
const STATE_ID_AT: usize = 12;
/// Floor 2: the server's own copies of a result (Equip, SyncClothing, SyncVisuals) reach every
/// one of its clients in range within this long of each other; the door copies one of them.
const RESULT_DEDUP_MS: u64 = 1000;

/// The player a PlayerUpdate names, read from the bytes as they go out (-1: too short).
fn named(m: &[u8]) -> i16 {
    pz::split(m).and_then(|(_, b)| recv::player_update(b).ok()).map_or(-1, |(id, ..)| id)
}

fn v4(a: SocketAddr) -> Option<SocketAddrV4> {
    match a {
        SocketAddr::V4(v) => Some(v),
        SocketAddr::V6(_) => None,
    }
}

impl Terminator {
    pub(crate) fn new(sh: Arc<Shared>) -> std::io::Result<Terminator> {
        let poller = Arc::new(polling::Poller::new()?);
        let listen = sh.listen.local_addr().ok().and_then(v4).unwrap_or(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
        let seed = std::process::id() as u64 ^ (sh.start.elapsed().as_nanos() as u64).rotate_left(17) ^ 0x4b4e_4f58_4644_4f52;
        let w = sh.cfg.trace.as_ref().and_then(|f| match File::create(f) {
            Ok(f) => Some(BufWriter::new(TimedFile { f, spent: Duration::ZERO, calls: 0, longest: Duration::ZERO, hist: Hist::new() })),
            Err(e) => {
                eprintln!("KNOX FRONTDOOR | cannot write the trace {}: {e}", f.display());
                None
            }
        });
        let trace = Tracer { w, start: sh.start, flushed_ms: 0 };
        let gate = vec![None; sh.backends.len()];
        let slot_first = sh.cfg.slot_first;
        let helper = sh.cfg.border.as_ref().and_then(|_| UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).ok());
        let chat_ids = vec![HashMap::new(); sh.backends.len()];
        let pool = if sh.cfg.client_sockets && sh.cfg.send_threads > 0 { Some(SendPool::spawn(sh.cfg.send_threads, sh.cfg.raise_priority)?) } else { None };
        let region_map = sh.cfg.border.as_ref().map(|b| b.regions.clone().unwrap_or_else(|| RegionMap::split_x(b.x)));
        let balancer = crate::DynamicBalancer {
            enabled: sh.cfg.border.as_ref().is_some_and(|b| b.rebalance),
            ..crate::DynamicBalancer::default()
        };
        let border_on = sh.cfg.border.as_ref().is_some_and(|b| b.start_on);
        let homes = PlayerHomeStore::load(sh.cfg.state_file.clone());
        let limiter = HandshakeLimiter::new(sh.cfg.max_handshakes_per_ip, sh.cfg.handshake_window_ms, sh.cfg.rate_limit_loopback);
        Ok(Terminator { sh, trace, front: RakServer::new(ServerConfig::new(listen, seed)), players: HashMap::new(), guid: seed, buf: vec![0u8; crate::MAX_DATAGRAM], out: Vec::new(), border_on, gate, helper, border_tick_ms: 0, slot_next: slot_first, slot_freed: std::collections::VecDeque::new(), lat_up: Hist::new(), lat_down: Hist::new(), lat_down_msg: Hist::new(), lat_down_move: Hist::new(), lat_down_windowed: Hist::new(), lat_down_wait: Hist::new(), pass_ups: 0, pump_started: None, lat_up_msg: Hist::new(), cur_msg: false, flush: Vec::new(), lat_pass: Hist::new(), slow_logged: 0, desc: HashMap::new(), mirror_tick_ms: 0, mirror_updates: 0, mirror_descs: 0, mirror_held: 0, mirror_gone: 0, mirror_asked: 0, mirror_states: 0, mirror_results: 0, chat_ids, mirror_chats: 0, results_seen: HashMap::new(), sent_at: HashMap::new(), poller, next_key: 0, events: polling::Events::new(), ready: Vec::new(), ready_set: HashSet::new(), more: false, csocks: HashMap::new(), ckeys: HashMap::new(), bulk_turn: 0, bulk_held: 0, bulk_sent: 0, bulk_dgrams: 0, bulk_max_queue: 0, bulk_cut: 0, pool, region_map, balancer, homes, limiter, #[cfg(feature = "socket-time")] st: SockTime::new() })
    }

    /// The terminator's thread: client datagrams and commands from channels, every server
    /// session's socket polled each period.
    pub(crate) fn run(mut self, rx: Receiver<Inbound>, cmds: Receiver<Cmd>) {
        crate::priority::raise_and_log(self.sh.cfg.raise_priority);
        let period = self.sh.cfg.poll_period.max(Duration::from_micros(200));
        while !self.sh.stop.load(Relaxed) {
            // Lever A: with work left from the last pass, take only what is there now.
            let got = if self.more {
                match rx.try_recv() {
                    Ok(v) => Ok(v),
                    Err(std::sync::mpsc::TryRecvError::Empty) => Err(RecvTimeoutError::Timeout),
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => Err(RecvTimeoutError::Disconnected),
                }
            } else {
                rx.recv_timeout(period)
            };
            let t0 = Instant::now();
            let _ = self.trace.take_writes();
            self.pass_ups = 0;
            self.flush.clear();
            self.cur_msg = false;
            match got {
                Ok(inb) => {
                    self.on_client(inb);
                    while let Ok(inb) = rx.try_recv() {
                        self.on_client(inb);
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
            while let Ok(c) = cmds.try_recv() {
                self.command(c);
            }
            let pump_start = Instant::now();
            let down_before: u64 = self.sh.backends.iter().map(|b| b.pkts_down.load(Relaxed)).sum();
            self.pump_servers(&rx);
            let ups = self.pass_ups;
            let pump_end = Instant::now();
            let now = self.sh.now_ms();
            if self.mirror_on() && now.saturating_sub(self.mirror_tick_ms) >= MIRROR_TICK_MS {
                self.mirror_tick_ms = now;
                self.mirror_list();
            }
            if self.border_on && now.saturating_sub(self.border_tick_ms) >= 10 {
                self.border_tick_ms = now;
                self.border_tick(now);
            }
            let listen = &self.sh.listen;
            let csocks = &self.csocks;
            let pool = &mut self.pool;
            let mut evs = Vec::new();
            let sent_at = &mut self.sent_at;
            self.front.poll(
                now,
                &mut |to, b| {
                    send_or_stage(listen, csocks, pool, to, b);
                    sent_at.insert(to, Instant::now());
                },
                &mut |e| evs.push(front_ev(e)),
            );
            self.ship_staged();
            self.drain_done();
            self.down_sent();
            self.sent_at.clear();
            self.front_events(now, evs);
            if let Some(prev) = self.pump_started.replace(pump_start) {
                self.lat_down.add(prev.elapsed());
            }
            // A client whose session is gone without an event (it closed or was closed).
            let front = &self.front;
            let gone: Vec<SocketAddrV4> = self.players.keys().filter(|a| front.peer(a).is_none()).copied().collect();
            for a in gone {
                self.remove(a, "the client's session ended");
            }
            self.sh.term_live.store(self.players.len(), Relaxed);
            let poll_end = Instant::now();
            self.trace.flush_every(now, 200);
            let pass = t0.elapsed();
            self.lat_pass.add(pass);
            let (tw_spent, tw_calls, tw_longest) = self.trace.take_writes();
            if pass >= SLOW_PASS && self.slow_logged < SLOW_PASS_LINES {
                self.slow_logged += 1;
                let down: u64 = self.sh.backends.iter().map(|b| b.pkts_down.load(Relaxed)).sum::<u64>() - down_before;
                println!(
                    "KNOX FRONTDOOR | slow pass {} | {} us at t={} ms: client datagrams in {} us ({} in the whole pass), server sockets read and sent on {} us ({} messages down), border and send to clients {} us, trace {} us; trace file writes in the pass {} us in {} calls (longest {} us) | players {}",
                    self.slow_logged,
                    pass.as_micros(),
                    now,
                    (pump_start - t0).as_micros(),
                    ups,
                    (pump_end - pump_start).as_micros(),
                    down,
                    (poll_end - pump_end).as_micros(),
                    poll_end.elapsed().as_micros(),
                    tw_spent.as_micros(),
                    tw_calls,
                    tw_longest.as_micros(),
                    self.players.len()
                );
            }
        }
        let all: Vec<SocketAddrV4> = self.players.keys().copied().collect();
        for a in all {
            self.remove(a, "door stopping");
        }
        let _ = self.homes.flush();
        self.trace.flush_every(u64::MAX, 0);
    }

    fn on_client(&mut self, inb: Inbound) {
        self.pass_ups += 1;
        self.cur_msg = false;
        let now = self.sh.now_ms();
        // Per-IP handshake flood protection: only applies to unconnected source addresses.
        if self.front.peer(&inb.from).is_none() && !self.limiter.allow(*inb.from.ip(), now) {
            self.sh.refused.fetch_add(1, Relaxed);
            return;
        }
        let mut evs = Vec::new();
        let listen = &self.sh.listen;
        let csocks = &self.csocks;
        self.front.on_udp(
            now,
            inb.from,
            &inb.data,
            &mut |to, b| {
                send_out(listen, csocks, to, b);
            },
            &mut |e| evs.push(front_ev(e)),
        );
        self.front_events(now, evs);
        // What this datagram queued for the player's server goes to its socket now, not when
        // the pass reaches the player in `pump_servers`, behind every other player's server
        // traffic (the client-to-server tail, docs/FRONTDOOR.md).
        let mut flush = std::mem::take(&mut self.flush);
        flush.dedup();
        for a in flush {
            self.send_up_now(now, a);
        }
        self.lat_up.add(inb.at.elapsed());
        let msg = std::mem::take(&mut self.cur_msg);
        if msg {
            self.lat_up_msg.add(inb.at.elapsed());
        }
        #[cfg(feature = "socket-time")]
        match inb.waited {
            Some(w) => {
                let full = inb.at.elapsed() + w;
                self.st.up_wait.add(w);
                self.st.up_full.add(full);
                if msg {
                    self.st.up_full_msg.add(full);
                }
            }
            None => self.st.up_unstamped += 1,
        }
    }

    /// Polls the player's current server session at once, so what the client's datagram
    /// queued goes out now. The session's events (once connected, only a close) wait for
    /// `pump_servers`, kept with the session's backend.
    fn send_up_now(&mut self, now: u64, a: SocketAddrV4) {
        let Some(p) = self.players.get_mut(&a) else { return };
        let Player { cur, up_deferred, .. } = p;
        let Some(u) = cur.as_mut() else { return };
        if !u.rak.is_connected() {
            return;
        }
        let backend = u.backend;
        let Up { sock, rak, .. } = u;
        rak.poll(
            now,
            &mut |d| {
                let _ = sock.send(d);
            },
            &mut |e| {
                up_deferred.push((
                    backend,
                    match e {
                        Event::Connected { .. } => UpEv::Connected,
                        Event::User(m) => UpEv::User(Reliability::ReliableOrdered, 0, m.to_vec(), None),
                        Event::Closed(r) => UpEv::Closed(r.describe()),
                    },
                ))
            },
        );
    }

    fn front_events(&mut self, now: u64, evs: Vec<FrontEv>) {
        for e in evs {
            match e {
                FrontEv::Connected(a) => self.connected(now, a),
                FrontEv::User(a, r, ch, m) => {
                    // Once per client datagram that carried at least one game message.
                    self.cur_msg = true;
                    if self.flush.last() != Some(&a) {
                        self.flush.push(a);
                    }
                    self.client_message(now, a, r, ch, m)
                }
                FrontEv::Gone(a) => self.remove(a, "the client disconnected"),
            }
        }
    }

    fn pick(&self) -> usize {
        let b = &self.sh.backends;
        match self.sh.cfg.rule {
            crate::Rule::Fixed(i) => i,
            crate::Rule::RoundRobin => self.sh.rr.fetch_add(1, Relaxed) % b.len(),
            crate::Rule::Least => (0..b.len()).min_by_key(|&i| (b[i].live.load(Relaxed), i)).unwrap_or(0),
        }
    }

    fn open(&mut self, now: u64, backend: usize, step: Step) -> Result<Up, String> {
        let server = v4(self.sh.cfg.backends[backend]).ok_or("terminating needs IPv4 backends")?;
        let sock = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).map_err(|e| e.to_string())?;
        sock.connect(server).map_err(|e| e.to_string())?;
        sock.set_nonblocking(true).map_err(|e| e.to_string())?;
        let port = sock.local_addr().map_err(|e| e.to_string())?.port();
        self.next_key = self.next_key.wrapping_add(1);
        let sock = Watched::new(sock, &self.poller, self.next_key).map_err(|e| format!("cannot watch the server socket: {e}"))?;
        let ip = if server.ip().is_loopback() { Ipv4Addr::LOCALHOST } else { Ipv4Addr::UNSPECIFIED };
        self.guid = self.guid.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        let mut rak = RakClient::new(self.guid, server, SocketAddrV4::new(ip, port), b"");
        // Decision (c), ACKs held and sent as ranges, starts only once the player is in the
        // world on this session (`in_world`): held during the login exchange, they doubled the
        // time to the world on a stock server (knox-server's pair, via rust-load-client:
        // p50 128 against 62 ms), since the server waits on each ACK there.
        rak.start(now, &mut |d| {
            let _ = sock.send(d);
        });
        self.sh.open_sockets.fetch_add(1, Relaxed);
        Ok(Up { backend, sock, rak, step, opened_ms: now, hold: false, go: false, held_ms: None, go_ms: None, drained_at: None })
    }

    fn close_up(&mut self, now: u64, port: u16, mut up: Up) {
        self.trace.ev("close", port, Some(up.backend), None, format!("{:?}", up.step));
        let sock = &up.sock;
        up.rak.disconnect(now, &mut |d| {
            let _ = sock.send(d);
        });
        if up.step == Step::Relay {
            self.sh.backends[up.backend].live.fetch_sub(1, Relaxed);
        }
        self.sh.open_sockets.fetch_sub(1, Relaxed);
    }

    fn connected(&mut self, now: u64, a: SocketAddrV4) {
        if self.players.contains_key(&a) {
            return;
        }
        let backend = self.pick();
        let up = match self.open(now, backend, Step::Relay) {
            Ok(u) => u,
            Err(_) => {
                self.sh.open_errors.fetch_add(1, Relaxed);
                return;
            }
        };
        let c = &self.sh.backends[backend];
        c.live.fetch_add(1, Relaxed);
        c.clients.fetch_add(1, Relaxed);
        self.trace.ev("connect", a.port(), Some(backend), None, "");
        self.players.insert(
            a,
            Player {
                client: a,
                username: String::new(),
                cur: Some(up),
                next: None,
                rec: Recorded::default(),
                online_id: None,
                waiting: Vec::new(),
                dropped: 0,
                swallowed: 0,
                up_pkts: 0,
                down_pkts: 0,
                last_down_ms: None,
                max_gap_ms: 0,
                max_gap_at_ms: 0,
                switch_last_down_ms: None,
                switch_gap_ms: None,
                switches: 0,
                last: String::new(),
                made_new: false,
                detach_next: None,
                pos: None,
                crossing: None,
                up_deferred: Vec::new(),
                last_switch_ms: None,
                cross_waiting_ms: None,
                border_switches: 0,
                refusals: 0,
                known: HashSet::new(),
                down_at: std::collections::VecDeque::new(),
                down_windowed: false,
                bulk: std::collections::VecDeque::new(),
                slot: None,
                in_vehicle: false,
            },
        );
        // Lever B: from here he has his own socket (closed in `remove`).
        if self.sh.cfg.client_sockets {
            self.open_client(a);
        }
    }

    fn remove(&mut self, a: SocketAddrV4, why: &str) {
        let now = self.sh.now_ms();
        if let Some(sp) = self.pool.as_mut() {
            sp.socks.remove(&a);
            sp.staged.remove(&a);
        }
        if let Some(w) = self.csocks.remove(&a) {
            self.ckeys.remove(&w.key());
        }
        for g in self.gate.iter_mut() {
            if *g == Some(a) {
                *g = None;
            }
        }
        if let Some(mut p) = self.players.remove(&a) {
            if !p.username.is_empty() {
                if let Some(b) = p.cur.as_ref().map(|u| u.backend) {
                    if self.homes.set(&p.username, b) {
                        let _ = self.homes.flush();
                    }
                }
            }
            if let Some(u) = p.cur.take() {
                self.close_up(now, a.port(), u);
            }
            if let Some(u) = p.next.take() {
                self.close_up(now, a.port(), u);
            }
            self.trace.ev("removed", a.port(), None, None, why);
            if let (Some(dir), Some(s)) = (self.sh.cfg.slot_dir.as_ref(), p.slot) {
                let _ = std::fs::remove_file(slot_path(dir, &p.username));
                self.slot_freed.push_back((s, now));
            }
            println!("KNOX FRONTDOOR | removed ({why}): {}", p.line());
            if let Some(id) = p.online_id {
                self.mirror_left(a, id);
            }
        }
    }

    /// Open 7 is on: a border with the mirror.
    fn mirror_on(&self) -> bool {
        self.sh.cfg.border.as_ref().is_some_and(|b| b.mirror)
    }

    /// One player list (docs/BORDER.md, open 7), on the way down to client `a`: keeps every
    /// description a server sends, and holds back what would make a player in the cluster
    /// appear twice or vanish: a description `a` already has, and a PlayerTimeout for a player
    /// still in the cluster (the server he left at a crossing sends one to all its clients).
    fn mirror_hold(&mut self, a: SocketAddrV4, r: Reliability, ch: u8, m: &[u8]) -> bool {
        if !self.mirror_on() {
            return false;
        }
        let Some((t, body)) = pz::split(m) else { return false };
        if body.len() < 2 {
            return false;
        }
        let id = i16::from_be_bytes([body[0], body[1]]);
        match t {
            pzid::CONNECTED_PLAYER if id != -1 => {
                let backend = self.players.get(&a).and_then(|p| p.cur.as_ref()).map(|u| u.backend);
                if let Some(b) = backend {
                    self.desc.insert(id, (b, r, ch, m.to_vec()));
                }
                let Some(p) = self.players.get_mut(&a) else { return false };
                if p.known.insert(id) {
                    return false;
                }
                self.mirror_held += 1;
                self.trace.ev("mirror", a.port(), backend, None, format!("held: the description of {id}, which this client has"));
                true
            }
            pzid::PLAYER_TIMEOUT => {
                if self.players.iter().any(|(k, q)| *k != a && q.online_id == Some(id)) {
                    self.mirror_held += 1;
                    self.trace.ev("mirror", a.port(), None, None, format!("held: a timeout for {id}, who is still in the cluster"));
                    return true;
                }
                if let Some(p) = self.players.get_mut(&a) {
                    p.known.remove(&id);
                }
                false
            }
            _ => false,
        }
    }

    /// Floor 2: a result a server sends its own client `a` about another player (Equip 19 with
    /// the whole item, SyncClothing 17, SyncVisuals 18; the owner's online id at body 0) goes
    /// once, as the server wrote it, to the clients on other servers within range of the owner
    /// that know him. The door holds no inventory, so it can only copy the server's output: a
    /// player alone on his server, whose server sends it to no one, is not covered.
    fn mirror_result(&mut self, a: SocketAddrV4, r: Reliability, ch: u8, m: &[u8]) {
        if !self.mirror_on() {
            return;
        }
        let Some((t, body)) = pz::split(m) else { return };
        if !matches!(t, pzid::EQUIP | pzid::SYNC_CLOTHING | pzid::SYNC_VISUALS) || body.len() < 2 {
            return;
        }
        let owner = i16::from_be_bytes([body[0], body[1]]);
        let Some(b) = self.players.get(&a).and_then(|p| p.cur.as_ref()).map(|u| u.backend) else { return };
        let Some((oa, (x, y))) = self.players.iter().find(|(_, q)| q.online_id == Some(owner) && q.cur.as_ref().is_some_and(|u| u.backend == b)).and_then(|(k, q)| q.pos.map(|p| (*k, p))) else { return };
        if a == oa {
            // His own echo: the server sends it him once, and others twice (2026-11-30 floor-2
            // run 2); it is not what others see, so it never carries.
            return;
        }
        let now = self.sh.now_ms();
        let mut h = std::collections::hash_map::DefaultHasher::new();
        std::hash::Hash::hash(m, &mut h);
        let key = (owner, t, std::hash::Hasher::finish(&h));
        if !result_to_copy(&mut self.results_seen, key, a, now) {
            return;
        }
        let to: Vec<SocketAddrV4> = self
            .players
            .iter()
            .filter(|(k, q)| {
                **k != oa
                    && q.cur.as_ref().is_some_and(|u| u.backend != b && u.rak.is_connected())
                    && q.known.contains(&owner)
                    && q.pos.is_some_and(|(qx, qy)| (qx - x).abs() <= MIRROR_RANGE && (qy - y).abs() <= MIRROR_RANGE)
            })
            .map(|(k, _)| *k)
            .collect();
        let what = match t {
            pzid::EQUIP => "Equip",
            pzid::SYNC_CLOTHING => "SyncClothing",
            _ => "SyncVisuals",
        };
        for c in to {
            self.front.send(c, r, ch, m);
            self.mirror_results += 1;
            self.trace.ev("mirror", c.port(), Some(b), Some(m), format!("copy of {owner}'s {what}, from his server's own"));
        }
    }

    /// Chat across the line: a server's chat id for each chat type, from a PlayerJoinChat it
    /// sends (in a login or after).
    fn learn_chat(&mut self, b: usize, m: &[u8]) {
        let Some((PLAYER_JOIN_CHAT, body)) = pz::split(m) else { return };
        let mut rd = Reader::new(body);
        if let (Ok(kind), Ok(_tab), Ok(id)) = (rd.i32be(), rd.i16be(), rd.i32be()) {
            if let Some(ids) = self.chat_ids.get_mut(b) {
                ids.insert(kind, id);
            }
        }
    }

    /// Chat across the line. A server's chat ids are learnt from the PlayerJoinChat it sends;
    /// a chat message it sends one of its clients (copied once, from one client's stream, as
    /// `result_to_copy` decides) goes to the clients on the other servers with the chat id of
    /// the same type there: general to all of them, say within 30 tiles of the author, shout
    /// within 60. Whisper, faction, safehouse, radio, admin and server chats are not copied.
    fn mirror_chat(&mut self, a: SocketAddrV4, r: Reliability, ch: u8, m: &[u8]) {
        if !self.mirror_on() {
            return;
        }
        let Some((t, body)) = pz::split(m) else { return };
        if t != CHAT_MESSAGE_TO_PLAYER {
            return;
        }
        let Some(b) = self.players.get(&a).and_then(|p| p.cur.as_ref()).map(|u| u.backend) else { return };
        let Some((id, author)) = chat_id_author(body) else { return };
        let Some(kind) = self.chat_ids.get(b).and_then(|ids| ids.iter().find(|(_, v)| **v == id).map(|(k, _)| *k)) else { return };
        let range = match kind {
            CHAT_GENERAL => None,
            CHAT_SAY => Some(30.0f32),
            CHAT_SHOUT => Some(60.0f32),
            _ => return,
        };
        let from = if range.is_some() {
            match self.players.values().find(|q| q.username == author && q.cur.as_ref().is_some_and(|u| u.backend == b)).and_then(|q| q.pos) {
                Some(xy) => Some(xy),
                None => return, // a ranged chat by someone the door cannot place
            }
        } else {
            None
        };
        let now = self.sh.now_ms();
        let mut h = std::collections::hash_map::DefaultHasher::new();
        std::hash::Hash::hash(m, &mut h);
        if !result_to_copy(&mut self.results_seen, (i16::MIN, t, std::hash::Hasher::finish(&h)), a, now) {
            return;
        }
        let to: Vec<(SocketAddrV4, i32)> = self
            .players
            .iter()
            .filter_map(|(k, q)| {
                let u = q.cur.as_ref()?;
                if u.backend == b || !u.rak.is_connected() {
                    return None;
                }
                if let (Some(far), Some((x, y))) = (range, from) {
                    let (qx, qy) = q.pos?;
                    if (qx - x).hypot(qy - y) > far {
                        return None;
                    }
                }
                let id = *self.chat_ids.get(u.backend)?.get(&kind)?;
                Some((*k, id))
            })
            .collect();
        let what = match kind {
            CHAT_GENERAL => "general",
            CHAT_SAY => "say",
            _ => "shout",
        };
        for (c, id) in to {
            let copy = chat_with_id(m, id);
            self.front.send(c, r, ch, &copy);
            self.mirror_chats += 1;
            self.trace.ev("mirror", c.port(), Some(b), Some(&copy), format!("copy of {author}'s {what} chat, from his server's own"));
        }
    }

    /// Every client in the world gets the description of every player in the cluster it does
    /// not have yet, from whichever server sent it last.
    fn mirror_list(&mut self) {
        let present: Vec<i16> = self.players.values().filter_map(|p| p.online_id).collect();
        let keys: Vec<SocketAddrV4> = self.players.keys().copied().collect();
        for a in keys {
            let Some(q) = self.players.get_mut(&a) else { continue };
            let Some(own) = q.online_id else { continue };
            if !q.cur.as_ref().is_some_and(|u| u.rak.is_connected()) {
                continue;
            }
            for id in &present {
                if *id == own || q.known.contains(id) {
                    continue;
                }
                let Some((b, r, ch, m)) = self.desc.get(id) else { continue };
                q.known.insert(*id);
                self.front.send(a, *r, *ch, m);
                self.mirror_descs += 1;
                self.trace.ev("mirror", a.port(), Some(*b), Some(m), format!("the description of {id}, from backend {b}"));
            }
        }
    }

    /// A player left the cluster: every client that had his description is told, since only
    /// his own server's clients hear it from that server.
    fn mirror_left(&mut self, gone: SocketAddrV4, id: i16) {
        if !self.mirror_on() {
            return;
        }
        self.desc.remove(&id);
        let mut m = vec![knox_loadclient::raknet::id::USER_PACKET];
        m.extend_from_slice(&pzid::PLAYER_TIMEOUT.to_be_bytes());
        m.extend_from_slice(&id.to_be_bytes());
        let keys: Vec<SocketAddrV4> = self.players.keys().copied().collect();
        for a in keys {
            if a == gone {
                continue;
            }
            let Some(q) = self.players.get_mut(&a) else { continue };
            if q.known.remove(&id) {
                self.front.send(a, Reliability::ReliableOrdered, 0, &m);
                self.mirror_gone += 1;
                self.trace.ev("mirror", a.port(), None, Some(&m), format!("{id} left the cluster"));
            }
        }
    }

    fn client_message(&mut self, now: u64, a: SocketAddrV4, r: Reliability, ch: u8, m: Vec<u8>) {
        // `--slot-dir`: the player's slot, chosen and written before its first Login goes on.
        if let (Some(dir), Some((pzid::LOGIN, body))) = (self.sh.cfg.slot_dir.clone(), pz::split(&m)) {
            if self.players.get(&a).is_some_and(|p| p.slot.is_none()) {
                let user = pz::read_utf(&mut Reader::new(body)).map(str::to_string).unwrap_or_default();
                let n = match self.slot_freed.front() {
                    Some(&(s, t)) if now.saturating_sub(t) >= SLOT_REUSE_MS || self.slot_next >= SLOT_MAX => {
                        self.slot_freed.pop_front();
                        s
                    }
                    _ => {
                        self.slot_next = self.slot_next.saturating_add(1);
                        self.slot_next - 1
                    }
                };
                match write_slot(&dir, &user, n) {
                    Ok(()) => {
                        if let Some(p) = self.players.get_mut(&a) {
                            p.slot = Some(n);
                        }
                        self.trace.ev("slot", a.port(), None, None, format!("{user} slot {n} (online id {})", n as i32 * 4));
                    }
                    Err(e) => self.trace.ev("slot", a.port(), None, None, format!("{user}: cannot write the slot file: {e}")),
                }
            }
        }
        // Returning-player routing: before forwarding the very first Login packet, if this
        // username last played on another backend, silently swap the speculative upstream session
        // to that backend so the player reconnects directly to their latest character row.
        let reroute_home: Option<(String, usize)> = if let Some((pzid::LOGIN, body)) = pz::split(&m) {
            if self.players.get(&a).is_some_and(|p| p.rec.login.is_none()) {
                let user = pz::read_utf(&mut Reader::new(body)).map(str::to_string).unwrap_or_default();
                if let Some(want) = self.homes.get(&user).filter(|&b| b < self.sh.backends.len()) {
                    if self.players.get(&a).and_then(|p| p.cur.as_ref()).is_some_and(|u| u.backend != want) {
                        Some((user, want))
                    } else {
                        None
                    }
                } else {
                    if let Some(cur_b) = self.players.get(&a).and_then(|p| p.cur.as_ref()).map(|u| u.backend) {
                        if self.homes.set(&user, cur_b) {
                            let _ = self.homes.flush();
                        }
                    }
                    None
                }
            } else {
                None
            }
        } else {
            None
        };
        if let Some((user, want)) = reroute_home {
            match self.open(now, want, Step::Relay) {
                Ok(new_up) => {
                    let old = self.players.get_mut(&a).and_then(|p| p.cur.replace(new_up));
                    let c = &self.sh.backends[want];
                    c.live.fetch_add(1, Relaxed);
                    c.clients.fetch_add(1, Relaxed);
                    if let Some(o) = old {
                        self.trace.ev("home", a.port(), Some(want), None, format!("returning player {user}: {} -> {want}", o.backend));
                        self.close_up(now, a.port(), o);
                    }
                }
                Err(e) => {
                    self.trace.ev("home", a.port(), Some(want), None, format!("returning player {user} -> {want} failed: {e}"));
                }
            }
        }
        let Some(p) = self.players.get_mut(&a) else { return };
        if let Some((t, body)) = pz::split(&m) {
            match t {
                pzid::LOGIN => {
                    if p.rec.login.is_none() {
                        p.username = pz::read_utf(&mut Reader::new(body)).map(str::to_string).unwrap_or_default();
                        p.rec.login = Some(m.clone());
                    }
                }
                VEHICLE_ENTER => p.in_vehicle = true,
                VEHICLE_EXIT => p.in_vehicle = false,
                pzid::LOGIN_QUEUE_DONE => p.rec.queue_done = Some(m.clone()),
                pzid::LOAD_PLAYER_PROFILE => {
                    if p.rec.profile.is_none() {
                        p.rec.profile = Some(m.clone());
                    }
                }
                pzid::CREATE_PLAYER => p.rec.create = Some(m.clone()),
                pzid::PLAYER_CONNECT => p.rec.connect = Some(m.clone()),
                pzid::PLAYER_UPDATE_RELIABLE | pzid::PLAYER_UPDATE_UNRELIABLE => {
                    if let Ok((_, x, y, _)) = recv::player_update(body) {
                        if x.is_finite() && y.is_finite() {
                            p.pos = Some((x, y));
                        }
                    }
                }
                // Open 7: the client says it does not have this player, whatever the list says
                // (it drops a player it has not heard from for a while). Forget him, so the
                // server's answer goes down and the next list fills him in from any server.
                PLAYER_DATA_REQUEST if body.len() >= 2 => {
                    let id = i16::from_be_bytes([body[0], body[1]]);
                    if p.known.remove(&id) {
                        self.mirror_asked += 1;
                    }
                }
                _ => {}
            }
        }
        // Open 7: a player's own movement, as his client wrote it, to the clients on another
        // server within range that have his description. A client names its own player by its
        // local index (`ConnectionPlayer.set`: `getIndex()` on a client); the server rewrites
        // that to the online id when it relays (`ConnectionPlayer.parse` on the server, then
        // `write`), and the copy must too, or the other clients move whoever has online id 0.
        let kind = pz::split(&m).map(|(t, _)| t);
        let is_update = matches!(kind, Some(pzid::PLAYER_UPDATE_RELIABLE | pzid::PLAYER_UPDATE_UNRELIABLE));
        // Floor 2: a State (87) goes with every action and movement change, and its server
        // forwards it byte for byte; copied as movement is, his online id written at 12.
        let is_state = kind == Some(pzid::STATE);
        let from = match (is_update || is_state, p.online_id, p.cur.as_ref().map(|u| u.backend), p.pos) {
            (true, Some(id), Some(b), Some(pos)) => Some((id, b, pos)),
            _ => None,
        };
        if let Some((id, b, (x, y))) = from.filter(|_| self.mirror_on()) {
            let to: Vec<SocketAddrV4> = self
                .players
                .iter()
                .filter(|(k, q)| {
                    **k != a
                        && q.cur.as_ref().is_some_and(|u| u.backend != b && u.rak.is_connected())
                        && q.known.contains(&id)
                        && q.pos.is_some_and(|(qx, qy)| (qx - x).abs() <= MIRROR_RANGE && (qy - y).abs() <= MIRROR_RANGE)
                })
                .map(|(k, _)| *k)
                .collect();
            if !to.is_empty() && is_state {
                let copy = named_as(&m, STATE_ID_AT, id);
                let names = id_at(&copy, STATE_ID_AT).unwrap_or(-1);
                for t in to {
                    self.front.send(t, r, ch, &copy);
                    self.mirror_states += 1;
                    self.trace.ev("mirror", t.port(), Some(b), Some(&copy), format!("copy of {id}'s State, names {names}"));
                }
            } else if !to.is_empty() {
                let copy = as_relayed(&m, id);
                let names = named(&copy);
                for t in to {
                    self.front.send(t, r, ch, &copy);
                    self.mirror_updates += 1;
                    // The judge checks every copy names its owner (border-judge.py).
                    self.trace.ev("mirror", t.port(), Some(b), Some(&copy), format!("copy of {id}'s update, names {names}"));
                }
            }
        }
        let Some(p) = self.players.get_mut(&a) else { return };
        match p.cur.as_mut() {
            Some(u) if u.rak.is_connected() => {
                u.rak.send(r, ch, &m);
                p.up_pkts += 1;
                let c = &self.sh.backends[u.backend];
                c.pkts_up.fetch_add(1, Relaxed);
                c.bytes_up.fetch_add(m.len() as u64, Relaxed);
                self.trace.ev("up", a.port(), Some(u.backend), Some(&m), class(r, ch));
            }
            Some(u) => {
                self.trace.ev("up-wait", a.port(), Some(u.backend), Some(&m), class(r, ch));
                p.waiting.push((r, ch, m));
            }
            // A border crossing between the detach and the switch: kept for the new server
            // (docs/BORDER.md), sent there at the switch.
            None if p.crossing.is_some() && p.next.is_some() && p.waiting.len() < KEEP_MAX => {
                self.trace.ev("up-keep", a.port(), p.next.as_ref().map(|n| n.backend), Some(&m), class(r, ch));
                p.waiting.push((r, ch, m));
            }
            None => {
                p.dropped += 1;
                self.trace.ev("up-drop", a.port(), None, Some(&m), class(r, ch));
            }
        }
    }

    fn pump_servers(&mut self, rx: &Receiver<Inbound>) {
        let now = self.sh.now_ms();
        // Lever A: each socket is read at most `read_slice` datagrams per pass; what is left is
        // reported again (level-triggered) and read next pass, which starts at once (`more`).
        let read_limit = self.sh.cfg.felt_first.then_some(self.sh.cfg.read_slice);
        let mut more = false;
        // Step 2: which server sockets have data. Level-triggered, so a socket left with data
        // is reported again next pass. If the wait fails, every socket is tried this pass.
        let checked_at = Instant::now();
        let mut read_all = !self.sh.cfg.readiness;
        if !read_all {
            match watch::ready(&self.poller, &mut self.events, &mut self.ready) {
                Ok(()) => {
                    self.ready_set.clear();
                    self.ready_set.extend(self.ready.iter().copied());
                }
                Err(e) => {
                    self.trace.ev("watch", 0, None, None, format!("the readiness wait failed, every socket is read this pass: {e}"));
                    read_all = true;
                }
            }
        }
        // Lever B: what the clients sent on their own sockets goes up first.
        self.read_clients(read_all);
        let keys: Vec<SocketAddrV4> = self.players.keys().copied().collect();
        for a in keys {
            for is_next in [false, true] {
                let evs = {
                    let Some(p) = self.players.get_mut(&a) else { break };
                    // First the events of an early poll (`send_up_now`), if the session that
                    // gave them is still the current one.
                    let deferred: Vec<UpEv> = if is_next {
                        Vec::new()
                    } else {
                        let now_backend = p.cur.as_ref().map(|u| u.backend);
                        std::mem::take(&mut p.up_deferred).into_iter().filter(|(b, _)| Some(*b) == now_backend).map(|(_, e)| e).collect()
                    };
                    let slot = if is_next { p.next.as_mut() } else { p.cur.as_mut() };
                    let Some(u) = slot else { continue };
                    // Events and user messages in the order they came, from two callbacks.
                    let evs: RefCell<Vec<UpEv>> = RefCell::new(deferred);
                    let Up { sock, rak, drained_at, .. } = u;
                    let readable = read_all || self.ready_set.contains(&sock.key());
                    if !readable {
                        // Found empty by the readiness check at the start of this pass.
                        *drained_at = Some(checked_at);
                    }
                    let read_at = std::cell::Cell::new(ReadAt {
                        at: Instant::now(),
                        #[cfg(feature = "socket-time")]
                        waited: Duration::ZERO,
                    });
                    let down_wait = &mut self.lat_down_wait;
                    #[cfg(feature = "socket-time")]
                    let st = &mut self.st;
                    let mut push = |e: Event<'_>| {
                        evs.borrow_mut().push(match e {
                            Event::Connected { .. } => UpEv::Connected,
                            // Only without the meta callback (rak.poll); not expected.
                            Event::User(m) => UpEv::User(Reliability::ReliableOrdered, 0, m.to_vec(), Some(read_at.get())),
                            Event::Closed(r) => UpEv::Closed(r.describe()),
                        })
                    };
                    let mut user = |r: Reliability, ch: u8, m: &[u8]| evs.borrow_mut().push(UpEv::User(r, ch, m.to_vec(), Some(read_at.get())));
                    let mut taken = 0usize;
                    loop {
                        if !readable {
                            break; // not reported readable: no read tried (step 2)
                        }
                        if read_limit.is_some_and(|k| taken >= k) {
                            more = true; // its read slice is used: the rest next pass
                            break;
                        }
                        // The socket-time build reads with the kernel's receive time as well.
                        #[cfg(feature = "socket-time")]
                        let got = sock.recv_timed(&mut self.buf);
                        #[cfg(not(feature = "socket-time"))]
                        let got = sock.recv(&mut self.buf).map(|n| (n, None::<Duration>));
                        match got {
                            Ok((n, waited)) => {
                                taken += 1;
                                // Down, exactly: when the door read this datagram; and how long
                                // it can have waited in the socket before (it came after the
                                // socket was last found empty).
                                let t = Instant::now();
                                let bound = drained_at.map(|d| t.saturating_duration_since(d));
                                if let Some(b) = bound {
                                    down_wait.add(b);
                                }
                                #[cfg(feature = "socket-time")]
                                st.datagram(waited, bound);
                                #[cfg(not(feature = "socket-time"))]
                                let _ = waited; // always None without the measurement build
                                read_at.set(ReadAt {
                                    at: t,
                                    #[cfg(feature = "socket-time")]
                                    waited: waited.unwrap_or_default(),
                                });
                                rak.on_udp_meta(
                                now,
                                &self.buf[..n],
                                &mut |d| {
                                    let _ = sock.send(d);
                                },
                                &mut push,
                                &mut user,
                            )
                            }
                            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                                *drained_at = Some(Instant::now());
                                break;
                            }
                            Err(e) if e.kind() == ErrorKind::Interrupted => {}
                            Err(_) => break,
                        }
                    }
                    rak.poll(
                        now,
                        &mut |d| {
                            let _ = sock.send(d);
                        },
                        &mut push,
                    );
                    evs.into_inner()
                };
                // Chat across the line: a server's chat ids, from what it sends in a login as
                // well as later (PlayerJoinChat comes with the join).
                let backend = self.players.get(&a).and_then(|p| if is_next { p.next.as_ref() } else { p.cur.as_ref() }).map(|u| u.backend);
                if let Some(b) = backend {
                    for e in &evs {
                        if let UpEv::User(_, _, m, _) = e {
                            self.learn_chat(b, m);
                        }
                    }
                }
                // A switch in the middle of a batch turns the rest of it into relay events.
                let mut from_next = is_next;
                for e in evs {
                    if from_next {
                        from_next = !self.login_event(now, a, e);
                    } else {
                        self.relay_event(now, a, e);
                    }
                }
            }
            // Step 1 for 6.C, send as you go: what this player's server just sent goes on to
            // his client now, so it waits for his share of a burst, not for every player's.
            if self.sh.cfg.send_as_you_go && self.players.get(&a).is_some_and(|p| !p.down_at.is_empty()) {
                let listen = &self.sh.listen;
                let csocks = &self.csocks;
                let pool = &mut self.pool;
                let sent_at = &mut self.sent_at;
                self.front.flush_peer(now, a, &mut |to, b| {
                    send_or_stage(listen, csocks, pool, to, b);
                    sent_at.insert(to, Instant::now());
                });
                self.ship_staged();
                self.down_sent_one(a);
            }
            let waited = self.players.get(&a).and_then(|p| p.detach_next.as_ref()).is_some_and(|(t, _)| now.saturating_sub(*t) > DETACH_NEXT_WAIT_MS);
            if waited {
                self.detach_due(now, a, false);
            }
            // A login held at the queue waits for `go` as long as it takes (a border player
            // holds one for minutes); the timeout counts from `go`, or from the start otherwise.
            let timed_out = self.players.get(&a).and_then(|p| p.next.as_ref()).is_some_and(|n| {
                let since = if n.hold && !n.go { (n.step != Step::Held).then_some(n.opened_ms) } else { Some(n.go_ms.unwrap_or(n.opened_ms)) };
                since.is_some_and(|t| now.saturating_sub(t) > LOGIN_TIMEOUT_MS)
            });
            if timed_out {
                self.fail(now, a, format!("the login on the new server took over {LOGIN_TIMEOUT_MS} ms"));
            }
            // Client datagrams that came in meanwhile go on now, not after every other
            // player's server traffic: in a burst from the servers a pass takes tens of ms.
            while let Ok(inb) = rx.try_recv() {
                self.on_client(inb);
            }
        }
        if self.sh.cfg.felt_first {
            more |= self.bulk_slice(now);
        }
        self.more = more;
    }

    /// Lever B: opens the client's own socket on the door's port, connected to him, and watches
    /// it with the server sockets' poller. If that fails he stays on the front socket.
    fn open_client(&mut self, a: SocketAddrV4) {
        if self.csocks.contains_key(&a) {
            return;
        }
        let Some(local) = self.sh.listen.local_addr().ok().and_then(v4) else { return };
        let key = self.next_key;
        self.next_key += 1;
        let opened = watch::shared_socket(local, Some(a)).and_then(|s| {
            s.set_nonblocking(true)?;
            Watched::new(s, &self.poller, key)
        });
        match opened {
            Ok(w) => {
                if let Some(sp) = self.pool.as_mut() {
                    match w.try_clone_sock() {
                        Ok(s) => {
                            let k = sp.next % sp.txs.len();
                            sp.next += 1;
                            sp.socks.insert(a, (Arc::new(s), k));
                        }
                        Err(e) => self.trace.ev("csock", a.port(), None, None, format!("no send thread for him, the loop sends: {e}")),
                    }
                }
                self.ckeys.insert(key, a);
                self.csocks.insert(a, w);
            }
            Err(e) => self.trace.ev("csock", a.port(), None, None, format!("his own socket could not be opened, the front socket serves him: {e}")),
        }
    }

    /// Lever B: reads every client socket the poller reports readable (every one, without
    /// readiness), and handles each datagram as the receive thread's would be.
    fn read_clients(&mut self, read_all: bool) {
        if self.csocks.is_empty() {
            return;
        }
        let addrs: Vec<SocketAddrV4> = if read_all { self.csocks.keys().copied().collect() } else { self.ready.iter().filter_map(|k| self.ckeys.get(k)).copied().collect() };
        for a in addrs {
            while let Some(w) = self.csocks.get(&a) {
                #[cfg(feature = "socket-time")]
                let got = w.recv_timed(&mut self.buf);
                #[cfg(not(feature = "socket-time"))]
                let got = w.recv(&mut self.buf).map(|n| (n, None::<Duration>));
                match got {
                    Ok((n, waited)) => {
                        #[cfg(not(feature = "socket-time"))]
                        let _ = waited; // always None without the measurement build
                        let inb = Inbound {
                            from: a,
                            data: self.buf[..n].to_vec(),
                            at: Instant::now(),
                            #[cfg(feature = "socket-time")]
                            waited,
                        };
                        self.on_client(inb);
                    }
                    Err(e) if e.kind() == ErrorKind::Interrupted => {}
                    Err(_) => break, // WouldBlock: read out; anything else: tried again next pass
                }
            }
        }
    }

    /// Lever C: hands each staged client's datagrams to his send thread, with the read stamps of
    /// every message they carry (his `down_at`, once his window holds none back; else they wait
    /// for a later flush, timed as held by the window, as `down_sent_one` times them).
    fn ship_staged(&mut self) {
        let Some(sp) = self.pool.as_mut() else { return };
        if sp.staged.is_empty() {
            return;
        }
        let staged = std::mem::take(&mut sp.staged);
        for (a, dgrams) in staged {
            let (stamps, windowed) = match (self.players.get_mut(&a), self.front.peer(&a)) {
                (Some(p), Some(peer)) if peer.session.queued() == 0 => {
                    let w = std::mem::take(&mut p.down_windowed);
                    (p.down_at.drain(..).collect(), w)
                }
                (Some(p), Some(_)) => {
                    if !p.down_at.is_empty() {
                        p.down_windowed = true;
                    }
                    (Vec::new(), false)
                }
                _ => (Vec::new(), false),
            };
            let Some(sp) = self.pool.as_mut() else { return };
            let Some((sock, k)) = sp.socks.get(&a) else { continue };
            sp.jobs += 1;
            sp.dgrams += dgrams.len() as u64;
            let _ = sp.txs[*k].send(Job { sock: Arc::clone(sock), dgrams, stamps, windowed });
        }
    }

    /// Lever C: the send threads' times, recorded as `down_sent_one` records the loop's.
    fn drain_done(&mut self) {
        let Some(sp) = self.pool.as_ref() else { return };
        let done: Vec<Done> = sp.done.try_iter().collect();
        for d in done {
            for (r, movement) in d.stamps {
                let x = d.sent.saturating_duration_since(r.at);
                if d.windowed {
                    self.lat_down_windowed.add(x);
                } else {
                    self.lat_down_msg.add(x);
                    if movement {
                        self.lat_down_move.add(x);
                    }
                    #[cfg(feature = "socket-time")]
                    {
                        self.st.full_msg.add(x + r.waited);
                        if movement {
                            self.st.full_move.add(x + r.waited);
                        }
                    }
                }
            }
        }
    }

    /// Lever A: sends held bulk for at most `bulk_slice` of send work, round the players from
    /// where the last slice stopped, at most `BULK_PER_PLAYER` messages each before his queue
    /// is flushed (one flush packs them into as few datagrams as the MTU allows). Returns
    /// whether bulk is left.
    fn bulk_slice(&mut self, now: u64) -> bool {
        let mut keys: Vec<SocketAddrV4> = self.players.iter().filter(|(_, p)| !p.bulk.is_empty()).map(|(a, _)| *a).collect();
        if keys.is_empty() {
            return false;
        }
        keys.sort_unstable();
        let start = Instant::now();
        let budget = self.sh.cfg.bulk_slice;
        let n = keys.len();
        let first = self.bulk_turn % n;
        for i in 0..n {
            if start.elapsed() >= budget {
                self.bulk_cut += 1;
                self.bulk_turn = first + i;
                return true;
            }
            let a = keys[(first + i) % n];
            let room = self.front.peer(&a).map(|q| q.session.max_datagram().saturating_sub(4)).unwrap_or(0);
            let Some(p) = self.players.get_mut(&a) else { continue };
            let take = p.bulk.len().min(BULK_PER_PLAYER);
            let mut batch: Vec<Held> = p.bulk.drain(..take).collect();
            if self.sh.cfg.pack_bulk && room > 0 {
                batch = pack_order(batch, room);
            }
            for h in batch {
                if self.front.send(a, h.r, h.ch, &h.m) {
                    self.bulk_sent += 1;
                    if let Some(t) = h.read_at {
                        p.down_at.push_back((t, false));
                    }
                }
            }
            let listen = &self.sh.listen;
            let csocks = &self.csocks;
            let pool = &mut self.pool;
            let sent_at = &mut self.sent_at;
            let dgrams = &mut self.bulk_dgrams;
            self.front.flush_peer(now, a, &mut |to, b| {
                send_or_stage(listen, csocks, pool, to, b);
                sent_at.insert(to, Instant::now());
                *dgrams += 1;
            });
            self.ship_staged();
            self.down_sent_one(a);
        }
        self.bulk_turn = first + n;
        self.players.values().any(|p| !p.bulk.is_empty())
    }

    /// Lever C's part of the latency line.
    fn pool_line(&self) -> String {
        match self.pool.as_ref() {
            Some(sp) => format!(" | lever C (send threads): {} threads, {} clients, {} flushes handed over, {} datagrams sent by them", sp.txs.len(), sp.socks.len(), sp.jobs, sp.dgrams),
            None => " | lever C (send threads): off".into(),
        }
    }

    /// The socket-time build's part of the latency line; empty in every other build.
    fn sock_time_line(&self) -> String {
        #[cfg(feature = "socket-time")]
        {
            self.st.line()
        }
        #[cfg(not(feature = "socket-time"))]
        {
            String::new()
        }
    }

    /// Down, per message: after a send pass to the clients, a client whose send queue is now
    /// empty has had every message queued for it sent, the last of them in this pass.
    fn down_sent(&mut self) {
        let keys: Vec<SocketAddrV4> = self.players.iter().filter(|(_, p)| !p.down_at.is_empty()).map(|(a, _)| *a).collect();
        for a in keys {
            self.down_sent_one(a);
        }
    }

    /// `down_sent` for one client, after a send to it (the pass's, or its own `flush_peer`).
    fn down_sent_one(&mut self, a: SocketAddrV4) {
        let Some(p) = self.players.get_mut(&a) else { return };
        if p.down_at.is_empty() {
            return;
        }
        let Some(peer) = self.front.peer(&a) else {
            p.down_at.clear();
            return;
        };
        if peer.session.queued() > 0 {
            // Some held back by the window: all of these are timed when the queue is empty.
            p.down_windowed = true;
            return;
        }
        let Some(&t) = self.sent_at.get(&a) else {
            return; // queued, but nothing sent yet: timed at the next send
        };
        for (r, movement) in p.down_at.drain(..) {
            let d = t.saturating_duration_since(r.at);
            if p.down_windowed {
                self.lat_down_windowed.add(d);
            } else {
                self.lat_down_msg.add(d);
                if movement {
                    self.lat_down_move.add(d);
                }
                #[cfg(feature = "socket-time")]
                {
                    self.st.full_msg.add(d + r.waited);
                    if movement {
                        self.st.full_move.add(d + r.waited);
                    }
                }
            }
        }
        p.down_windowed = false;
    }

    /// An event of the player's current server.
    fn relay_event(&mut self, now: u64, a: SocketAddrV4, e: UpEv) {
        if let UpEv::User(r, ch, m, _) = &e {
            if self.mirror_hold(a, *r, *ch, m) {
                return;
            }
            self.mirror_result(a, *r, *ch, m);
            self.mirror_chat(a, *r, *ch, m);
        }
        let Some(p) = self.players.get_mut(&a) else { return };
        match e {
            UpEv::Connected => {
                if let Some(u) = p.cur.as_mut() {
                    self.trace.ev("rak-up", a.port(), Some(u.backend), None, "");
                    for (r, ch, m) in p.waiting.drain(..) {
                        u.rak.send(r, ch, &m);
                        p.up_pkts += 1;
                        self.sh.backends[u.backend].pkts_up.fetch_add(1, Relaxed);
                    }
                }
            }
            UpEv::User(r, ch, m, read_at) => {
                if let Some((pzid::CONNECTED_PLAYER, body)) = pz::split(&m) {
                    if let Ok(Some(c)) = recv::connected_player(body) {
                        p.online_id.get_or_insert(c.online_id);
                        // The server's answer to his own PlayerConnect: he is in the world here.
                        if let Some(u) = p.cur.as_mut() {
                            if in_world(&self.sh, u) {
                                self.trace.ev("acks", a.port(), Some(u.backend), None, "held from here (in the world)");
                            }
                        }
                        if let Some(s) = p.slot {
                            if c.online_id as i32 != s as i32 * 4 {
                                self.trace.ev("slot", a.port(), p.cur.as_ref().map(|u| u.backend), None, format!("not honoured: slot {s} asked, online id {} given", c.online_id));
                            }
                        }
                    }
                }
                if self.sh.cfg.felt_first && is_bulk(r, ch, &m) {
                    // Lever A: bulk waits in the door for a bulk slice (`bulk_slice`).
                    p.bulk.push_back(Held { r, ch, m: m.clone(), read_at });
                    self.bulk_held += 1;
                    self.bulk_max_queue = self.bulk_max_queue.max(p.bulk.len());
                } else if self.front.send(a, r, ch, &m) {
                    if let Some(t) = read_at {
                        let movement = matches!(pz::split(&m), Some((pzid::PLAYER_UPDATE_RELIABLE | pzid::PLAYER_UPDATE_UNRELIABLE, _)));
                        p.down_at.push_back((t, movement));
                    }
                }
                // After a detach in the middle of a batch (`detach-next`), the old server's
                // last messages still go on, but the gap across the switch is measured from
                // the switch, not here.
                let gap = p.down(now, p.cur.is_some());
                self.trace.ev("down", a.port(), p.cur.as_ref().map(|u| u.backend), Some(&m), class(r, ch));
                if let Some(g) = gap {
                    self.trace.ev("gap", a.port(), p.cur.as_ref().map(|u| u.backend), None, format!("{g} ms"));
                }
                if let Some(u) = p.cur.as_ref() {
                    let c = &self.sh.backends[u.backend];
                    c.pkts_down.fetch_add(1, Relaxed);
                    c.bytes_down.fetch_add(m.len() as u64, Relaxed);
                }
                if p.detach_next.is_some() {
                    self.detach_due(now, a, true);
                }

            }
            UpEv::Closed(why) => {
                self.trace.ev("closed", a.port(), p.cur.as_ref().map(|u| u.backend), None, &why);
                if let Some(u) = p.cur.take() {
                    p.last = format!("its server {} closed the session ({why})", u.backend);
                    self.sh.backends[u.backend].live.fetch_sub(1, Relaxed);
                    self.sh.open_sockets.fetch_sub(1, Relaxed);
                }
                if p.next.is_none() {
                    // No switch under way: the client is told, as the server would have
                    // (DisconnectionNotification, resent until acknowledged).
                    let listen = &self.sh.listen;
                    let csocks = &self.csocks;
                    self.front.close(now, a, &mut |to, b| {
                        send_out(listen, csocks, to, b);
                    });
                    self.remove(a, "its server closed the session");
                }
            }
        }
    }

    /// The client's LoginQueueDone and LoadPlayerProfile (or stand-ins) to the new server: from
    /// here on it reads the player's row.
    fn queue_done_and_profile(t: &mut Tracer, p: &mut Player, out: &mut Vec<u8>) {
        match p.rec.queue_done.clone() {
            Some(d) => Self::send_next(t, p, &d),
            None => {
                send::login_queue_done(out, 100);
                Self::send_next(t, p, out);
            }
        }
        match p.rec.profile.clone() {
            Some(d) => Self::send_next(t, p, &d),
            None => {
                send::load_player_profile(out);
                Self::send_next(t, p, out);
            }
        }
    }

    fn send_next(t: &mut Tracer, p: &mut Player, m: &[u8]) {
        if let Some(n) = p.next.as_mut() {
            n.rak.send(Reliability::ReliableOrdered, 0, m);
            t.ev("login-send", p.client.port(), Some(n.backend), Some(m), "");
        }
    }

    fn fail(&mut self, now: u64, a: SocketAddrV4, why: String) {
        let Some(p) = self.players.get_mut(&a) else { return };
        let age = p.next.as_ref().map(|n| now.saturating_sub(n.opened_ms)).unwrap_or(0);
        self.trace.ev("fail", a.port(), p.next.as_ref().map(|n| n.backend), None, format!("{why} (that login {age} ms old)"));
        p.last = format!("switch failed: {why}");
        println!("KNOX FRONTDOOR | {}", p.line());
        if let Some(n) = p.next.take() {
            if self.gate.get(n.backend).copied().flatten() == Some(a) {
                self.gate[n.backend] = None;
            }
            self.close_up(now, a.port(), n);
        }
        self.fall_back(now, a, &why);
    }

    /// A border crossing that cannot reach the other server once the old one let go: log the
    /// player back in on the server it left, which saved the newest row (docs/BORDER.md).
    fn fall_back(&mut self, now: u64, a: SocketAddrV4, why: &str) {
        let Some(p) = self.players.get(&a) else { return };
        let Some(c) = p.crossing else { return };
        if p.cur.is_some() || p.next.is_some() || c.fallback {
            if c.fallback && p.cur.is_none() && p.next.is_none() {
                // Back on the old server failed too: the client is told, as a server would.
                self.trace.ev("border", a.port(), Some(c.from), None, format!("lost: the way back to {} failed too ({why})", c.from));
                let listen = &self.sh.listen;
                let csocks = &self.csocks;
                self.front.close(now, a, &mut |to, b| {
                    send_out(listen, csocks, to, b);
                });
                self.remove(a, "a border crossing and the way back both failed");
            }
            return;
        }
        match self.open(now, c.from, Step::Queue) {
            Ok(u) => {
                let p = self.players.get_mut(&a).expect("found");
                p.swallowed = 0;
                p.made_new = false;
                p.next = Some(u);
                p.refusals += 1;
                p.crossing = Some(Crossing { fallback: true, ..c });
                p.last = format!("back to backend {} after: {why}", c.from);
                self.trace.ev("border", a.port(), Some(c.from), None, format!("fallback {}: {why}", c.from));
            }
            Err(e) => {
                self.trace.ev("border", a.port(), Some(c.from), None, format!("lost: no session to {} ({e})", c.from));
                self.remove(a, "a border crossing failed and the way back could not open");
            }
        }
    }

    /// An event of the server the player is logging in on. Returns true once switched.
    fn login_event(&mut self, now: u64, a: SocketAddrV4, e: UpEv) -> bool {
        let Some(p) = self.players.get_mut(&a) else { return false };
        let (step, hold) = match p.next.as_ref() {
            Some(n) => (n.step, n.hold && !n.go),
            None => return false,
        };
        let m = match e {
            UpEv::Connected => {
                self.trace.ev("rak-up", a.port(), p.next.as_ref().map(|n| n.backend), None, "");
                match p.rec.login.clone() {
                    Some(l) => {
                        Self::send_next(&mut self.trace, p, &l);
                        send::login_queue_request(&mut self.out);
                        let q = std::mem::take(&mut self.out);
                        Self::send_next(&mut self.trace, p, &q);
                        self.out = q;
                    }
                    None => self.fail(now, a, "no Login recorded for this client".into()),
                }
                return false;
            }
            UpEv::Closed(why) => {
                self.fail(now, a, format!("the new server closed the session ({why})"));
                return false;
            }
            UpEv::User(_, _, m, _) => m,
        };
        p.swallowed += 1;
        self.trace.ev("held", a.port(), p.next.as_ref().map(|n| n.backend), Some(&m), format!("{step:?}"));
        let Some((t, body)) = pz::split(&m) else { return false };
        let mut out = std::mem::take(&mut self.out);
        let mut result: Result<Option<Step>, String> = Ok(None);
        // The server has taken the Login (its slot is fixed: LoginPacket.processServer ->
        // GameServer.receiveClientConnect -> getFreeSlot) once it answers the queue.
        let mut queue_passed = false;
        match (step, t) {
            (_, pzid::ACCESS_DENIED) => result = Err(format!("access denied: {}", recv::access_denied(body).unwrap_or("?"))),
            (_, pzid::KICKED) => result = Err("kicked".into()),
            (Step::Queue, pzid::LOGIN_QUEUE_REQUEST) => match recv::login_queue(body) {
                Ok(q) if q.kind == recv::QUEUE_CONNECTION_IMMEDIATE && hold => {
                    queue_passed = true;
                    result = Ok(Some(Step::Held));
                }
                Ok(q) if q.kind == recv::QUEUE_CONNECTION_IMMEDIATE => {
                    queue_passed = true;
                    Self::queue_done_and_profile(&mut self.trace, p, &mut out);
                    result = Ok(Some(Step::Profile));
                }
                Ok(_) => {}
                Err(e) => result = Err(format!("queue reply: {e:?}")),
            },
            (Step::Profile, pzid::LOAD_PLAYER_PROFILE) => match recv::load_player_profile(body) {
                Ok(pr) if pr.exists && !pr.dead => match p.rec.connect.clone() {
                    Some(c) => {
                        Self::send_next(&mut self.trace, p, &c);
                        result = Ok(Some(Step::Connected));
                    }
                    None => result = Err("no PlayerConnect recorded for this client".into()),
                },
                Ok(_) => match p.rec.create.clone() {
                    Some(c) => {
                        p.made_new = true;
                        Self::send_next(&mut self.trace, p, &c);
                        result = Ok(Some(Step::Create));
                    }
                    None => result = Err("no character on the new server, and none created by this client".into()),
                },
                Err(e) => result = Err(format!("profile reply: {e:?}")),
            },
            (Step::Create, pzid::CREATE_PLAYER) => {
                match p.rec.profile.clone() {
                    Some(d) => Self::send_next(&mut self.trace, p, &d),
                    None => {
                        send::load_player_profile(&mut out);
                        Self::send_next(&mut self.trace, p, &out);
                    }
                }
                result = Ok(Some(Step::Profile));
            }
            (Step::Connected, pzid::CONNECTED_PLAYER) => {
                if let Ok(Some(c)) = recv::connected_player(body) {
                    if p.online_id.is_some_and(|id| id != c.online_id) {
                        result = Err(format!("the new server gave online id {}, the client has {}", c.online_id, p.online_id.unwrap_or(-1)));
                    } else {
                        result = Ok(Some(Step::Relay));
                    }
                }
            }
            _ => {}
        }
        self.out = out;
        if queue_passed {
            if let Some(b) = self.players.get(&a).and_then(|p| p.next.as_ref()).map(|n| n.backend) {
                if self.gate.get(b).copied().flatten() == Some(a) {
                    self.gate[b] = None;
                }
            }
        }
        match result {
            Err(why) => {
                self.fail(now, a, why);
                false
            }
            Ok(Some(Step::Relay)) => {
                self.switch(now, a);
                true
            }
            Ok(Some(s)) => {
                if let Some(n) = self.players.get_mut(&a).and_then(|p| p.next.as_mut()) {
                    n.step = s;
                    if s == Step::Held {
                        n.held_ms = Some(now);
                    }
                    self.trace.ev("step", a.port(), Some(n.backend), None, format!("{s:?}"));
                }
                false
            }
            Ok(None) => false,
        }
    }

    fn switch(&mut self, now: u64, a: SocketAddrV4) {
        let Some(p) = self.players.get_mut(&a) else { return };
        let Some(mut n) = p.next.take() else { return };
        let took = now.saturating_sub(n.opened_ms);
        let parts = match (n.hold, n.held_ms, n.go_ms) {
            (true, Some(h), Some(g)) => format!(" (prepared: {} ms to the hold, held {} ms until go, {} ms from go to the switch)", h.saturating_sub(n.opened_ms), g.saturating_sub(h), now.saturating_sub(g)),
            (true, None, Some(g)) => format!(" (prepared: go came {} ms in, before the hold; {} ms from go to the switch)", g.saturating_sub(n.opened_ms), now.saturating_sub(g)),
            _ => String::new(),
        };
        let old = p.cur.take();
        n.step = Step::Relay;
        // The door ran the login on this session; from here it is the player's, in the world.
        if in_world(&self.sh, &mut n) {
            self.trace.ev("acks", a.port(), Some(n.backend), None, "held from here (the switch)");
        }
        let to = n.backend;
        let c = &self.sh.backends[to];
        c.live.fetch_add(1, Relaxed);
        c.clients.fetch_add(1, Relaxed);
        let kept = p.waiting.len();
        for (r, ch, m) in p.waiting.drain(..) {
            n.rak.send(r, ch, &m);
        }
        let border = p.crossing.take().map(|cr| {
            p.last_switch_ms = Some(now);
            if cr.fallback {
                format!("; border: back on {} (refusal {})", to, p.refusals)
            } else {
                p.border_switches += 1;
                format!("; border crossing {} ({} -> {}, {} ms from the cross)", p.border_switches, cr.from, cr.to, now.saturating_sub(cr.at_ms))
            }
        });
        // Each server gives zombies its own online ids (18:05Z: the same 17 zombies were
        // 3994-4010 on A and 6451-6467 on B), so the client would keep the old server's for up
        // to 5 s (IsoZombie drops a remote zombie after 5 s with no update) beside the new
        // server's. The client's whole zombie set cannot be read off the old server's messages
        // without parsing every ZombiePacket (variable length), so the client is told to drop
        // every id: ZombieDeleteOnClient is `i16 count, count x i16 id`, and the client skips an
        // id it does not hold (GameClient.IDToZombieMap.get, null check). Sent before any message
        // of the new server, in 8 messages of 4,096 ids (8 KB each).
        if self.sh.cfg.forget_zombies {
            const ZOMBIE_DELETE_ON_CLIENT: u16 = 50;
            const PER_MESSAGE: i32 = 4096;
            let mut m = Vec::with_capacity(3 + 2 + 2 * PER_MESSAGE as usize);
            let mut first = 0i32;
            while first <= i16::MAX as i32 {
                let last = (first + PER_MESSAGE - 1).min(i16::MAX as i32);
                pz::begin(&mut m, ZOMBIE_DELETE_ON_CLIENT);
                m.extend_from_slice(&((last - first + 1) as i16).to_be_bytes());
                for id in first..=last {
                    m.extend_from_slice(&(id as i16).to_be_bytes());
                }
                self.front.send(a, Reliability::ReliableOrdered, 0, &m);
                self.trace.ev("forget", a.port(), Some(to), Some(&m), format!("zombies {first}..={last}"));
                first = last + 1;
            }
        }
        p.cur = Some(n);
        p.switches += 1;
        let home_user = p.username.clone();
        p.switch_last_down_ms = p.last_down_ms;
        p.switch_gap_ms = None;
        let from = old.as_ref().map(|u| u.backend.to_string()).unwrap_or_else(|| "none (detached)".into());
        let character = if p.made_new { "it had no character, so it made a new one" } else { "the character was already there" };
        let border = border.unwrap_or_default();
        p.last = format!("switched {from} -> {to} at t={now} ms; the login there took {took} ms{parts}, {} of its packets kept back; {character}; {kept} client messages kept for it{border}", p.swallowed);
        self.trace.ev("switch", a.port(), Some(to), None, format!("{from} -> {to}; login {took} ms; {} held; {character}; kept {kept}{border}", p.swallowed));
        println!("KNOX FRONTDOOR | {}", p.line());
        if !home_user.is_empty() && self.homes.set(&home_user, to) {
            let _ = self.homes.flush();
        }
        if let Some(o) = old {
            self.close_up(now, a.port(), o);
        }
        self.sh.rerouted.fetch_add(1, Relaxed);
    }

    /// Closes the player's server session (that server saves the player); the answer to
    /// `detach` or `detach-next`.
    fn detach_now(&mut self, now: u64, a: SocketAddrV4, how: &str) -> String {
        let Some(p) = self.players.get_mut(&a) else { return "error no player".into() };
        let Some(u) = p.cur.take() else { return "error already detached".into() };
        let who = p.username.clone();
        p.last = format!("detached from {} at t={now} ms{how}", u.backend);
        p.switch_last_down_ms = p.last_down_ms;
        let b = u.backend;
        self.trace.ev("cmd", a.port(), Some(b), None, "detach");
        self.close_up(now, a.port(), u);
        format!("ok {who} detached from backend {b}{how}")
    }

    /// `detach-next`: after the server's next message to the client, or after waiting too long.
    fn detach_due(&mut self, now: u64, a: SocketAddrV4, after_message: bool) {
        let Some(p) = self.players.get_mut(&a) else { return };
        let Some((asked, reply)) = p.detach_next.take() else { return };
        let how = if after_message {
            format!(" right after its message to the client, {} ms after asking", now.saturating_sub(asked))
        } else {
            format!(" after {} ms with no message to the client", now.saturating_sub(asked))
        };
        let msg = self.detach_now(now, a, &how);
        let _ = reply.send(msg);
    }

    fn find(&self, who: &str) -> Option<SocketAddrV4> {
        self.players.values().find(|p| p.matches(who)).map(|p| p.client)
    }

    fn command(&mut self, c: Cmd) {
        let now = self.sh.now_ms();
        match c {
            Cmd::Players(reply) => {
                let mut lines: Vec<String> = self.players.values().map(Player::line).collect();
                lines.sort();
                if lines.is_empty() {
                    lines.push("no players".into());
                }
                let _ = reply.send(lines.join("\n"));
            }
            Cmd::Latency { reset, reply } => {
                self.drain_done();
                let line = format!(
                    "ok door delay | up (client datagram read to sent on) {} | down, upper bound per pass {} | down, each server message read to sent on to the client {} | down, the same for other players' movement (PlayerUpdate 13/14) {} | down, the same for messages held back by RakNet's send window (upper bound) {} | down, time a server datagram can have waited in the door's socket before the read (upper bound) {} | up, datagrams with a game message {} | work per pass {} | trace file writes {} | mirror (open 7): {} updates copied to the other server's clients, {} descriptions sent, {} held back, {} left-the-cluster sent, {} asked for again by their client, {} States and {} results (Equip, SyncClothing, SyncVisuals) and {} chat messages copied | lever A (felt first): bulk messages held {}, sent {} in {} datagrams, largest one player's bulk queue {}, slices cut by the budget {}{}{}",
                    self.lat_up.line(),
                    self.lat_down.line(),
                    self.lat_down_msg.line(),
                    self.lat_down_move.line(),
                    self.lat_down_windowed.line(),
                    self.lat_down_wait.line(),
                    self.lat_up_msg.line(),
                    self.lat_pass.line(),
                    self.trace.writes_line(reset),
                    self.mirror_updates,
                    self.mirror_descs,
                    self.mirror_held,
                    self.mirror_gone,
                    self.mirror_asked,
                    self.mirror_states,
                    self.mirror_results,
                    self.mirror_chats,
                    self.bulk_held,
                    self.bulk_sent,
                    self.bulk_dgrams,
                    self.bulk_max_queue,
                    self.bulk_cut,
                    self.pool_line(),
                    self.sock_time_line()
                );
                if reset {
                    self.lat_up = Hist::new();
                    self.lat_down = Hist::new();
                    self.lat_down_msg = Hist::new();
                    self.lat_down_move = Hist::new();
                    self.lat_down_windowed = Hist::new();
                    self.lat_down_wait = Hist::new();
                    self.lat_up_msg = Hist::new();
                    self.lat_pass = Hist::new();
                    self.slow_logged = 0;
                    #[cfg(feature = "socket-time")]
                    {
                        self.st = SockTime::new();
                    }
                    (self.mirror_updates, self.mirror_descs, self.mirror_held, self.mirror_gone, self.mirror_asked) = (0, 0, 0, 0, 0);
                    (self.mirror_states, self.mirror_results, self.mirror_chats) = (0, 0, 0);
                    (self.bulk_held, self.bulk_sent, self.bulk_dgrams, self.bulk_max_queue, self.bulk_cut) = (0, 0, 0, 0, 0);
                    if let Some(sp) = self.pool.as_mut() {
                        (sp.jobs, sp.dgrams) = (0, 0);
                    }
                }
                let _ = reply.send(line);
            }
            Cmd::ResetGaps(reply) => {
                for p in self.players.values_mut() {
                    p.max_gap_ms = 0;
                    p.max_gap_at_ms = now;
                    p.last_down_ms = p.last_down_ms.map(|_| now);
                }
                self.trace.ev("cmd", 0, None, None, "reset-gaps");
                let _ = reply.send(format!("ok gaps reset at t={now} ms for {} player(s)", self.players.len()));
            }
            Cmd::Border { on, reply } => {
                let msg = if self.sh.cfg.border.is_none() {
                    "error no border (start the door with --border)".to_string()
                } else {
                    self.border_on = on;
                    self.trace.ev("cmd", 0, None, None, if on { "border on" } else { "border off" });
                    format!("ok border {} for {} player(s)", if on { "on" } else { "off" }, self.players.len())
                };
                let _ = reply.send(msg);
            }
            Cmd::Abort { who, reply } => {
                let msg = match self.find(&who) {
                    None => format!("error no player {who}"),
                    Some(a) => self.abort(now, a),
                };
                let _ = reply.send(msg);
            }
            Cmd::Detach { who, on_next, reply } => match self.find(&who) {
                None => {
                    let _ = reply.send(format!("error no player {who}"));
                }
                Some(a) => {
                    let p = self.players.get_mut(&a).expect("found");
                    if p.cur.is_none() {
                        let _ = reply.send("error already detached".into());
                    } else if on_next {
                        self.trace.ev("cmd", a.port(), p.cur.as_ref().map(|u| u.backend), None, "detach-next");
                        p.detach_next = Some((now, reply));
                    } else {
                        let msg = self.detach_now(now, a, "");
                        let _ = reply.send(msg);
                    }
                }
            },
            Cmd::Go { who, reply } => {
                let msg = match self.find(&who) {
                    None => format!("error no player {who}"),
                    Some(a) => {
                        let p = self.players.get_mut(&a).expect("found");
                        match p.next.as_ref().map(|n| (n.step, n.backend)) {
                            None => "error no login under way (prepare first)".into(),
                            Some((Step::Held, b)) => {
                                self.trace.ev("cmd", a.port(), Some(b), None, "go");
                                if let Some(n) = p.next.as_mut() {
                                    n.go = true;
                                    n.go_ms = Some(now);
                                    n.step = Step::Profile;
                                }
                                let mut out = std::mem::take(&mut self.out);
                                Self::queue_done_and_profile(&mut self.trace, p, &mut out);
                                self.out = out;
                                self.trace.ev("step", a.port(), Some(b), None, "Profile");
                                p.last = format!("released on backend {b} at t={now} ms");
                                format!("ok {who} released on backend {b}")
                            }
                            Some((_, b)) => {
                                self.trace.ev("cmd", a.port(), Some(b), None, "go");
                                if let Some(n) = p.next.as_mut() {
                                    n.go = true;
                                    n.go_ms = Some(now);
                                }
                                format!("ok {who} goes on as soon as backend {b} answers the login queue")
                            }
                        }
                    }
                };
                let _ = reply.send(msg);
            }
            Cmd::Switch { who, to, hold, reply } => {
                let msg = if to >= self.sh.backends.len() {
                    format!("error no backend {to}")
                } else {
                    match self.find(&who) {
                        None => format!("error no player {who}"),
                        Some(a) => {
                            let busy = self.players.get(&a).is_some_and(|p| p.next.is_some());
                            let same = self.players.get(&a).and_then(|p| p.cur.as_ref()).is_some_and(|u| u.backend == to);
                            if busy {
                                "error a switch is already under way".into()
                            } else if same {
                                format!("error {who} is already on backend {to}")
                            } else {
                                let what = if hold { "prepare" } else { "switch" };
                                self.trace.ev("cmd", a.port(), Some(to), None, what);
                                match self.open(now, to, Step::Queue) {
                                    Err(e) => format!("error {e}"),
                                    Ok(mut u) => {
                                        u.hold = hold;
                                        let p = self.players.get_mut(&a).expect("found");
                                        p.swallowed = 0;
                                        p.made_new = false;
                                        p.next = Some(u);
                                        if hold {
                                            p.last = format!("logging in on backend {to} since t={now} ms, held before the profile until go");
                                            format!("ok {who} logging in on backend {to}, held before the profile until go")
                                        } else {
                                            p.last = format!("logging in on backend {to} since t={now} ms");
                                            format!("ok {who} logging in on backend {to}")
                                        }
                                    }
                                }
                            }
                        }
                    }
                };
                let _ = reply.send(msg);
            }
            Cmd::Where { who, reply } => {
                let msg = match self.homes.get(&who) {
                    Some(b) => format!("ok {who} backend {b}"),
                    None => format!("ok {who} unknown"),
                };
                let _ = reply.send(msg);
            }
            Cmd::SetBackend { who, to, reply } => {
                let msg = if to >= self.sh.backends.len() {
                    format!("error no backend {to}")
                } else {
                    self.homes.set(&who, to);
                    let _ = self.homes.flush();
                    format!("ok {who} pinned to backend {to}")
                };
                let _ = reply.send(msg);
            }
            Cmd::BorderStatus(reply) => {
                let msg = match self.region_map.as_ref() {
                    Some(rm) => match rm.vertical_split_x() {
                        Some(x) => format!(
                            "ok split_x={x:.1} on={} rebalance={} shifts={} regions={}",
                            self.border_on,
                            self.balancer.enabled,
                            self.balancer.shifts,
                            rm.rects.len()
                        ),
                        None => format!(
                            "ok grid on={} rebalance={} shifts={} regions={}",
                            self.border_on,
                            self.balancer.enabled,
                            self.balancer.shifts,
                            rm.rects.len()
                        ),
                    },
                    None => "ok no border configured".into(),
                };
                let _ = reply.send(msg);
            }
            Cmd::SetBorder { x, reply } => {
                let msg = match self.region_map.as_mut() {
                    Some(rm) => {
                        if rm.set_vertical_split_x(x) {
                            self.trace.ev("border", 0, None, None, format!("manual border move -> x={x:.1}"));
                            format!("ok split_x={x:.1}")
                        } else {
                            "error set-border requires a 2-region vertical split".into()
                        }
                    }
                    None => "error no border configured".into(),
                };
                let _ = reply.send(msg);
            }
        }
    }

    /// A crossing the helper gave up on (or that ran past `CROSSING_TIMEOUT_MS`).
    fn abort(&mut self, now: u64, a: SocketAddrV4) -> String {
        let Some(p) = self.players.get_mut(&a) else { return "error no player".into() };
        let Some(c) = p.crossing else { return "error no crossing under way".into() };
        if c.fallback {
            return "ok already going back".into();
        }
        if p.cur.is_some() {
            // Not detached yet: the player simply stays (and a detach-next still waiting is off).
            p.crossing = None;
            if let Some((_, r)) = p.detach_next.take() {
                let _ = r.send("error the crossing was aborted".into());
            }
            if self.gate.get(c.from).copied().flatten() == Some(a) {
                self.gate[c.from] = None;
            }
            self.trace.ev("border", a.port(), Some(c.from), None, "abort before the detach: stays");
            return format!("ok stays on backend {}", c.from);
        }
        if let Some(n) = p.next.take() {
            self.close_up(now, a.port(), n);
        }
        self.fall_back(now, a, "the hand-off was aborted");
        format!("ok back to backend {}", c.from)
    }

    /// The border (docs/BORDER.md): held logins, cancels and crossings, from each player's last
    /// position. Supports both legacy 2-backend vertical split (`--border X`) and arbitrary 2D
    /// multi-region layouts (`--region-grid` / `--region`).
    fn border_tick(&mut self, now: u64) {
        let Some(b) = self.sh.cfg.border.clone() else { return };
        if self.balancer.enabled {
            let pxs: Vec<f32> = self.players.values().filter_map(|p| p.pos.map(|(x, _)| x)).collect();
            if let Some(rm) = self.region_map.as_mut()
                && let Some((old_x, new_x)) = self.balancer.maybe_rebalance(now, rm, &pxs)
            {
                self.trace.ev("border", 0, None, None, format!("auto-rebalance border {old_x:.1} -> {new_x:.1}"));
            }
        }
        let Some(rm) = self.region_map.as_ref() else { return };
        let mut want: Vec<(i16, SocketAddrV4, usize, f32)> = Vec::new();
        let mut cancel: Vec<SocketAddrV4> = Vec::new();
        let mut cross: Vec<(SocketAddrV4, usize, usize, f32, f32)> = Vec::new();
        let mut stale: Vec<SocketAddrV4> = Vec::new();
        // Crossings from each server whose save is not written yet (sent, no `go`).
        let mut saving = vec![0usize; self.sh.backends.len()];
        for p in self.players.values() {
            if let Some(c) = p.crossing {
                if !c.fallback && !p.next.as_ref().is_some_and(|n| n.go) {
                    if let Some(s) = saving.get_mut(c.from) {
                        *s += 1;
                    }
                }
                if !c.fallback && now.saturating_sub(c.at_ms) > CROSSING_TIMEOUT_MS {
                    stale.push(p.client);
                }
                continue;
            }
            let (Some(cur), Some(id), Some((x, y))) = (p.cur.as_ref().map(|u| u.backend), p.online_id, p.pos) else { continue };
            let Some((other, past)) = rm.border_target(cur, x, y) else { continue };
            if other >= self.sh.backends.len() {
                continue;
            }
            // If a held login is open on a *different* neighbor (e.g. player rounded a 2x2 corner),
            // cancel that stale hold so we can prepare the actual neighbor ahead.
            if p.next.as_ref().is_some_and(|n| n.backend != other && n.hold && !n.go) {
                cancel.push(p.client);
                continue;
            }
            let held = p.next.as_ref().is_some_and(|n| n.backend == other && n.hold && !n.go);
            if b.keep_both {
                if p.next.is_none() {
                    want.push((id, p.client, other, past));
                }
            } else {
                if p.next.is_none() && past > -b.prepare {
                    want.push((id, p.client, other, past));
                }
                if held && past < -b.cancel {
                    cancel.push(p.client);
                }
            }
            let dwell = p.last_switch_ms.is_none_or(|t| now.saturating_sub(t) >= b.dwell_ms);
            let vehicle_ok = !(b.defer_vehicle && p.in_vehicle);
            if vehicle_ok && past > b.hyst && dwell && held && p.next.as_ref().is_some_and(|n| n.step == Step::Held) {
                cross.push((p.client, cur, other, x, past));
            }
        }
        for a in stale {
            let msg = self.abort(now, a);
            self.trace.ev("border", a.port(), None, None, format!("crossing timed out after {CROSSING_TIMEOUT_MS} ms: {msg}"));
        }
        for a in cancel {
            if let Some(n) = self.players.get_mut(&a).and_then(|p| p.next.take()) {
                self.trace.ev("border", a.port(), Some(n.backend), None, "cancel");
                self.close_up(now, a.port(), n);
            }
        }
        // Held logins: with keep_both, lowest online id first and one at a time per server;
        // otherwise deepest past the line first, at most `holds_at_once` opening per server.
        let mut opening = vec![0usize; self.sh.backends.len()];
        if b.keep_both {
            want.sort_by_key(|w| w.0);
        } else {
            want.sort_by(|l, r| r.3.total_cmp(&l.3));
            for p in self.players.values() {
                if let Some(n) = p.next.as_ref().filter(|n| n.hold && !n.go && n.step != Step::Held && now.saturating_sub(n.opened_ms) < OPENING_BLOCKS_MS) {
                    if let Some(o) = opening.get_mut(n.backend) {
                        *o += 1;
                    }
                }
            }
        }
        for (_, a, to, _) in want {
            if b.keep_both && self.gate[to].is_some_and(|g| g != a) {
                continue;
            }
            if !b.keep_both {
                if opening.get(to).is_some_and(|&o| o >= b.holds_at_once) {
                    continue;
                }
                if let Some(o) = opening.get_mut(to) {
                    *o += 1;
                }
            }
            match self.open(now, to, Step::Queue) {
                Ok(mut u) => {
                    u.hold = true;
                    if b.keep_both {
                        self.gate[to] = Some(a);
                    }
                    let p = self.players.get_mut(&a).expect("listed");
                    p.swallowed = 0;
                    p.made_new = false;
                    p.next = Some(u);
                    let pos = p.pos.map(|(x, y)| format!("{x:.1},{y:.1}")).unwrap_or_default();
                    self.trace.ev("border", a.port(), Some(to), None, format!("hold {to} at {pos}"));
                }
                Err(e) => self.trace.ev("border", a.port(), Some(to), None, format!("hold {to} failed: {e}")),
            }
        }
        // Deepest past the line first: they have waited longest on the wrong side.
        cross.sort_by(|l, r| r.4.total_cmp(&l.4));
        let mut waiting: HashSet<SocketAddrV4> = HashSet::new();
        for (a, from, to, x, _) in cross {
            if b.keep_both {
                if self.gate[from].is_some_and(|g| g != a) {
                    continue;
                }
                self.gate[from] = Some(a);
            } else if saving.get(from).is_some_and(|&s| s >= b.at_once) || opening.get(to).is_some_and(|&o| o > 0) {
                if let Some(p) = self.players.get_mut(&a) {
                    p.cross_waiting_ms.get_or_insert(now);
                }
                waiting.insert(a);
                continue;
            }
            let Some(p) = self.players.get_mut(&a) else { continue };
            let msg = format!("cross {} {from} {to}", p.username);
            let sent = self.helper.as_ref().is_some_and(|h| h.send_to(msg.as_bytes(), b.helper).is_ok());
            if sent {
                p.crossing = Some(Crossing { from, to, at_ms: now, fallback: false });
                p.last = format!("crossing {from} -> {to} since t={now} ms at x={x:.1}");
                let waited = p.cross_waiting_ms.take().map(|t| format!(" (waited {} ms for server {from}'s earlier crossings or server {to}'s opening logins)", now.saturating_sub(t))).unwrap_or_default();
                if let Some(s) = saving.get_mut(from) {
                    *s += 1;
                }
                self.trace.ev("border", a.port(), Some(to), None, format!("cross {from}->{to} x={x:.2}{waited}"));
            } else {
                if self.gate[from] == Some(a) {
                    self.gate[from] = None;
                }
                self.trace.ev("border", a.port(), Some(to), None, "cross not sent: no helper socket");
            }
        }
        // A player who stopped waiting (went back, or crossed) starts afresh next time.
        for p in self.players.values_mut() {
            if !waiting.contains(&p.client) {
                p.cross_waiting_ms = None;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A PlayerUpdate as the load client and the game's client write it: index 0, then x, y.
    fn client_update() -> Vec<u8> {
        let mut m = vec![knox_loadclient::raknet::id::USER_PACKET];
        m.extend_from_slice(&pzid::PLAYER_UPDATE_RELIABLE.to_be_bytes());
        m.extend_from_slice(&0i16.to_be_bytes());
        m.push(1);
        m.extend_from_slice(&7408.5f32.to_be_bytes());
        m.extend_from_slice(&6021.5f32.to_be_bytes());
        m.extend_from_slice(&0f32.to_be_bytes());
        m
    }

    fn msg(id: u16) -> Vec<u8> {
        let mut m = vec![knox_loadclient::raknet::id::USER_PACKET];
        m.extend_from_slice(&id.to_be_bytes());
        m.extend_from_slice(&[0, 0, 0, 0]);
        m
    }

    #[test]
    fn a_result_is_copied_from_one_client_s_stream_repeats_and_all() {
        let mut seen = HashMap::new();
        let (r1, r2) = ("127.0.0.1:1".parse().unwrap(), "127.0.0.1:2".parse().unwrap());
        let k = (8i16, pzid::EQUIP, 42u64);
        // The server's Equip to two clients, twice, 10 ms apart: copied twice, not four times.
        let got: Vec<bool> = [(r1, 0), (r2, 1), (r1, 10), (r2, 11)].iter().map(|&(c, t)| result_to_copy(&mut seen, k, c, t)).collect();
        assert_eq!(got, [true, false, true, false]);
        // Past the window another client may carry it.
        assert!(result_to_copy(&mut seen, k, r2, 10 + RESULT_DEDUP_MS));
        // Another message is its own.
        assert!(result_to_copy(&mut seen, (8, pzid::EQUIP, 43), r1, 2000));
    }

    fn held(r: Reliability, ch: u8, len: usize, tag: u8) -> Held {
        let mut m = vec![tag; len];
        m[0] = knox_loadclient::raknet::id::USER_PACKET;
        Held { r, ch, m, read_at: None }
    }

    /// Datagrams RakNet fills from a send order: next fit, as `poll_transmit` packs.
    fn next_fit(order: &[Held], room: usize) -> usize {
        let (mut n, mut left, mut frames) = (0, 0usize, 0usize);
        for h in order {
            let l = frame_len(h);
            if n == 0 || l > left || frames == FRAMES_PER_DATAGRAM {
                n += 1;
                left = room;
                frames = 0;
            }
            left = left.saturating_sub(l);
            frames += 1;
        }
        n
    }

    #[test]
    fn packing_fills_datagrams_and_keeps_the_ordered_channel_in_order() {
        use Reliability::*;
        let room = 1464 - 4;
        // As a burst comes: map chunks (1030), object data on its ordered channel (300), small
        // unordered ones (90).
        let mut batch = Vec::new();
        for i in 0..6u8 {
            batch.push(held(Reliable, 0, 1030, 100 + i));
            batch.push(held(ReliableOrdered, 1, 300, i));
            batch.push(held(ReliableOrdered, 1, 300, 10 + i));
            batch.push(held(Reliable, 0, 90, 200 + i));
        }
        let before = next_fit(&batch, room);
        let n = batch.len();
        let out = pack_order(batch, room);
        assert_eq!(out.len(), n, "every message once");
        let ordered: Vec<u8> = out.iter().filter(|h| h.ch == 1).map(|h| h.m[1]).collect();
        assert_eq!(ordered, [0, 10, 1, 11, 2, 12, 3, 13, 4, 14, 5, 15], "channel 1 in its order");
        let after = next_fit(&out, room);
        assert!(after < before, "packed {after} datagrams, in arrival order {before}");
        // Only unordered: largest first, filled with the small.
        let out = pack_order(vec![held(Reliable, 0, 90, 1), held(Reliable, 0, 1030, 2), held(Reliable, 0, 1030, 3), held(Reliable, 0, 90, 4)], room);
        assert_eq!(next_fit(&out, room), 2);
        // Larger than a datagram: still sent.
        assert_eq!(pack_order(vec![held(Reliable, 0, 3000, 1)], room).len(), 1);
    }

    #[test]
    fn a_chat_message_is_read_and_moved_to_the_other_server_s_chat_id() {
        // ChatMessageToPlayer: int chat id 2, UTF author "Walk1", UTF text "hi".
        let mut m = vec![knox_loadclient::raknet::id::USER_PACKET];
        m.extend_from_slice(&CHAT_MESSAGE_TO_PLAYER.to_be_bytes());
        m.extend_from_slice(&2i32.to_be_bytes());
        for s in ["Walk1", "hi"] {
            m.extend_from_slice(&(s.len() as i16).to_be_bytes());
            m.extend_from_slice(s.as_bytes());
        }
        let (_, body) = pz::split(&m).expect("a user packet");
        assert_eq!(chat_id_author(body), Some((2, "Walk1")));
        let c = chat_with_id(&m, 7);
        let (_, cb) = pz::split(&c).expect("a user packet");
        assert_eq!(chat_id_author(cb), Some((7, "Walk1")));
        assert_eq!((c.len(), &c[..3], &c[7..]), (m.len(), &m[..3], &m[7..]), "only the id changes");
        assert_eq!(chat_id_author(&body[..5]), None, "cut short: not read");
    }

    /// Lever A's rule, from the classes the trace shows (docs/FRONTDOOR.md, the design note).
    #[test]
    fn a_copied_state_names_its_player_at_12_and_changes_nothing_else() {
        let mut m = msg(pzid::STATE);
        m.truncate(3);
        m.extend_from_slice(&[0u8; 12]); // x, y, z
        m.extend_from_slice(&0i16.to_be_bytes());
        m.extend_from_slice(&[9, 9, 9]);
        let c = named_as(&m, STATE_ID_AT, 24);
        assert_eq!(id_at(&c, STATE_ID_AT), Some(24));
        assert_eq!((c.len(), &c[..15], &c[17..]), (m.len(), &m[..15], &m[17..]), "only the id changes");
        assert_eq!(named_as(&m[..10], STATE_ID_AT, 24), m[..10].to_vec(), "too short: as it is");
    }

    #[test]
    fn bulk_is_the_map_and_object_data_and_only_where_order_allows() {
        use Reliability::*;
        // Bulk: Reliable (unordered) map and object data; all of ordered channel 1.
        for id in [40, 43, 215, 222] {
            assert!(is_bulk(Reliable, 0, &msg(id)), "id {id}, Reliable");
        }
        assert!(is_bulk(ReliableOrdered, 1, &msg(199)), "ObjectModData on its channel");
        assert!(is_bulk(ReliableOrdered, 1, &msg(129)), "AddItemToMap shares channel 1: held with it, in order");
        // Felt: movement, zombies, vehicles, player state, time; and anything on another
        // ordered channel, even a bulk id (SyncRadioData 297 shares channel 0 with Equip).
        assert!(!is_bulk(ReliableOrdered, 5, &msg(13)), "movement");
        assert!(!is_bulk(Unreliable, 0, &msg(48)), "zombie sync");
        assert!(!is_bulk(ReliableOrdered, 0, &msg(70)), "vehicles");
        assert!(!is_bulk(ReliableOrdered, 0, &msg(19)), "Equip");
        assert!(!is_bulk(ReliableOrdered, 0, &msg(297)), "SyncRadioData, on channel 0");
        assert!(!is_bulk(ReliableOrdered, 0, &msg(40)), "a bulk id on an ordered channel other than 1");
        assert!(!is_bulk(Reliable, 0, &msg(100)), "TimeSync");
        assert!(!is_bulk(ReliableOrdered, 14, &msg(169)), "PlayerHealth");
        assert!(!is_bulk(Reliable, 0, &[1, 2]), "not a game message");
    }

    #[test]
    fn a_copied_update_names_the_player_by_his_online_id() {
        let m = client_update();
        let c = as_relayed(&m, 12);
        let (t, body) = pz::split(&c).unwrap();
        assert_eq!(t, pzid::PLAYER_UPDATE_RELIABLE);
        let (id, x, y, _) = recv::player_update(body).unwrap();
        assert_eq!((id, x, y), (12, 7408.5, 6021.5));
        assert_eq!(c[5..], m[5..], "only the id changes");
        assert_eq!(named(&c), 12);
        assert_eq!(named(&m), 0);
        assert_eq!(c.len(), m.len());
    }

    #[test]
    fn a_short_message_is_copied_as_is() {
        let m = vec![knox_loadclient::raknet::id::USER_PACKET, 0, 13, 0];
        assert_eq!(as_relayed(&m, 12), m);
    }
}
