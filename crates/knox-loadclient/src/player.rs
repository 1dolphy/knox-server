//! One fake player: RakNet connection, the 42.22.2 login sequence, then a scripted walk with
//! position updates, chunk requests around the player and (optionally) authority over the
//! zombies the server hands it.
//!
//! Login order (notes/server-login.md 3.4): Login + LoginQueueRequest -> (queue: immediate)
//! LoginQueueDone + LoadPlayerProfile -> [CreatePlayer -> LoadPlayerProfile] -> PlayerConnect
//! -> ConnectedPlayer (reply form) -> in the world.

use crate::pz::{self, id as pid, recv, send};
use crate::raknet::client::{Event, RakClient};
use crate::raknet::Reliability;
use crate::runner::Agent;
use std::collections::HashMap;
use std::io::Write;
use std::net::{SocketAddr, SocketAddrV4};

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Path {
    /// Stand still (still sends updates).
    Still,
    /// Circle of this radius (tiles) through the spawn point.
    Circle { radius: f32 },
    /// Back and forth along a line of this length (tiles) starting at the spawn point.
    Line { length: f32 },
    /// Walk straight to this tile at the player's speed, then stand there (a "user" cannot
    /// teleport; the server's NoClip anticheat is off by default: notes/server-login.md 4).
    Goto { x: f32, y: f32 },
}

/// RakVoice (knox-voip's NOTE-voip-wire.md sections 2 and 3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Voice {
    /// As the game's load tester: no voice channel, SyncRadioData with range 0 every 10 s.
    #[default]
    Off,
    /// Opens a voice channel once in the world, sends its table every 3.01 s with range 100,
    /// counts the voice packets it receives by talker and logs every table relayed to it.
    Listen,
    /// A listener that also talks once its channel is open: two voice packets every 20 ms.
    Talk,
}

/// SyncRadioData period of a real client (`GameClient.updateChannelsRoamingLimit`, 3,010 ms).
pub const RADIO_PERIOD_MS: u64 = 3010;
/// A real client's self entry range (`RakVoice.GetMaxDistance()`, the server's VoiceMaxDistance).
pub const VOICE_RANGE: i32 = 100;
/// Bytes after the 7-byte header of each voice packet a fake talker sends. About what Opus
/// gives at 48 kbit/s for 10 ms; the bytes are NOT a valid Opus frame beyond the TOC byte
/// (the server never decodes them; a real client listening would).
pub const TALK_PAYLOAD: usize = 60;
/// Opus TOC: config 8 (SILK wideband, 10 ms), mono, one frame.
pub const TALK_TOC: u8 = 0x40;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ZombieMode {
    /// Ignore zombie ownership (owned zombies freeze on the server).
    Off,
    /// Like the game's load tester: send every owned, known zombie back every 100 ms
    /// (idle where the server last put it).
    Echo,
}

#[derive(Debug, Clone)]
pub struct PlayerConfig {
    /// 1-based client number, used in log lines and names.
    pub index: u32,
    pub username: String,
    pub password: String,
    pub version: String,
    /// Where the layout asked this player to be; used only if the role may teleport.
    pub requested_spawn: Option<(f32, f32)>,
    pub path: Path,
    /// Tiles per second (the server's Speed anticheat kicks above 20).
    pub speed: f32,
    /// PlayerUpdate period, ms (the server strikes a player silent for 30 s).
    pub update_ms: u64,
    pub zombies: ZombieMode,
    /// Chunk grid width requested in PlayerConnect and loaded around the player (13).
    pub chunk_grid: i32,
    /// Phase of the walk, radians (spreads players along their circles).
    pub phase: f32,
    /// A witness hashes every chunk it receives as received (crate::witness) and, if the
    /// schedule says so, downloads its whole area again from time to time.
    pub witness: Option<crate::witness::Schedule>,
    pub voice: Voice,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Connecting = 0,
    LoggingIn = 1,
    Queued = 2,
    LoadingProfile = 3,
    Creating = 4,
    Joining = 5,
    InWorld = 6,
    Closed = 7,
}

/// The prediction horizon written into every PlayerUpdate (its distance byte): the game's load
/// tester's `config.player.predict`, 1000 ms. Independent of how often updates go out (the load
/// tester sends one every ~600 ms with this horizon: real-server capture 1).
pub const PREDICT_MS: u64 = 1000;

/// A login that has not reached the world this long after the RakNet connection gives up and
/// reports the phase it was stuck in. Waiting in the server's login queue does not count: a
/// queued player waits for its turn (the log says its place).
pub const LOGIN_TIMEOUT_MS: u64 = 120_000;
/// `--queue-done-after-load`: LoginQueueDone this long in the world if no chunk area completes.
pub const QUEUE_DONE_FALLBACK_MS: u64 = 30_000;

/// How often a player with a log writes its STAT line.
pub const STAT_MS: u64 = 5_000;
/// What a timed action does (`Brain::item_tick`), and so what follows its Done.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ActKind {
    /// ISEquipWeaponAction: then Equip with the item.
    Equip,
    /// ISUnequipAction of the held item: then Equip with nothing.
    Unequip,
    /// ISUnequipAction of a worn item: then Equip with the hands as they are.
    Undress,
    /// ISWearClothing: no Equip after.
    Dress,
}

/// An item action with no Done from the server this long after it was sent is given up (the
/// sitting's took about 1,030 ms from Request to Done).
pub const ACTION_TIMEOUT_MS: u64 = 5_000;
/// The outbox code for ReliableOrdered on ordering channel 1 (codes 0 to 3 are the
/// reliabilities on channel 0).
const OUT_RELIABLE_ORDERED_CH1: u8 = 4;

pub const PHASE_NAMES: [&str; 8] = ["connecting", "login", "queued", "profile", "creating", "joining", "in_world", "closed"];

/// Players in each phase, process-wide (for progress lines while the run goes on).
pub static PHASES: [std::sync::atomic::AtomicI64; 8] = [const { std::sync::atomic::AtomicI64::new(0) }; 8];
/// Players that ever reached the world.
pub static EVER_IN_WORLD: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(0);

#[derive(Debug, Default, Clone)]
pub struct PlayerStats {
    pub raknet_connected_ms: Option<u64>,
    pub in_world_ms: Option<u64>,
    pub messages_in: u64,
    pub bytes_in: u64,
    pub updates_sent: u64,
    pub chunk_requests: u64,
    pub chunks_received: u64,
    pub chunk_parts: u64,
    pub zombie_packets_sent: u64,
    pub zombies_sent: u64,
    pub other_player_updates: u64,
    pub decode_errors: u64,
    pub by_type: Vec<(u16, u32)>,
    /// Server-to-client PZ packets while in the world, and the longest silence between two of
    /// them (or from the last one to leaving the world): its length, when it ended (ms since
    /// the player's start, and the UTC clock), and whether it ran to the end.
    pub pz_in_world: u64,
    pub last_pz_ms: Option<u64>,
    pub longest_gap_ms: u64,
    pub longest_gap_end_ms: u64,
    pub longest_gap_clock: String,
    pub longest_gap_trailing: bool,
    /// When the longest silence ended, unix ms (for knox-server's `silence` lines).
    pub longest_gap_unix_ms: u64,
}

impl PlayerStats {
    fn count(&mut self, t: u16) {
        match self.by_type.iter_mut().find(|e| e.0 == t) {
            Some(e) => e.1 += 1,
            None => self.by_type.push((t, 1)),
        }
    }
}

struct Req {
    num: i32,
    wx: i32,
    wy: i32,
    parts: i32,
    got: Vec<u64>,
    got_n: i32,
}

/// The chunks around the player: requests (RequestZipList), their parts (SentChunk), and the
/// "received N chunks around (cx,cy)" line once an area load completes.
pub struct ChunkMap {
    grid: i32,
    center: Option<(i32, i32)>,
    next_req: i32,
    queue: Vec<(i32, i32)>,
    outstanding: Vec<Req>,
    loaded: Vec<(i32, i32)>,
    cancelled: Vec<i32>,
    fresh: Vec<(i32, i32)>,
    received: u32,
    area_loading: bool,
}

impl ChunkMap {
    pub fn new(grid: i32) -> Self {
        ChunkMap {
            grid,
            center: None,
            next_req: 0,
            queue: Vec::new(),
            outstanding: Vec::new(),
            loaded: Vec::new(),
            cancelled: Vec::new(),
            fresh: Vec::new(),
            received: 0,
            area_loading: false,
        }
    }

    fn in_grid(&self, c: (i32, i32), p: (i32, i32)) -> bool {
        let r = self.grid / 2;
        (p.0 - c.0).abs() <= r && (p.1 - c.1).abs() <= r
    }

    fn known(&self, p: (i32, i32)) -> bool {
        self.loaded.contains(&p) || self.queue.contains(&p) || self.outstanding.iter().any(|q| (q.wx, q.wy) == p)
    }

    /// Follows the player. Returns true when the requests changed.
    pub fn follow(&mut self, x: f32, y: f32) {
        let c = ((x / pz::CHUNK_TILES as f32).floor() as i32, (y / pz::CHUNK_TILES as f32).floor() as i32);
        let r = self.grid / 2;
        match self.center {
            Some(old) if old == c => return,
            Some(old) if (old.0 - c.0).abs() < self.grid && (old.1 - c.1).abs() < self.grid => {
                self.center = Some(c);
                self.loaded.retain(|&p| (p.0 - c.0).abs() <= r && (p.1 - c.1).abs() <= r);
                self.queue.retain(|&p| (p.0 - c.0).abs() <= r && (p.1 - c.1).abs() <= r);
                let mut keep = Vec::with_capacity(self.outstanding.len());
                for q in self.outstanding.drain(..) {
                    if (q.wx - c.0).abs() <= r && (q.wy - c.1).abs() <= r {
                        keep.push(q);
                    } else {
                        self.cancelled.push(q.num);
                    }
                }
                self.outstanding = keep;
            }
            _ => {
                // First position or a jump: start an area load from scratch.
                self.center = Some(c);
                self.restart_area();
            }
        }
        self.queue_missing();
    }

    /// Forgets the area (cancelling what is outstanding) and starts loading it from scratch.
    fn restart_area(&mut self) {
        for q in self.outstanding.drain(..) {
            self.cancelled.push(q.num);
        }
        self.loaded.clear();
        self.queue.clear();
        self.received = 0;
        self.area_loading = true;
    }

    fn queue_missing(&mut self) {
        let Some(c) = self.center else { return };
        let r = self.grid / 2;
        for dy in -r..=r {
            for dx in -r..=r {
                let p = (c.0 + dx, c.1 + dy);
                if !self.known(p) {
                    self.queue.push(p);
                }
            }
        }
        let _ = self.in_grid(c, c);
    }

    /// Downloads the whole area around the current centre again, with new request numbers
    /// (the crc is always 0, so the server sends every chunk in full). For witnesses.
    pub fn reload_area(&mut self) {
        if self.center.is_some() {
            self.restart_area();
            self.queue_missing();
        }
    }

    /// The chunk an outstanding request asked for.
    pub fn request_pos(&self, req: i32) -> Option<(i32, i32)> {
        self.outstanding.iter().find(|q| q.num == req).map(|q| (q.wx, q.wy))
    }

    pub fn is_outstanding(&self, req: i32) -> bool {
        self.outstanding.iter().any(|q| q.num == req)
    }

    /// Request packet for everything queued, nearest first.
    pub fn flush_requests(&mut self, x: f32, y: f32, out: &mut Vec<u8>) -> bool {
        if self.queue.is_empty() {
            return false;
        }
        let d = |p: &(i32, i32)| {
            let cx = (p.0 * pz::CHUNK_TILES + 4) as f32 - x;
            let cy = (p.1 * pz::CHUNK_TILES + 4) as f32 - y;
            cx * cx + cy * cy
        };
        self.queue.sort_by(|a, b| d(a).partial_cmp(&d(b)).unwrap());
        let mut reqs = Vec::with_capacity(self.queue.len());
        for p in self.queue.drain(..) {
            let num = self.next_req;
            self.next_req += 1;
            reqs.push((num, p.0, p.1));
            self.outstanding.push(Req { num, wx: p.0, wy: p.1, parts: 0, got: Vec::new(), got_n: 0 });
        }
        send::request_zip_list(out, &reqs);
        true
    }

    pub fn flush_cancels(&mut self, out: &mut Vec<u8>) -> bool {
        if self.cancelled.is_empty() {
            return false;
        }
        send::not_required(out, &self.cancelled);
        self.cancelled.clear();
        true
    }

    pub fn flush_object_states(&mut self, out: &mut Vec<u8>) -> bool {
        if self.fresh.is_empty() {
            return false;
        }
        send::chunk_object_state_request(out, &self.fresh);
        self.fresh.clear();
        true
    }

    fn complete(&mut self, i: usize) {
        let q = self.outstanding.swap_remove(i);
        self.loaded.push((q.wx, q.wy));
        self.fresh.push((q.wx, q.wy));
        self.received += 1;
    }

    pub fn on_part(&mut self, p: &recv::ChunkPart) -> bool {
        let Some(i) = self.outstanding.iter().position(|q| q.num == p.request) else { return false };
        let q = &mut self.outstanding[i];
        if q.parts == 0 {
            q.parts = p.parts.min(1 << 16);
            q.got = vec![0u64; (q.parts as usize).div_ceil(64)];
        }
        if p.index >= q.parts {
            return false;
        }
        let (w, b) = ((p.index / 64) as usize, p.index % 64);
        if q.got[w] & (1 << b) == 0 {
            q.got[w] |= 1 << b;
            q.got_n += 1;
        }
        if q.got_n == q.parts {
            self.complete(i);
            return true;
        }
        false
    }

    pub fn on_not_required(&mut self, req: i32) {
        if let Some(i) = self.outstanding.iter().position(|q| q.num == req) {
            self.complete(i);
        }
    }

    pub fn on_not_ready(&mut self, req: i32) {
        if let Some(i) = self.outstanding.iter().position(|q| q.num == req) {
            let q = self.outstanding.swap_remove(i);
            self.queue.push((q.wx, q.wy));
        }
    }

    /// Some((received, cx, cy)) once, when an area load has fully arrived.
    pub fn area_done(&mut self) -> Option<(u32, i32, i32)> {
        if self.area_loading && self.queue.is_empty() && self.outstanding.is_empty() {
            self.area_loading = false;
            let c = self.center?;
            return Some((self.received, c.0, c.1));
        }
        None
    }

    pub fn heap_bytes(&self) -> usize {
        self.queue.capacity() * 8
            + self.outstanding.iter().map(|q| 40 + q.got.capacity() * 8).sum::<usize>()
            + self.outstanding.capacity() * 4
            + self.loaded.capacity() * 8
            + self.cancelled.capacity() * 4
            + self.fresh.capacity() * 8
    }
}

/// Zombies the server says this player is authoritative for ("owned"), and the ones it has
/// seen in ZombieSynchronization packets ("known").
pub struct Zombies {
    owned: Vec<i16>,
    known: HashMap<i16, recv::Zombie>,
    last_logged_owned: Option<usize>,
    cursor: usize,
    unknown: Vec<i16>,
}

impl Zombies {
    fn new() -> Self {
        Zombies { owned: Vec::new(), known: HashMap::new(), last_logged_owned: None, cursor: 0, unknown: Vec::new() }
    }
    pub fn owned(&self) -> usize {
        self.owned.len()
    }
    pub fn known(&self) -> usize {
        self.known.len()
    }
    fn heap_bytes(&self) -> usize {
        self.owned.capacity() * 2 + self.known.capacity() * (2 + std::mem::size_of::<recv::Zombie>() + 8) + self.unknown.capacity() * 2
    }
}

/// Max zombies per ZombieSimulation packet (the load tester's maxZombiesPerUpdate).
const ZOMBIES_PER_PACKET: usize = 300;
const KNOWN_ZOMBIE_CAP: usize = 4096;

/// Everything about a player except its RakNet connection, so packet handling can run while
/// the connection is borrowed. Outgoing packets go to `outbox` and are flushed after.
pub struct Brain {
    pub cfg: PlayerConfig,
    pub server: SocketAddrV4,
    pub phase: Phase,
    pub created: bool,
    pub online_id: i16,
    pub x: f32,
    pub y: f32,
    pub z: f32,
    dir: f32,
    moving: bool,
    origin: (f32, f32),
    walk_start_ms: u64,
    next_update_ms: u64,
    next_timesync_ms: u64,
    /// `--equip-every-s`: every this many ms the player changes what it holds, toggling its
    /// primary hand between its bare hands (the id the server gave it at the join) and none, as
    /// the game's Equip (19) does (0: never, the default; the game's load tester sends none).
    equip_every_ms: u64,
    next_equip_ms: u64,
    holding: bool,
    pub bare_hands_id: Option<i32>,
    /// Equip sent; Equip received about other players: in all, with an item, with nothing.
    pub equip_sent: u64,
    pub equip_rx: u64,
    pub equip_rx_item: u64,
    pub equip_rx_nothing: u64,
    /// Equip the server sent this player about itself (the end of its own timed actions).
    pub equip_rx_own: u64,
    /// `--equip-item-every-s`: every this many ms the player runs a timed action on an item its
    /// inventory holds, as the real client does (the sitting): ISEquipWeaponAction of an item
    /// into the primary hand, then ISUnequipAction of it, then the next item; when the server
    /// says the action is Done, the client's own Equip with that item (or none). 0: never.
    item_every_ms: u64,
    next_item_ms: u64,
    item_cycle: u64,
    /// The item ids of this player's inventory, from the server's CreatePlayer reply
    /// (`recv::player_items`); empty for a character that already existed.
    pub items: Vec<i32>,
    /// The last action id sent (Action.lastId: a byte counted up, wrapping).
    action_id: u8,
    /// The action in flight: (action id, item, what it does, sent at ms).
    action: Option<(u8, i32, ActKind, u64)>,
    /// What this player holds in its primary hand, by its own Equip (None: nothing).
    held: Option<i32>,
    /// `--dressed`: the character is created in the real client's outfit
    /// (`character::SITTING_OUTFIT`); `worn` are those items' ids, the first ones in the
    /// CreatePlayer reply's inventory list. Hand actions use the items after them.
    dressed: bool,
    pub worn: Vec<i32>,
    /// `--clothes-every-s`: every this many ms take a worn item off (ISUnequipAction), then put
    /// it back on (ISWearClothing), then the next one: the server sends SyncClothing and
    /// SyncVisuals to the players in range (the sitting). 0: never.
    clothes_every_ms: u64,
    next_clothes_ms: u64,
    clothes_cycle: u64,
    /// Clothing actions sent and done (also counted in `actions_*`).
    pub clothes_sent: u64,
    pub clothes_done: u64,
    /// Actions sent; the server's replies to them (Accept, Done, Reject); actions with no Done
    /// within `ACTION_TIMEOUT_MS`; replies about no action in flight.
    pub actions_sent: u64,
    pub actions_accepted: u64,
    pub actions_done: u64,
    pub actions_rejected: u64,
    pub actions_timed_out: u64,
    pub actions_stray: u64,
    /// SyncClothing and SyncVisuals received (about anyone).
    pub rx_clothing: u64,
    pub rx_visuals: u64,
    /// `--rx-log DIR`: one line a received Equip, State, SyncClothing or SyncVisuals, in
    /// DIR/rx-<client>.log (`log_rx`), for a judge that matches what an observer got about each
    /// sender against what the sender did (floor 2: the front door's mirror across the line).
    rx_log: Option<(std::path::PathBuf, std::io::BufWriter<std::fs::File>)>,
    pub rx_log_lines: u64,
    pub rx_log_write_errors: u64,
    /// The time of the packet or tick being handled, for the rx log's lines about sends.
    last_now: u64,
    /// `--chat-every-s S`: ChatMessageFromPlayer every S seconds, say and general by turns (say
    /// first), the text `<username> <seq>` (seq from 0, one count over both chats), so a judge
    /// can match each message. The chat ids are the server's (PlayerJoinChat: `(ChatType.value,
    /// chat id)`); a turn whose chat the server has not put the player in is skipped (counted).
    chat_every_ms: u64,
    next_chat_ms: u64,
    pub chats: Vec<(i32, i32)>,
    pub chat_seq: u64,
    pub chat_sent_say: u64,
    pub chat_sent_general: u64,
    pub chat_no_chat: u64,
    /// ChatMessageToPlayer received (from anyone, any chat).
    pub chat_rx: u64,
    /// `--walk-states`: State (87) at each change between walking and standing, as the real
    /// client sends them (the sitting): PlayerMovementState entered when it starts walking;
    /// PlayerMovementState left, then IdleState entered, when it stops. Off by default.
    walk_states: bool,
    was_moving: Option<bool>,
    /// `--stop-go WALK_MS:STAND_MS`: any path walks this long, then stands this long, again and
    /// again (the path's own clock stops while standing). None: walk without stopping.
    stop_go: Option<(u64, u64)>,
    /// States sent, and States received about other players (in all, and how many of those
    /// were the walk's two kinds).
    pub states_sent: u64,
    pub states_rx: u64,
    pub states_rx_walk: u64,
    next_chunks_ms: u64,
    next_objstate_ms: u64,
    next_zombies_ms: u64,
    can_teleport: bool,
    teleported: bool,
    /// A `Goto` walk has reached its tile (logged once; a teleport starts it again).
    arrived: bool,
    next_stat_ms: u64,
    pub chunks: ChunkMap,
    pub zombies: Zombies,
    pub stats: PlayerStats,
    pub outcome: Option<String>,
    log: Option<std::fs::File>,
    buf: Vec<u8>,
    /// Queued packets: reliability u8 (`OUT_RELIABLE_ORDERED_CH1` for ordering channel 1),
    /// length u32 (LE), bytes.
    outbox: Vec<u8>,
    scratch_ids: Vec<i16>,
    /// Set when the PZ layer gives up (denied, kicked): the RakNet connection is closed too,
    /// so the server frees the slot at once instead of after its timeout.
    want_disconnect: bool,
    epoch_ms: u64,
    /// Time spent in the login queue, which the login timeout does not count.
    pub queued_ms_total: u64,
    /// The highest place in the login queue the server told this player.
    pub queue_place_max: i32,
    /// `--queue-done-after-load`: LoginQueueDone when the real client sends it (its loading thread
    /// ends after `IsoWorld.init`: here, the first whole chunk area around the player in the
    /// world, or `QUEUE_DONE_FALLBACK_MS` in the world), not on admission as the game's load
    /// tester does. Off by default.
    queue_done_after_load: bool,
    /// Admitted (ConnectionImmediate) and LoginQueueDone not yet sent: the admission time.
    queue_done_pending: Option<u64>,
    /// LoginQueueDone sent: ms from admission.
    pub queue_done_after_ms: Option<u64>,
    last_check_ms: u64,
    witness: Option<Box<WitnessState>>,
    pub voice: Option<Box<VoiceState>>,
}

/// A voice player's channel, counters and table log (Voice::Listen or Voice::Talk).
pub struct VoiceState {
    pub requested: bool,
    /// The 0x2d reply, as received (33 bytes from a stock server).
    pub reply: Option<Vec<u8>>,
    pub closes_in: u64,
    /// Per talker id heard: (talker, packets, bytes of the whole message, 0x2f header included,
    /// sequence gaps seen).
    pub rx: Vec<(i32, u64, u64, u64)>,
    last_seq: Vec<(i32, u16)>,
    pub tx_packets: u64,
    pub tx_bytes: u64,
    seq: u16,
    next_tx_ms: u64,
    next_radio_ms: u64,
    /// A talker talks from `talk_from_ms` to `talk_to_ms` after it reached the world
    /// (`set_talk_window`; default: from its channel opening to the end).
    talk_from_ms: u64,
    talk_to_ms: u64,
    in_world_at: Option<u64>,
    /// Voice received per second, per talker, for the debug view (`set_voice_seconds_out`):
    /// unix ms minus this clock's ms, the second being counted, and its counts.
    unix_offset_ms: Option<i64>,
    cur_sec: i64,
    cur: Vec<(i32, u64, u64)>,
    sec_out: Option<Box<dyn Write + Send>>,
    pub radio_in: u64,
    out: Option<Box<dyn Write + Send>>,
    write_errors: u64,
    /// The position in the last table sent, as the server's voice rule sees it (whole tiles).
    pub table_xy: Option<(i32, i32)>,
    /// A real encoder's frames to send in turn (`set_talk_frames`), shared by the talkers, and
    /// where this talker is in them; None: the 60-byte placeholder (TOC byte, then filler).
    frames: Option<std::sync::Arc<Vec<Vec<u8>>>>,
    frame_i: usize,
    /// Count the talk window from arriving at the walked-to tile, not from reaching the world.
    talk_on_arrival: bool,
    arrived_at: Option<u64>,
    /// `--rx-frames DIR`: every voice payload received, per talker, streamed to a body file
    /// there and written out with its header at the end (`finish_rx_frames`).
    rx_dir: Option<std::path::PathBuf>,
    rx_files: Vec<RxFrames>,
    /// `--radio`: (frequency, range) entries sent after the player's own in every
    /// SyncRadioData, at its position.
    radios: Vec<(i32, i32)>,
    /// `--talk-bursts`: talk in bursts with silences between them, as voice detection and
    /// push-to-talk do (None: talk without a pause).
    bursts: Option<Bursts>,
}

/// A talker's bursts (`--talk-bursts ON:OFF[:JITTER]`): ON ms of packets, then OFF ms of none
/// at all, each length drawn within ±JITTER from a seed of the talker's own. The sequence goes
/// on +1 per packet sent, over the silences; the frames file goes on where it stopped.
pub struct Bursts {
    on_ms: u64,
    off_ms: u64,
    jitter_ms: u64,
    rng: u64,
    /// Whether the current stretch is a burst, and when it ends (in send slots, the 20 ms
    /// clock the packets go out on). None: no burst started yet.
    on: bool,
    until_ms: Option<u64>,
    /// One entry a burst: its number from 1, its first packet's sequence, its start (unix
    /// ms) and the packets sent in it.
    log: Vec<(u32, u16, u64, u64)>,
}

impl Bursts {
    pub fn new(on_ms: u64, off_ms: u64, jitter_ms: u64, seed: u64) -> Bursts {
        Bursts { on_ms, off_ms, jitter_ms, rng: seed, on: false, until_ms: None, log: Vec::new() }
    }

    /// A length within ±jitter of `base` (splitmix64), at least one 20 ms send slot.
    fn draw(&mut self, base: u64) -> u64 {
        self.rng = self.rng.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.rng;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^= z >> 31;
        let j = self.jitter_ms;
        (base + z % (2 * j + 1)).saturating_sub(j).max(20)
    }

    /// Whether the send slot at `slot` (this clock's ms) is in a burst; a new burst is logged
    /// with `seq` (the next packet's) and `unix_ms` (the slot's wall time).
    fn in_burst(&mut self, slot: u64, seq: u16, unix_ms: u64) -> bool {
        loop {
            match self.until_ms {
                None => {
                    let d = self.draw(self.on_ms);
                    (self.on, self.until_ms) = (true, Some(slot + d));
                    self.log.push((1, seq, unix_ms, 0));
                }
                Some(u) if slot < u => return self.on,
                Some(u) => {
                    if self.on {
                        let d = self.draw(self.off_ms);
                        (self.on, self.until_ms) = (false, Some(u + d));
                    } else {
                        let d = self.draw(self.on_ms);
                        (self.on, self.until_ms) = (true, Some(u + d));
                        let n = self.log.len() as u32 + 1;
                        self.log.push((n, seq, unix_ms, 0));
                    }
                }
            }
        }
    }
}

/// One (listener, talker) pair's received frames while the run lasts: the payloads in arrival
/// order, one in hex a line, in `<dir>/rx-<listener>-<talker>.frames.body`.
struct RxFrames {
    talker: i32,
    listener: i16,
    first_seq: u16,
    packets: u64,
    body: Option<std::io::BufWriter<std::fs::File>>,
    write_errors: u64,
}

impl RxFrames {
    fn path(dir: &std::path::Path, listener: i16, talker: i32, body: bool) -> std::path::PathBuf {
        dir.join(format!("rx-{listener}-{talker}.frames{}", if body { ".body" } else { "" }))
    }
}

/// Lowercase hex of a payload and a newline, written without a heap allocation (at most the
/// largest Opus packet; a longer payload is written in pieces).
fn write_hex_line(w: &mut impl Write, b: &[u8]) -> std::io::Result<()> {
    const D: &[u8; 16] = b"0123456789abcdef";
    let mut buf = [0u8; 2 * 1275 + 1];
    for chunk in b.chunks(1275) {
        for (i, x) in chunk.iter().enumerate() {
            buf[2 * i] = D[(x >> 4) as usize];
            buf[2 * i + 1] = D[(x & 15) as usize];
        }
        w.write_all(&buf[..2 * chunk.len()])?;
    }
    w.write_all(b"\n")
}

/// A witness player's chunk hashes (crate::witness): the assembler, where its lines go, and
/// its re-download schedule.
struct WitnessState {
    asm: crate::witness::Assembler,
    out: Option<Box<dyn Write + Send>>,
    round: u32,
    next_round_ms: Option<u64>,
    next_retain_ms: u64,
    write_errors: u64,
}

pub struct Player {
    pub rak: RakClient,
    /// `--acks world`: ACK every datagram at once until the player is in the world, then hold
    /// ACKs as the game's client does (request 11: holding them through the login doubled the
    /// time to the world on the stock server; the login exchange waits on the ACKs).
    pub hold_acks_in_world: bool,
    pub b: Brain,
}

impl Drop for Brain {
    fn drop(&mut self) {
        PHASES[self.phase as usize].fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
    }
}

/// A State's class (its last part) and stage for the rx log, by the layout `recv::state` reads up
/// to the class (x, y, z, online id, type, UTF class); the stage is the body's last i32. None if
/// the body is too short.
fn state_detail(b: &[u8]) -> Option<String> {
    let n = i16::from_be_bytes([*b.get(15)?, *b.get(16)?]);
    let class = std::str::from_utf8(b.get(17..17 + usize::try_from(n).ok()?)?).ok()?;
    let stage = i32::from_be_bytes(b.get(b.len().checked_sub(4)?..)?.try_into().ok()?);
    Some(format!("state={} stage={stage}", class.rsplit('.').next().unwrap_or(class)))
}

fn clock_text() -> String {
    let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
    let s = t.as_secs() % 86_400;
    format!("{:02}:{:02}:{:02}.{:03}", s / 3600, (s / 60) % 60, s % 60, t.subsec_millis())
}

impl Player {
    /// `--acks world`: from the first moment in the world on, hold ACKs.
    fn hold_acks_once_in_world(&mut self) {
        if self.hold_acks_in_world && self.b.phase == Phase::InWorld && !self.rak.coalesces_acks() {
            self.rak.set_coalesce_acks(true);
        }
    }

    pub fn new(cfg: PlayerConfig, server: SocketAddrV4, guid: u64, log: Option<std::fs::File>) -> Self {
        let local = SocketAddrV4::new(std::net::Ipv4Addr::UNSPECIFIED, 0);
        Player { rak: RakClient::new(guid, server, local, b""), b: Brain::new(cfg, server, log), hold_acks_in_world: false }
    }

    /// Hands queued packets to the RakNet session.
    fn flush(&mut self) {
        let ob = &mut self.b.outbox;
        let mut p = 0;
        while p + 5 <= ob.len() {
            let (rel, channel) = match ob[p] {
                0 => (Reliability::Unreliable, 0),
                1 => (Reliability::UnreliableSequenced, 0),
                2 => (Reliability::Reliable, 0),
                OUT_RELIABLE_ORDERED_CH1 => (Reliability::ReliableOrdered, 1),
                _ => (Reliability::ReliableOrdered, 0),
            };
            let n = u32::from_le_bytes(ob[p + 1..p + 5].try_into().unwrap()) as usize;
            self.rak.send(rel, channel, &ob[p + 5..p + 5 + n]);
            p += 5 + n;
        }
        ob.clear();
    }

    pub fn heap_bytes(&self) -> usize {
        self.rak.heap_bytes() + self.b.heap_bytes()
    }

    fn leave_if_asked(&mut self, now: u64, out: &mut dyn FnMut(&[u8])) {
        if self.b.want_disconnect {
            self.b.want_disconnect = false;
            if self.rak.is_connected() {
                self.flush();
                self.rak.disconnect(now, out);
            }
        }
    }

    /// `STAT t_ms=.. phase=.. x= y= z= pz_in= numbered_in= numbered_out= lost_back= nakd_in=
    /// resends= rtt_ms= voice_rx=` in the client log, every STAT_MS and at the end: cumulative
    /// counters, for `verify/views.py` (strips per client, positions on the map).
    fn log_stat(&mut self, now: u64) {
        let l = self.link();
        let voice_rx: u64 = self.b.voice.as_ref().map(|v| v.rx.iter().map(|e| e.1).sum()).unwrap_or(0);
        let line = format!(
            "STAT t_ms={} phase={} x={:.1} y={:.1} z={} pz_in={} numbered_in={} numbered_out={} lost_back={} nakd_in={} resends={} rtt_ms={} voice_rx={voice_rx}",
            now - self.b.epoch_ms,
            PHASE_NAMES[self.b.phase as usize],
            self.b.x,
            self.b.y,
            self.b.z,
            self.b.stats.messages_in,
            l.numbered_in,
            l.numbered_out,
            l.lost_back(),
            l.nakd_by_peer,
            l.resends,
            self.rak.stats.last_rtt_ms
        );
        self.b.log("INFO", &line);
    }

    /// This player's link counters so far (`link`).
    pub fn link(&self) -> crate::link::Link {
        let s = self.rak.session.as_ref().map(|s| s.stats).unwrap_or_default();
        let mut rtt = [0u64; crate::link::RTT_BUCKETS];
        for (r, &c) in rtt.iter_mut().zip(&self.rak.stats.rtt_hist) {
            *r = c as u64;
        }
        crate::link::Link {
            numbered_in: s.numbered_in,
            numbered_out: s.numbered_out,
            gaps_in: s.gaps_in,
            late_in: s.late_in,
            nakd_by_peer: s.nakd_by_peer,
            resends: s.resends,
            pongs: self.rak.stats.pongs_in,
            rtt,
        }
    }

    pub fn summary(&self) -> String {
        let s = self.rak.session.as_ref().map(|s| s.stats).unwrap_or_default();
        self.b.summary(s.resends, s.decode_errors)
    }
}

impl Brain {
    pub fn set_phase(&mut self, p: Phase) {
        use std::sync::atomic::Ordering::Relaxed;
        if p != self.phase {
            PHASES[self.phase as usize].fetch_sub(1, Relaxed);
            PHASES[p as usize].fetch_add(1, Relaxed);
            if p == Phase::InWorld {
                EVER_IN_WORLD.fetch_add(1, Relaxed);
            }
            self.phase = p;
        }
    }

    pub fn new(cfg: PlayerConfig, server: SocketAddrV4, log: Option<std::fs::File>) -> Self {
        PHASES[Phase::Connecting as usize].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Brain {
            chunks: ChunkMap::new(cfg.chunk_grid),
            cfg,
            server,
            phase: Phase::Connecting,
            created: false,
            online_id: -1,
            x: 0.0,
            y: 0.0,
            z: 0.0,
            dir: 0.0,
            moving: false,
            origin: (0.0, 0.0),
            walk_start_ms: 0,
            next_update_ms: 0,
            next_timesync_ms: 0,
            equip_every_ms: 0,
            next_equip_ms: 0,
            holding: false,
            bare_hands_id: None,
            equip_sent: 0,
            equip_rx: 0,
            equip_rx_item: 0,
            equip_rx_nothing: 0,
            equip_rx_own: 0,
            item_every_ms: 0,
            next_item_ms: 0,
            item_cycle: 0,
            items: Vec::new(),
            action_id: 0,
            action: None,
            held: None,
            dressed: false,
            worn: Vec::new(),
            clothes_every_ms: 0,
            next_clothes_ms: 0,
            clothes_cycle: 0,
            clothes_sent: 0,
            clothes_done: 0,
            actions_sent: 0,
            actions_accepted: 0,
            actions_done: 0,
            actions_rejected: 0,
            actions_timed_out: 0,
            actions_stray: 0,
            rx_clothing: 0,
            rx_visuals: 0,
            rx_log: None,
            rx_log_lines: 0,
            rx_log_write_errors: 0,
            last_now: 0,
            chat_every_ms: 0,
            next_chat_ms: 0,
            chats: Vec::new(),
            chat_seq: 0,
            chat_sent_say: 0,
            chat_sent_general: 0,
            chat_no_chat: 0,
            chat_rx: 0,
            walk_states: false,
            was_moving: None,
            stop_go: None,
            states_sent: 0,
            states_rx: 0,
            states_rx_walk: 0,
            next_chunks_ms: 0,
            next_objstate_ms: 0,
            next_zombies_ms: 0,
            can_teleport: false,
            teleported: false,
            arrived: false,
            next_stat_ms: 0,
            zombies: Zombies::new(),
            stats: PlayerStats::default(),
            outcome: None,
            log,
            buf: Vec::with_capacity(256),
            outbox: Vec::with_capacity(512),
            scratch_ids: Vec::new(),
            want_disconnect: false,
            epoch_ms: 0,
            queued_ms_total: 0,
            queue_place_max: 0,
            queue_done_after_load: false,
            queue_done_pending: None,
            queue_done_after_ms: None,
            last_check_ms: 0,
            witness: None,
            voice: None,
        }
        .with_witness()
        .with_voice()
    }

    fn with_voice(mut self) -> Self {
        if self.cfg.voice != Voice::Off {
            self.voice = Some(Box::new(VoiceState {
                requested: false,
                reply: None,
                closes_in: 0,
                rx: Vec::new(),
                last_seq: Vec::new(),
                tx_packets: 0,
                tx_bytes: 0,
                seq: 0,
                next_tx_ms: 0,
                next_radio_ms: 0,
                talk_from_ms: 0,
                talk_to_ms: u64::MAX,
                in_world_at: None,
                unix_offset_ms: None,
                cur_sec: 0,
                cur: Vec::new(),
                sec_out: None,
                radio_in: 0,
                out: None,
                write_errors: 0,
                table_xy: None,
                frames: None,
                frame_i: 0,
                talk_on_arrival: false,
                arrived_at: None,
                rx_dir: None,
                rx_files: Vec::new(),
                radios: Vec::new(),
                bursts: None,
            }));
        }
        self
    }

    /// Where a voice player writes what it received each second, per talker:
    /// `voice_s unix=<s> listener=<id> talker=<id> packets=<n> bytes=<n>` (silent seconds have
    /// no line). For `verify/views.py voice`.
    pub fn set_voice_seconds_out(&mut self, out: Box<dyn Write + Send>) {
        if let Some(v) = self.voice.as_mut() {
            v.sec_out = Some(out);
        }
    }

    /// Writes the second being counted if `now` is past it (or always, with `force`).
    fn voice_seconds_flush(&mut self, now: u64, force: bool) {
        let me = self.online_id;
        let Some(v) = self.voice.as_mut() else { return };
        let off = *v.unix_offset_ms.get_or_insert_with(|| {
            let unix = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_millis() as i64;
            unix - now as i64
        });
        let sec = (now as i64 + off).div_euclid(1000);
        if (sec != v.cur_sec || force) && !v.cur.is_empty() {
            if let Some(o) = v.sec_out.as_mut() {
                let mut text = String::new();
                for (t, n, b) in &v.cur {
                    text.push_str(&format!("voice_s unix={} listener={me} talker={t} packets={n} bytes={b}\n", v.cur_sec));
                }
                if o.write_all(text.as_bytes()).is_err() {
                    v.write_errors += 1;
                }
            }
            v.cur.clear();
        }
        v.cur_sec = sec;
    }

    /// The RakVoice open-channel request, once: `[0x2c][i32 sample rate, big-endian]`, 0 before
    /// the first reply (RequestVoiceChannel). A real client sends it right after the
    /// connection, before its Login (the conductor's capture J1, 2026-11-29).
    fn request_voice_channel(&mut self) {
        let Some(v) = self.voice.as_mut() else { return };
        if v.requested {
            return;
        }
        v.requested = true;
        self.buf.clear();
        self.buf.extend_from_slice(&[crate::raknet::id::VOICE_OPEN_REQUEST, 0, 0, 0, 0]);
        self.send_pz(Reliability::ReliableOrdered);
    }

    /// A talker talks only between these times after it reached the world.
    pub fn set_talk_window(&mut self, from_ms: u64, to_ms: u64) {
        if let Some(v) = self.voice.as_mut() {
            (v.talk_from_ms, v.talk_to_ms) = (from_ms, to_ms);
        }
    }

    /// A talker sends these frames (a real encoder's, from `voice-frames`) in turn, starting at
    /// frame `start`, instead of the placeholder; they repeat when the list runs out.
    pub fn set_talk_frames(&mut self, frames: std::sync::Arc<Vec<Vec<u8>>>, start: usize) {
        if let Some(v) = self.voice.as_mut() {
            v.frame_i = start % frames.len().max(1);
            v.frames = Some(frames);
        }
    }

    /// The talk window counts from arriving at the tile the player walks to (`--at`,
    /// `--crowd`) instead of from reaching the world: a player that never arrives never talks.
    pub fn set_talk_on_arrival(&mut self, on: bool) {
        if let Some(v) = self.voice.as_mut() {
            v.talk_on_arrival = on;
        }
    }

    /// `--talk-bursts ON:OFF[:JITTER]`: this talker talks in bursts (`Bursts`), its draws
    /// seeded with `seed`.
    pub fn set_talk_bursts(&mut self, on_ms: u64, off_ms: u64, jitter_ms: u64, seed: u64) {
        if let Some(v) = self.voice.as_mut() {
            v.bursts = Some(Bursts::new(on_ms, off_ms, jitter_ms, seed));
        }
    }

    /// `--radio`: this player carries radios on these (frequency, range) pairs; each is one more
    /// entry in its SyncRadioData, so the stock rule forwards voice by radio too.
    pub fn set_radios(&mut self, radios: Vec<(i32, i32)>) {
        if let Some(v) = self.voice.as_mut() {
            v.radios = radios;
        }
    }

    /// `--rx-frames DIR`: save every voice payload this player receives, per talker, as
    /// `DIR/rx-<its online id>-<talker id>.frames` (the `--talk-frames` format, with a header).
    pub fn set_rx_frames_dir(&mut self, dir: std::path::PathBuf) {
        if let Some(v) = self.voice.as_mut() {
            v.rx_dir = Some(dir);
        }
    }

    /// At the end of the run: each pair's frames file written out, its header first:
    /// `# listener=<id> talker=<id> first_seq=<n> last_seq=<n> packets=<n> seq_gaps=<n>`, then
    /// the payloads in arrival order. `last_seq` and `seq_gaps` are the `voice_rx` line's (a late
    /// packet neither moves the one nor counts in the other). Returns one `voice_rx_frames` line a
    /// pair. Called once; a second call finds nothing left to write.
    pub fn finish_rx_frames(&mut self) -> Vec<String> {
        let Some(v) = self.voice.as_mut() else { return Vec::new() };
        let Some(dir) = v.rx_dir.clone() else { return Vec::new() };
        let mut out = Vec::new();
        for f in v.rx_files.iter_mut() {
            let Some(mut body) = f.body.take() else { continue };
            if body.flush().is_err() {
                f.write_errors += 1;
            }
            drop(body);
            let last = v.last_seq.iter().find(|e| e.0 == f.talker).map(|e| e.1).unwrap_or(f.first_seq);
            let gaps = v.rx.iter().find(|e| e.0 == f.talker).map(|e| e.3).unwrap_or(0);
            let (bp, fp) = (RxFrames::path(&dir, f.listener, f.talker, true), RxFrames::path(&dir, f.listener, f.talker, false));
            let r = (|| -> std::io::Result<()> {
                let mut w = std::io::BufWriter::new(std::fs::File::create(&fp)?);
                writeln!(
                    w,
                    "# listener={} talker={} first_seq={} last_seq={last} packets={} seq_gaps={gaps}",
                    f.listener, f.talker, f.first_seq, f.packets
                )?;
                std::io::copy(&mut std::fs::File::open(&bp)?, &mut w)?;
                w.flush()?;
                std::fs::remove_file(&bp)
            })();
            if r.is_err() {
                f.write_errors += 1;
            }
            out.push(format!(
                "voice_rx_frames listener={} talker={} packets={} write_errors={} file={}",
                f.listener,
                f.talker,
                f.packets,
                f.write_errors,
                fp.display()
            ));
        }
        out
    }

    /// Where a voice player logs each SyncRadioData relayed to it: `<hex body> # listener=<its
    /// online id> t=<ms since its start>`, one line each. No effect on other players.
    pub fn set_radio_out(&mut self, out: Box<dyn Write + Send>) {
        if let Some(v) = self.voice.as_mut() {
            v.out = Some(out);
        }
    }

    /// The end-of-run lines of a voice player, as knox-voip's judge reads them:
    /// `voice_rx listener=<id> talker=<id> packets=<n> bytes=<n> seq_gaps=<n>` per talker heard,
    /// `voice_tx talker=<id> packets=<n> bytes=<n>` if it talked, and one `voice_player` line.
    pub fn voice_lines(&self) -> Vec<String> {
        let Some(v) = self.voice.as_ref() else { return Vec::new() };
        let me = self.online_id;
        let mut out = Vec::new();
        let mut rx = v.rx.clone();
        rx.sort_unstable();
        for (t, n, b, g) in rx {
            out.push(format!("voice_rx listener={me} talker={t} packets={n} bytes={b} seq_gaps={g}"));
        }
        if self.cfg.voice == Voice::Talk {
            out.push(format!("voice_tx talker={me} packets={} bytes={}", v.tx_packets, v.tx_bytes));
        }
        // `voice_burst talker=<id> n=<k> seq=<first seq> t=<start, unix ms> packets=<sent in it>`
        for (n, seq, t, packets) in v.bursts.iter().flat_map(|b| b.log.iter()) {
            out.push(format!("voice_burst talker={me} n={n} seq={seq} t={t} packets={packets}"));
        }
        out.push(format!(
            "voice_player client={} name={} online_id={me} x={:.1} y={:.1} z={} channel={} reply={} closes_in={} radio_in={} radio_write_errors={} table={}",
            self.cfg.index,
            self.cfg.username,
            self.x,
            self.y,
            self.z,
            if v.reply.is_some() { "open" } else if v.requested { "requested" } else { "never" },
            v.reply.as_deref().map(crate::wire::hex).unwrap_or_else(|| "-".into()),
            v.closes_in,
            v.radio_in,
            v.write_errors,
            v.table_xy.map(|(x, y)| format!("{x},{y}")).unwrap_or_else(|| "-".into())
        ));
        out
    }

    /// A RakVoice message from the server (44 to 47).
    fn on_voice(&mut self, now: u64, m: &[u8]) {
        let me = self.online_id;
        let Some(v) = self.voice.as_mut() else { return };
        match m[0] {
            crate::raknet::id::VOICE_OPEN_REPLY => {
                if v.reply.is_none() {
                    v.next_tx_ms = now;
                }
                v.reply = Some(m.to_vec());
                let h = crate::wire::hex(m);
                self.log("INFO", &format!("Player {me:3} voice channel open: {h}"));
            }
            crate::raknet::id::VOICE_CLOSE => {
                v.closes_in += 1;
                self.log("INFO", &format!("Player {me:3} voice channel closed by the server"));
            }
            crate::raknet::id::VOICE_DATA if m.len() >= 7 => {
                let seq = u16::from_le_bytes([m[1], m[2]]);
                let talker = i32::from_le_bytes([m[3], m[4], m[5], m[6]]);
                let gap = match v.last_seq.iter_mut().find(|e| e.0 == talker) {
                    Some(e) => {
                        let g = seq.wrapping_sub(e.1).wrapping_sub(1);
                        // A step back (more than half the sequence space ahead) is a late
                        // packet: it neither counts as a gap nor moves the last sequence.
                        if g < 0x8000 {
                            e.1 = seq;
                            g as u64
                        } else {
                            0
                        }
                    }
                    None => {
                        v.last_seq.push((talker, seq));
                        0
                    }
                };
                match v.rx.iter_mut().find(|e| e.0 == talker) {
                    Some(e) => {
                        e.1 += 1;
                        e.2 += m.len() as u64;
                        e.3 += gap;
                    }
                    None => v.rx.push((talker, 1, m.len() as u64, 0)),
                }
                if let Some(dir) = v.rx_dir.as_ref() {
                    let i = match v.rx_files.iter().position(|f| f.talker == talker) {
                        Some(i) => i,
                        None => {
                            let body = std::fs::File::create(RxFrames::path(dir, me, talker, true)).ok().map(std::io::BufWriter::new);
                            let write_errors = u64::from(body.is_none());
                            v.rx_files.push(RxFrames { talker, listener: me, first_seq: seq, packets: 0, body, write_errors });
                            v.rx_files.len() - 1
                        }
                    };
                    let f = &mut v.rx_files[i];
                    f.packets += 1;
                    if let Some(w) = f.body.as_mut()
                        && write_hex_line(w, &m[7..]).is_err()
                    {
                        f.write_errors += 1;
                    }
                }
                if v.sec_out.is_some() {
                    self.voice_seconds_flush(now, false);
                    let v = self.voice.as_mut().unwrap();
                    match v.cur.iter_mut().find(|e| e.0 == talker) {
                        Some(e) => {
                            e.1 += 1;
                            e.2 += m.len() as u64;
                        }
                        None => v.cur.push((talker, 1, m.len() as u64)),
                    }
                }
            }
            _ => {}
        }
    }

    /// A voice player's part of the world tick: the channel request, its table, its talking.
    fn voice_tick(&mut self, now: u64) {
        // Normally sent at the connection already; a player put in the world without one sends
        // it here.
        self.request_voice_channel();
        if self.voice.as_ref().is_some_and(|v| v.sec_out.is_some()) {
            self.voice_seconds_flush(now, false);
        }
        let (me, x, y) = (self.online_id, self.x, self.y);
        let talk = self.cfg.voice == Voice::Talk;
        let Some(v) = self.voice.as_mut() else { return };
        let mut queue: Vec<(Reliability, Vec<u8>)> = Vec::new();
        if v.in_world_at.is_none() {
            v.in_world_at = Some(now);
            v.next_radio_ms = now;
        }
        if now >= v.next_radio_ms {
            v.next_radio_ms = now + RADIO_PERIOD_MS;
            let mut b = Vec::new();
            send::sync_radio_data_with(&mut b, VOICE_RANGE, &v.radios, x, y);
            v.table_xy = Some((x as i32, y as i32));
            queue.push((Reliability::ReliableOrdered, b));
        }
        let from = if v.talk_on_arrival { v.arrived_at } else { v.in_world_at };
        let since = from.map(|t| now - t);
        let talking = talk && v.reply.is_some() && since.is_some_and(|s| s >= v.talk_from_ms && s < v.talk_to_ms);
        if !talking {
            v.next_tx_ms = u64::MAX; // the clock starts at the first talking tick: no backlog
        }
        if talking {
            // A real client encodes every whole 10 ms frame waiting once 20 ms have passed:
            // two packets every 20 ms. After a stall it catches up at most 0.4 s (its ring).
            if v.next_tx_ms == u64::MAX {
                v.next_tx_ms = now;
            } else if now > v.next_tx_ms + 400 {
                v.next_tx_ms = now - 400;
            }
            while now >= v.next_tx_ms {
                let slot = v.next_tx_ms;
                v.next_tx_ms += 20;
                if let Some(bu) = v.bursts.as_mut() {
                    let unix = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_millis() as u64)
                        .unwrap_or(0)
                        .saturating_sub(now - slot);
                    if !bu.in_burst(slot, v.seq, unix) {
                        continue; // a silence: no packet at all
                    }
                    if let Some(last) = bu.log.last_mut() {
                        last.3 += 2;
                    }
                }
                for _ in 0..2 {
                    let mut b = Vec::with_capacity(7 + TALK_PAYLOAD);
                    b.push(crate::raknet::id::VOICE_DATA);
                    b.extend_from_slice(&v.seq.to_le_bytes());
                    b.extend_from_slice(&(me as i32).to_le_bytes());
                    if let Some(f) = v.frames.as_ref() {
                        b.extend_from_slice(&f[v.frame_i]);
                        v.frame_i = (v.frame_i + 1) % f.len();
                    } else {
                        b.push(TALK_TOC);
                        b.extend((1..TALK_PAYLOAD).map(|k| (k as u16).wrapping_add(v.seq) as u8));
                    }
                    v.seq = v.seq.wrapping_add(1);
                    v.tx_packets += 1;
                    v.tx_bytes += b.len() as u64;
                    queue.push((Reliability::Unreliable, b));
                }
            }
        }
        for (rel, b) in queue {
            self.buf.clear();
            self.buf.extend_from_slice(&b);
            self.send_pz(rel);
        }
    }

    /// A SyncRadioData relayed to a voice player: logged as hex, for knox-voice-facts' decode.
    fn on_radio(&mut self, now: u64, body: &[u8]) {
        let me = self.online_id;
        let t = now - self.epoch_ms;
        let Some(v) = self.voice.as_mut() else { return };
        v.radio_in += 1;
        if let Some(o) = v.out.as_mut() {
            let line = format!("{} # listener={me} t={t}\n", crate::wire::hex(body));
            if o.write_all(line.as_bytes()).is_err() {
                v.write_errors += 1;
            }
        }
    }

    fn with_witness(mut self) -> Self {
        if self.cfg.witness.is_some() {
            self.witness = Some(Box::new(WitnessState {
                asm: crate::witness::Assembler::new(),
                out: None,
                round: 0,
                next_round_ms: None,
                next_retain_ms: 0,
                write_errors: 0,
            }));
        }
        self
    }

    /// Where a witness writes its lines (one per assembled chunk). No effect on other players.
    pub fn set_witness_out(&mut self, out: Box<dyn Write + Send>) {
        if let Some(w) = self.witness.as_mut() {
            w.out = Some(out);
        }
    }

    /// A witness's assembler (None for other players).
    pub fn witness(&self) -> Option<&crate::witness::Assembler> {
        self.witness.as_ref().map(|w| &w.asm)
    }

    /// Writes one line in the game load tester's log format, which ~/Knox Server/mmo_probe.sh
    /// greps (`connected as`, `received N chunks around (cx,cy)`, `owns N zombies of M known`).
    pub fn log(&mut self, level: &str, msg: &str) {
        if let Some(f) = self.log.as_mut() {
            let line = format!("{level:>5} : {} , [{:2}] > {msg}\n", clock_text(), self.cfg.index);
            let _ = f.write_all(line.as_bytes());
        }
    }

    fn close(&mut self, why: String) {
        if self.phase != Phase::Closed {
            self.want_disconnect = true;
            self.log("ERROR", &format!("Player {:3} disconnected: {why}", self.online_id));
            self.outcome = Some(why);
            self.set_phase(Phase::Closed);
        }
    }

    fn send_pz(&mut self, rel: Reliability) {
        if self.rx_log.is_some() {
            self.log_tx();
        }
        let code = match rel {
            Reliability::Unreliable => 0u8,
            Reliability::UnreliableSequenced => 1,
            Reliability::Reliable => 2,
            _ => 3,
        };
        self.outbox.push(code);
        self.outbox.extend_from_slice(&(self.buf.len() as u32).to_le_bytes());
        self.outbox.extend_from_slice(&self.buf);
    }

    /// As `send_pz(ReliableOrdered)`, on ordering channel 1 (NetTimedAction, as the real client).
    fn send_pz_ch1(&mut self) {
        if self.rx_log.is_some() {
            self.log_tx();
        }
        self.outbox.push(OUT_RELIABLE_ORDERED_CH1);
        self.outbox.extend_from_slice(&(self.buf.len() as u32).to_le_bytes());
        self.outbox.extend_from_slice(&self.buf);
    }

    pub(crate) fn on_event(&mut self, now: u64, e: Event<'_>) {
        match e {
            Event::Connected { .. } => {
                self.stats.raknet_connected_ms = Some(now - self.epoch_ms);
                self.log("LOG", &format!("Client connected to {}", self.server));
                self.request_voice_channel();
                let (u, p, v) = (self.cfg.username.clone(), self.cfg.password.clone(), self.cfg.version.clone());
                send::login(&mut self.buf, &u, &p, &v);
                self.send_pz(Reliability::ReliableOrdered);
                send::login_queue_request(&mut self.buf);
                self.send_pz(Reliability::ReliableOrdered);
                self.set_phase(Phase::LoggingIn);
            }
            Event::User(m) => {
                if m[0] != crate::raknet::id::USER_PACKET {
                    self.on_voice(now, m);
                } else if let Some((t, body)) = pz::split(m) {
                    self.stats.messages_in += 1;
                    self.stats.bytes_in += m.len() as u64;
                    self.stats.count(t);
                    if let Err(e) = self.on_packet(now, t, body) {
                        self.stats.decode_errors += 1;
                        if self.stats.decode_errors <= 3 {
                            self.log("ERROR", &format!("could not decode packet {t} ({} bytes): {e}", body.len()));
                        }
                    }
                    if self.phase == Phase::InWorld {
                        self.stats.pz_in_world += 1;
                        if let Some(l) = self.stats.last_pz_ms {
                            self.note_gap(now - l, now, false);
                        }
                        self.stats.last_pz_ms = Some(now);
                    }
                }
            }
            Event::Closed(r) => {
                let why = r.describe();
                self.close(why);
            }
        }
        if self.phase == Phase::Closed {
            self.end_gaps(now);
        }
    }

    fn note_gap(&mut self, gap: u64, now: u64, trailing: bool) {
        if gap > self.stats.longest_gap_ms {
            self.stats.longest_gap_ms = gap;
            self.stats.longest_gap_end_ms = now - self.epoch_ms;
            self.stats.longest_gap_clock = clock_text();
            self.stats.longest_gap_trailing = trailing;
            self.stats.longest_gap_unix_ms =
                std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0);
        }
    }

    /// Leaving the world: the silence since the last server packet counts as a gap too.
    pub(crate) fn end_gaps(&mut self, now: u64) {
        if let Some(l) = self.stats.last_pz_ms.take() {
            self.note_gap(now - l, now, true);
        }
    }

    /// `gap client=.. name=.. online_id=.. longest_s2c_gap_ms=.. ends_at=<UTC> ends_s=<s since
    /// start> trailing=yes|no pz_in_world=..` for a player that reached the world.
    pub fn gap_line(&self) -> Option<String> {
        self.stats.in_world_ms?;
        Some(format!(
            "gap client={} name={} online_id={} longest_s2c_gap_ms={} ends_at={} ends_s={:.3} trailing={} pz_in_world={}",
            self.cfg.index,
            self.cfg.username,
            self.online_id,
            self.stats.longest_gap_ms,
            if self.stats.longest_gap_clock.is_empty() { "-" } else { &self.stats.longest_gap_clock },
            self.stats.longest_gap_end_ms as f64 / 1000.0,
            if self.stats.longest_gap_trailing { "yes" } else { "no" },
            self.stats.pz_in_world
        ))
    }

    /// `--walk-states`: send State (87) at each start and stop of walking.
    pub fn set_walk_states(&mut self, on: bool) {
        self.walk_states = on;
    }

    /// `--stop-go W:S`: walk W ms, stand S ms, again and again.
    pub fn set_stop_go(&mut self, walk_ms: u64, stand_ms: u64) {
        self.stop_go = Some((walk_ms, stand_ms));
    }

    /// `states client=.. name=.. online_id=.. sent=.. rx=.. rx_walk=..`: States sent, and
    /// received about other players (all kinds; and the walk's two).
    pub fn states_line(&self) -> String {
        format!(
            "states client={} name={} online_id={} sent={} rx={} rx_walk={}",
            self.cfg.index, self.cfg.username, self.online_id, self.states_sent, self.states_rx, self.states_rx_walk
        )
    }

    /// The walk's States at a change between walking and standing (`--walk-states`).
    fn walk_state_tick(&mut self) {
        let was = self.was_moving.replace(self.moving);
        let (x, y, z, me) = (self.x, self.y, self.z, self.online_id);
        let params = [("sprint", false), ("run", false)];
        match (was, self.moving) {
            (None | Some(false), true) => {
                send::state(&mut self.buf, x, y, z, me, send::MOVEMENT_STATE, &params, send::STAGE_ENTER);
                self.send_pz(Reliability::ReliableOrdered);
                self.states_sent += 1;
            }
            (Some(true), false) => {
                send::state(&mut self.buf, x, y, z, me, send::MOVEMENT_STATE, &params, send::STAGE_EXIT);
                self.send_pz(Reliability::ReliableOrdered);
                send::state(&mut self.buf, x, y, z, me, send::IDLE_STATE, &[], send::STAGE_ENTER);
                self.send_pz(Reliability::ReliableOrdered);
                self.states_sent += 2;
            }
            _ => {}
        }
    }

    /// `--queue-done-after-load`: LoginQueueDone at the end of the load, as the real client.
    pub fn set_queue_done_after_load(&mut self, on: bool) {
        self.queue_done_after_load = on;
    }

    /// LoginQueueDone with the load's time (the real client: ms since its loading began).
    fn send_queue_done(&mut self, now: u64, admitted_at: u64) {
        let ms = now.saturating_sub(admitted_at);
        send::login_queue_done(&mut self.buf, ms as i64);
        self.send_pz(Reliability::ReliableOrdered);
        self.queue_done_pending = None;
        self.queue_done_after_ms = Some(ms);
    }

    /// `--equip-every-s S`: change what this player holds every S seconds (0: never).
    pub fn set_equip_every_ms(&mut self, ms: u64) {
        self.equip_every_ms = ms;
    }

    /// `--rx-log DIR`: opens DIR/rx-<client index>.log and writes its header line,
    /// `# client=<index> name=<name> fields=unix_ms run_ms type who own len detail`.
    pub fn set_rx_log_dir(&mut self, dir: &std::path::Path) -> std::io::Result<()> {
        std::fs::create_dir_all(dir)?;
        let path = dir.join(format!("rx-{}.log", self.cfg.index));
        let mut w = std::io::BufWriter::new(std::fs::File::create(&path)?);
        writeln!(w, "# client={} name={} fields=unix_ms run_ms type who own len detail", self.cfg.index, self.cfg.username)?;
        self.rx_log = Some((path, w));
        Ok(())
    }

    /// One received Equip, State, SyncClothing or SyncVisuals:
    /// `<unix_ms> <ms since start> <Type> who=<sender's online id> own=<1 if this player's own>
    /// len=<body bytes> <detail>`; detail: Equip `status=` (0 nothing, 1 an item, 2 the same as
    /// the primary), State `state=<class, last part> stage=<n>` when it reads, else `-`. The
    /// online id is read where the sitting's bodies hold it (offset 0; a State's at 12).
    /// A ChatMessageToPlayer: `Chat who=-1 own=<1 if this player is the author> len=<n>
    /// chat=<type> id=<chat id> author=<name> text=<text>` (the message names its author, not
    /// an online id; the judge maps authors to online ids from the actors' `tx:Chat` lines).
    fn log_rx(&mut self, now: u64, t: u16, b: &[u8]) {
        if t == pid::CHAT_MESSAGE_TO_PLAYER {
            let detail = self.chat_detail(b);
            let own = recv::chat_message(b).is_ok_and(|(_, author, _)| author == self.cfg.username) as u8;
            self.write_log_line(now, &format!("Chat who=-1 own={own} len={} {detail}", b.len()));
            return;
        }
        let at = |o: usize| b.get(o..o + 2).map(|x| i16::from_be_bytes([x[0], x[1]]));
        let (kind, who) = match t {
            pid::EQUIP => ("Equip", at(0)),
            pid::STATE => ("State", at(12)),
            pid::SYNC_CLOTHING => ("SyncClothing", at(0)),
            pid::SYNC_VISUALS => ("SyncVisuals", at(0)),
            _ => return,
        };
        let detail = match t {
            pid::EQUIP => b.get(2).map(|s| format!("status={s}")),
            pid::STATE => state_detail(b),
            _ => None,
        }
        .unwrap_or_else(|| "-".into());
        let own = (self.phase == Phase::InWorld && who == Some(self.online_id)) as u8;
        let who = who.map(|w| w.to_string()).unwrap_or_else(|| "?".into());
        self.write_log_line(now, &format!("{kind} who={who} own={own} len={} {detail}", b.len()));
    }

    /// `<unix_ms> <ms since start> <rest>` into the rx log.
    fn write_log_line(&mut self, now: u64, rest: &str) {
        let unix = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
        let run_ms = now.saturating_sub(self.epoch_ms);
        if let Some((_, w)) = self.rx_log.as_mut() {
            if writeln!(w, "{unix} {run_ms} {rest}").is_err() {
                self.rx_log_write_errors += 1;
            } else {
                self.rx_log_lines += 1;
            }
        }
    }

    /// A chat message's detail for the rx log, last on its line (the text may hold spaces):
    /// `chat=<the chat's type, by this player's PlayerJoinChat; ? when unknown> id=<chat id>
    /// author=<name> text=<text>`.
    fn chat_detail(&self, b: &[u8]) -> String {
        match recv::chat_message(b) {
            Ok((id, author, text)) => {
                let chat = self.chats.iter().find(|c| c.1 == id).map(|c| send::chat_type_name(c.0)).unwrap_or_else(|| "?".into());
                format!("chat={chat} id={id} author={author} text={text}")
            }
            Err(_) => "-".into(),
        }
    }

    /// `--chat-every-s S`: one chat message every S seconds.
    pub fn set_chat_every_ms(&mut self, ms: u64) {
        self.chat_every_ms = ms;
    }

    /// One chat message when due, say and general by turns (say first; the first one period
    /// in), as the real client's `ChatManager.sendMessageToChat`: the chat's id from the
    /// server, the account's username as author, the text `<username> <seq>`.
    fn chat_tick(&mut self, now: u64) {
        if self.next_chat_ms == 0 {
            self.next_chat_ms = now + self.chat_every_ms;
            return;
        }
        if now < self.next_chat_ms {
            return;
        }
        self.next_chat_ms = now + self.chat_every_ms;
        let ty = if self.chat_seq.is_multiple_of(2) { send::CHAT_SAY } else { send::CHAT_GENERAL };
        let text = format!("{} {}", self.cfg.username, self.chat_seq);
        self.chat_seq += 1;
        let Some(&(_, id)) = self.chats.iter().find(|c| c.0 == ty) else {
            self.chat_no_chat += 1;
            return;
        };
        let author = self.cfg.username.clone();
        send::chat_message(&mut self.buf, id, &author, &text, ty == send::CHAT_GENERAL);
        self.send_pz(Reliability::Reliable);
        if ty == send::CHAT_GENERAL {
            self.chat_sent_general += 1;
        } else {
            self.chat_sent_say += 1;
        }
    }

    /// `chat client= name= online_id= chats=<type:id,...> sent_say= sent_general= no_chat= rx=`.
    pub fn chat_line(&self) -> String {
        let chats: Vec<String> = self.chats.iter().map(|(t, id)| format!("{}:{id}", send::chat_type_name(*t))).collect();
        format!(
            "chat client={} name={} online_id={} chats={} sent_say={} sent_general={} no_chat={} rx={}",
            self.cfg.index,
            self.cfg.username,
            self.online_id,
            if chats.is_empty() { "-".into() } else { chats.join(",") },
            self.chat_sent_say,
            self.chat_sent_general,
            self.chat_no_chat,
            self.chat_rx
        )
    }

    /// A send that the floor-2 judge counts, in the rx log (`--rx-log`), as the actor's own
    /// second check: `<unix_ms> <ms since start> tx:<Type> who=<own online id> own=1
    /// len=<body bytes> <detail>`; Equip `primary=<id>`, State `state= stage=`, NetTimedAction
    /// `action=<Lua type> id=<action id>`. Other sends are not logged.
    fn log_tx(&mut self) {
        let Some((t, b)) = crate::pz::split(&self.buf) else { return };
        if t == pid::CHAT_MESSAGE_FROM_PLAYER {
            let line = format!("tx:Chat who={} own=1 len={} {}", self.online_id, b.len(), self.chat_detail(b));
            self.write_log_line(self.last_now, &line);
            return;
        }
        let detail = match t {
            pid::EQUIP => b.get(2..6).map(|x| format!("primary={}", i32::from_be_bytes([x[0], x[1], x[2], x[3]]))),
            pid::STATE => state_detail(b),
            pid::NET_TIMED_ACTION => recv::action_request(b).ok().map(|(aid, class, _, item)| format!("action={class} id={aid} item={item}")),
            _ => return,
        }
        .unwrap_or_else(|| "-".into());
        let kind = match t {
            pid::EQUIP => "tx:Equip",
            pid::STATE => "tx:State",
            _ => "tx:NetTimedAction",
        };
        let line = format!("{kind} who={} own=1 len={} {detail}", self.online_id, b.len());
        self.write_log_line(self.last_now, &line);
    }

    /// At the end: the rx log flushed and closed; `rx_log client= name= online_id= lines=
    /// write_errors= clothing= visuals= file=`. None without `--rx-log`; once.
    pub fn finish_rx_log(&mut self) -> Option<String> {
        let (path, mut w) = self.rx_log.take()?;
        if w.flush().is_err() {
            self.rx_log_write_errors += 1;
        }
        Some(format!(
            "rx_log client={} name={} online_id={} lines={} write_errors={} clothing={} visuals={} file={}",
            self.cfg.index,
            self.cfg.username,
            self.online_id,
            self.rx_log_lines,
            self.rx_log_write_errors,
            self.rx_clothing,
            self.rx_visuals,
            path.display()
        ))
    }

    /// `--equip-item-every-s S`: a timed action on one of this player's items every S seconds.
    pub fn set_equip_item_every_ms(&mut self, ms: u64) {
        self.item_every_ms = ms;
    }

    /// `--dressed`: create the character in the real client's outfit.
    pub fn set_dressed(&mut self, on: bool) {
        self.dressed = on;
    }

    /// `--clothes-every-s S`: a clothing action on one of the worn items every S seconds.
    pub fn set_clothes_every_ms(&mut self, ms: u64) {
        self.clothes_every_ms = ms;
    }

    /// One timed action when due and none is in flight (one at a time, as the real client):
    /// on the hand, equip the next item, then unequip it; on clothes, take the next worn item
    /// off, then put it back on. The hand goes first when both are due. An action with no Done
    /// after `ACTION_TIMEOUT_MS` is given up (counted), so a server that never answers does not
    /// stop the cycle.
    fn item_tick(&mut self, now: u64) {
        if let Some((.., at)) = self.action {
            if now < at + ACTION_TIMEOUT_MS {
                return;
            }
            self.actions_timed_out += 1;
            self.action = None;
        }
        // The first action of each kind one period in.
        for (every, next) in [(self.item_every_ms, &mut self.next_item_ms), (self.clothes_every_ms, &mut self.next_clothes_ms)] {
            if every > 0 && *next == 0 {
                *next = now + every;
            }
        }
        let hand: Vec<i32> = self.items[self.worn.len().min(self.items.len())..].to_vec();
        let (item, kind) = if self.item_every_ms > 0 && now >= self.next_item_ms && !hand.is_empty() {
            self.next_item_ms = now + self.item_every_ms;
            let k = if self.item_cycle.is_multiple_of(2) { ActKind::Equip } else { ActKind::Unequip };
            let item = hand[(self.item_cycle / 2) as usize % hand.len()];
            self.item_cycle += 1;
            (item, k)
        } else if self.clothes_every_ms > 0 && now >= self.next_clothes_ms && !self.worn.is_empty() {
            self.next_clothes_ms = now + self.clothes_every_ms;
            let k = if self.clothes_cycle.is_multiple_of(2) { ActKind::Undress } else { ActKind::Dress };
            let item = self.worn[(self.clothes_cycle / 2) as usize % self.worn.len()];
            self.clothes_cycle += 1;
            self.clothes_sent += 1;
            (item, k)
        } else {
            return;
        };
        self.action_id = self.action_id.wrapping_add(1);
        match kind {
            ActKind::Equip => send::equip_weapon_action(&mut self.buf, self.action_id, self.online_id, item),
            ActKind::Unequip | ActKind::Undress => send::unequip_action(&mut self.buf, self.action_id, self.online_id, item),
            ActKind::Dress => send::wear_clothing_action(&mut self.buf, self.action_id, self.online_id, item),
        }
        self.send_pz_ch1();
        self.actions_sent += 1;
        self.action = Some((self.action_id, item, kind, now));
    }

    /// `items client=.. name=.. online_id=.. items=.. sent=.. accepted=.. done=.. rejected=..
    /// timed_out=.. stray=.. equip_sent=.. rx_own=..`: the timed actions on items and what came
    /// of them (`equip_sent`: the client's own Equip after each Done; `rx_own`: Equip the server
    /// sent about this player).
    pub fn items_line(&self) -> String {
        format!(
            "items client={} name={} online_id={} items={} sent={} accepted={} done={} rejected={} timed_out={} stray={} equip_sent={} rx_own={} worn={} clothes_sent={} clothes_done={}",
            self.cfg.index,
            self.cfg.username,
            self.online_id,
            self.items.len(),
            self.actions_sent,
            self.actions_accepted,
            self.actions_done,
            self.actions_rejected,
            self.actions_timed_out,
            self.actions_stray,
            self.equip_sent,
            self.equip_rx_own,
            self.worn.len(),
            self.clothes_sent,
            self.clothes_done
        )
    }

    /// `equip client=.. name=.. online_id=.. bare_hands_id=.. sent=.. rx=.. rx_item=..
    /// rx_nothing=..`: Equip sent, and received about other players (with an item, with nothing).
    pub fn equip_line(&self) -> String {
        format!(
            "equip client={} name={} online_id={} bare_hands_id={} sent={} rx={} rx_item={} rx_nothing={}",
            self.cfg.index,
            self.cfg.username,
            self.online_id,
            self.bare_hands_id.map(|v| v.to_string()).unwrap_or_else(|| "-".into()),
            self.equip_sent,
            self.equip_rx,
            self.equip_rx_item,
            self.equip_rx_nothing
        )
    }

    /// knox-server's form of the same measure, one line for every player:
    /// `silence <name> <longest_ms> <at_unix_ms>`, the longest wall time between two server PZ
    /// packets in the world (or from the last one to leaving it), counted from the first one, and
    /// when it ended; `silence <name> never-heard -` for a player that got none in the world.
    pub fn silence_line(&self) -> String {
        if self.stats.pz_in_world == 0 {
            format!("silence {} never-heard -", self.cfg.username)
        } else {
            format!("silence {} {} {}", self.cfg.username, self.stats.longest_gap_ms, self.stats.longest_gap_unix_ms)
        }
    }

    pub(crate) fn on_packet(&mut self, now: u64, t: u16, b: &[u8]) -> crate::wire::WResult<()> {
        self.last_now = now;
        if self.rx_log.is_some() {
            self.log_rx(now, t, b);
        }
        match t {
            pid::LOGIN_QUEUE_REQUEST => {
                let q = recv::login_queue(b)?;
                match q.kind {
                    recv::QUEUE_CONNECTION_IMMEDIATE if matches!(self.phase, Phase::LoggingIn | Phase::Queued) => {
                        if self.queue_done_after_load {
                            self.queue_done_pending = Some(now);
                        } else {
                            send::login_queue_done(&mut self.buf, 100);
                            self.send_pz(Reliability::ReliableOrdered);
                            self.queue_done_after_ms = Some(0);
                        }
                        send::load_player_profile(&mut self.buf);
                        self.send_pz(Reliability::ReliableOrdered);
                        self.set_phase(Phase::LoadingProfile);
                    }
                    recv::QUEUE_PLACE_IN_QUEUE => {
                        self.set_phase(Phase::Queued);
                        self.queue_place_max = self.queue_place_max.max(q.place.unwrap_or(0) as i32);
                        self.log("INFO", &format!("Player {:3} is number {} in the login queue", self.online_id, q.place.unwrap_or(0)));
                    }
                    _ => {}
                }
            }
            pid::LOAD_PLAYER_PROFILE => {
                let p = recv::load_player_profile(b)?;
                if p.exists {
                    self.log("INFO", &format!(
                        "Character of \"{}\" is at ({},{},{}){}",
                        self.cfg.username, p.x as i32, p.y as i32, p.z as i32, if p.dead { ", dead" } else { "" }
                    ));
                }
                if p.exists && !p.dead {
                    self.x = p.x;
                    self.y = p.y;
                    self.z = p.z;
                    send::player_connect(&mut self.buf, self.cfg.chunk_grid as u8, false);
                    self.send_pz(Reliability::ReliableOrdered);
                    self.set_phase(Phase::Joining);
                } else if !self.created {
                    self.log("INFO", &format!("Creating a character for \"{}\"", self.cfg.username));
                    let name = self.cfg.username.clone();
                    let worn: &[crate::pz::character::Worn] = if self.dressed { &crate::pz::character::SITTING_OUTFIT } else { &[] };
                    crate::pz::character::create_player(&mut self.buf, self.cfg.index, &name, worn);
                    self.send_pz(Reliability::ReliableOrdered);
                    self.created = true;
                    self.set_phase(Phase::Creating);
                } else {
                    self.close(format!("character of \"{}\" was not created", self.cfg.username));
                }
            }
            pid::CREATE_PLAYER => {
                if self.phase == Phase::Creating {
                    self.items = recv::player_items(b);
                    if self.dressed && self.items.len() >= crate::pz::character::SITTING_OUTFIT.len() {
                        self.worn = self.items[..crate::pz::character::SITTING_OUTFIT.len()].to_vec();
                    }
                    send::load_player_profile(&mut self.buf);
                    self.send_pz(Reliability::ReliableOrdered);
                    self.set_phase(Phase::LoadingProfile);
                }
            }
            pid::CONNECTED_PLAYER => {
                if let Some(c) = recv::connected_player(b)? {
                    if self.phase != Phase::Joining {
                        return Ok(());
                    }
                    self.online_id = c.online_id;
                    self.bare_hands_id = Some(c.bare_hands_id);
                    if c.x != 0.0 || c.y != 0.0 {
                        self.x = c.x;
                        self.y = c.y;
                        self.z = c.z;
                    }
                    self.set_phase(Phase::InWorld);
                    self.stats.in_world_ms = Some(now - self.epoch_ms);
                    self.log("INFO", &format!("Player {:3} connected as \"{}\"", self.online_id, self.cfg.username));
                    self.log("INFO", &format!(
                        "Player {:3} connect in {:.3}s",
                        self.online_id,
                        (now - self.epoch_ms) as f64 / 1000.0
                    ));
                    send::iso_region_full_update(&mut self.buf);
                    self.send_pz(Reliability::ReliableOrdered);
                    self.origin = (self.x, self.y);
                    self.walk_start_ms = now;
                    self.next_update_ms = now;
                    self.next_timesync_ms = now;
                    self.chunks.follow(self.x, self.y);
                }
            }
            pid::EXTRA_INFO => self.on_extra_info(b)?,
            pid::ACCESS_DENIED => {
                let why = recv::access_denied(b)?.to_string();
                self.log("ERROR", &format!("Access denied: {why}"));
                self.close(format!("access denied: {why}"));
            }
            pid::KICKED => {
                let (d, why) = recv::kicked(b)?;
                let s = format!("kicked: {d} {why}");
                self.log("ERROR", &format!("Client kicked. Reason: {d} {why}"));
                self.close(s);
            }
            pid::TELEPORT => {
                let (who, x, y, z) = recv::teleport(b)?;
                if who == self.online_id {
                    self.x = x;
                    self.y = y;
                    self.z = z;
                    self.arrived = false;
                    self.origin = (x, y);
                    self.walk_start_ms = now;
                    self.chunks.follow(x, y);
                }
            }
            pid::SENT_CHUNK => {
                let p = recv::sent_chunk(b)?;
                self.stats.chunk_parts += 1;
                if let Some(w) = self.witness.as_mut() {
                    let pos = self.chunks.request_pos(p.request);
                    if let Some(rec) = w.asm.on_part(pos, &p, b.get(24..).unwrap_or(&[])) {
                        let l = crate::witness::line(&clock_text(), now - self.epoch_ms, self.cfg.index, w.round, &rec);
                        if let Some(o) = w.out.as_mut()
                            && o.write_all(l.as_bytes()).is_err() {
                                w.write_errors += 1;
                            }
                    }
                }
                if self.chunks.on_part(&p) {
                    self.stats.chunks_received += 1;
                }
            }
            pid::NOT_REQUIRED_IN_ZIP => {
                let ch = &mut self.chunks;
                recv::not_required(b, |r| ch.on_not_required(r))?;
            }
            pid::CHUNK_NOT_READY => {
                let ch = &mut self.chunks;
                recv::chunk_not_ready(b, |r| ch.on_not_ready(r))?;
            }
            pid::ZOMBIE_LIST => {
                let zs = &mut self.zombies;
                zs.owned.clear();
                recv::id_list(b, |id| zs.owned.push(id))?;
                zs.owned.sort_unstable();
                zs.owned.dedup();
                zs.unknown.clear();
                for &id in &zs.owned {
                    if !zs.known.contains_key(&id) {
                        zs.unknown.push(id);
                    }
                }
                if zs.last_logged_owned != Some(zs.owned.len()) {
                    zs.last_logged_owned = Some(zs.owned.len());
                    let (o, k) = (zs.owned.len(), zs.known.len());
                    self.log("INFO", &format!("Player {:3} owns {o} zombies of {k} known", self.online_id));
                }
                if self.cfg.zombies == ZombieMode::Echo && !self.zombies.unknown.is_empty() {
                    let ids = std::mem::take(&mut self.zombies.unknown);
                    send::zombie_request(&mut self.buf, &ids[..ids.len().min(1000)]);
                    self.send_pz(Reliability::ReliableOrdered);
                    self.zombies.unknown = ids;
                }
            }
            pid::ZOMBIE_SYNC_UNRELIABLE | pid::ZOMBIE_SYNC_RELIABLE => {
                let zs = &mut self.zombies;
                recv::zombie_sync(b, |z| {
                    if zs.known.len() < KNOWN_ZOMBIE_CAP || zs.known.contains_key(&z.id) {
                        zs.known.insert(z.id, *z);
                    }
                })?;
            }
            pid::ZOMBIE_DELETE_ON_CLIENT => {
                let zs = &mut self.zombies;
                recv::id_list(b, |id| {
                    zs.known.remove(&id);
                })?;
            }
            pid::PLAYER_UPDATE_RELIABLE | pid::PLAYER_UPDATE_UNRELIABLE => {
                self.stats.other_player_updates += 1;
            }
            pid::SYNC_RADIO_DATA => self.on_radio(now, b),
            pid::STATE => {
                self.states_rx += 1;
                if let Ok((_, class, _, _)) = recv::state(b)
                    && (class == send::MOVEMENT_STATE || class == send::IDLE_STATE)
                {
                    self.states_rx_walk += 1;
                }
            }
            pid::EQUIP => {
                let (who, status) = recv::equip(b)?;
                if who == self.online_id && self.phase == Phase::InWorld {
                    self.equip_rx_own += 1;
                    return Ok(());
                }
                self.equip_rx += 1;
                match status {
                    0 => self.equip_rx_nothing += 1,
                    _ => self.equip_rx_item += 1,
                }
            }
            pid::SYNC_CLOTHING => self.rx_clothing += 1,
            pid::PLAYER_JOIN_CHAT => {
                let (ty, id) = recv::join_chat(b)?;
                self.chats.retain(|c| c.0 != ty);
                self.chats.push((ty, id));
            }
            pid::CHAT_MESSAGE_TO_PLAYER => {
                recv::chat_message(b)?;
                self.chat_rx += 1;
            }
            pid::SYNC_VISUALS => self.rx_visuals += 1,
            pid::NET_TIMED_ACTION => {
                let (aid, state, _who, _duration) = recv::action_reply(b)?;
                match self.action {
                    Some((id, item, kind, _)) if id == aid => match state {
                        send::ACTION_ACCEPT => self.actions_accepted += 1,
                        send::ACTION_DONE => {
                            // The real client's own Equip follows its action's end (the sitting:
                            // 18 ms after the server's Done): the item after an equip, nothing
                            // after an unequip, its hands as they are after taking clothes off;
                            // none after putting clothes on.
                            self.actions_done += 1;
                            self.action = None;
                            match kind {
                                ActKind::Equip => self.held = Some(item),
                                ActKind::Unequip => self.held = None,
                                ActKind::Undress | ActKind::Dress => self.clothes_done += 1,
                            }
                            if kind != ActKind::Dress {
                                send::equip(&mut self.buf, self.held.unwrap_or(-1), -1);
                                self.send_pz(Reliability::ReliableOrdered);
                                self.equip_sent += 1;
                            }
                        }
                        _ => {
                            self.actions_rejected += 1;
                            self.action = None;
                        }
                    },
                    _ => self.actions_stray += 1,
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// ExtraInfo for this player carries its role; with TeleportToCoordinates (capability 10)
    /// the player moves to the layout's requested spawn, as the game's load tester does.
    fn on_extra_info(&mut self, b: &[u8]) -> crate::wire::WResult<()> {
        let mut r = crate::wire::Reader::new(b);
        if r.i16be()? != self.online_id || self.teleported {
            return Ok(());
        }
        let role = pz::read_utf(&mut r)?.to_string();
        pz::read_utf(&mut r)?;
        r.skip(16 + 4)?;
        let n = r.u8()?;
        let caps = r.take(n as usize)?;
        self.can_teleport = caps.contains(&10);
        self.teleported = true;
        match (self.can_teleport, self.cfg.requested_spawn) {
            (true, Some((x, y))) => {
                self.log("INFO", &format!("Player {:3} as \"{role}\" teleports to ({},{})", self.online_id, x as i32, y as i32));
                pz::begin(&mut self.buf, pid::TELEPORT);
                use crate::wire::Put;
                self.buf.put_i16be(self.online_id);
                self.buf.put_f32be(x);
                self.buf.put_f32be(y);
                self.buf.put_f32be(self.z);
                self.send_pz(Reliability::ReliableOrdered);
            }
            _ => {
                self.log("INFO", &format!(
                    "Player {:3} as \"{role}\" cannot teleport, moves the scenario to ({},{})",
                    self.online_id, self.x as i32, self.y as i32
                ));
            }
        }
        Ok(())
    }

    /// Position on the scripted path at `now`.
    fn walk(&mut self, now: u64) {
        let mut el = now - self.walk_start_ms;
        let mut standing = false;
        if let Some((w, st)) = self.stop_go {
            // The path's clock runs only in the walking part of each cycle.
            let (k, ph) = (el / (w + st), el % (w + st));
            standing = ph >= w;
            el = k * w + ph.min(w);
        }
        let t = el as f32 / 1000.0;
        let (ox, oy) = self.origin;
        let v = self.cfg.speed;
        match self.cfg.path {
            Path::Still => self.moving = false,
            Path::Circle { radius } if radius > 0.0 => {
                // The spawn point lies on the circle, so the walk starts without a jump.
                let a0 = self.cfg.phase;
                let (cx, cy) = (ox - radius * a0.cos(), oy - radius * a0.sin());
                let a = a0 + v * t / radius;
                self.x = cx + radius * a.cos();
                self.y = cy + radius * a.sin();
                self.dir = a + std::f32::consts::FRAC_PI_2;
                self.moving = true;
            }
            Path::Line { length } if length > 0.0 => {
                let (dx, dy) = (self.cfg.phase.cos(), self.cfg.phase.sin());
                let s = (v * t) % (2.0 * length);
                let along = if s <= length { s } else { 2.0 * length - s };
                self.x = ox + dx * along;
                self.y = oy + dy * along;
                self.dir = if s <= length { self.cfg.phase } else { self.cfg.phase + std::f32::consts::PI };
                self.moving = true;
            }
            Path::Goto { x, y } => {
                let (dx, dy) = (x - ox, y - oy);
                let d = (dx * dx + dy * dy).sqrt();
                let s = (v * t).min(d);
                if s >= d {
                    (self.x, self.y) = (x, y);
                } else {
                    self.x = ox + dx / d * s;
                    self.y = oy + dy / d * s;
                }
                if d > 0.0 {
                    self.dir = dy.atan2(dx);
                }
                self.moving = s < d;
                if !self.moving && !self.arrived {
                    self.arrived = true;
                    self.log("INFO", &format!("Player {:3} reached ({x},{y})", self.online_id));
                    if let Some(v) = self.voice.as_mut() {
                        v.arrived_at.get_or_insert(now);
                    }
                }
            }
            _ => self.moving = false,
        }
        if standing {
            self.moving = false;
        }
    }

    pub(crate) fn in_world_tick(&mut self, now: u64) {
        self.last_now = now;
        self.walk(now);
        if self.walk_states {
            self.walk_state_tick();
        }
        if now >= self.next_update_ms {
            self.next_update_ms = now + self.cfg.update_ms;
            let pose = crate::pz::character::Pose {
                x: self.x,
                y: self.y,
                z: self.z,
                dir: self.dir,
                moving: self.moving,
                speed: self.cfg.speed,
            };
            crate::pz::character::player_update(&mut self.buf, &pose, PREDICT_MS);
            self.send_pz(Reliability::ReliableOrdered);
            self.stats.updates_sent += 1;
        }
        if now >= self.next_timesync_ms {
            self.next_timesync_ms = now + 10_000;
            send::time_sync(&mut self.buf, (now as i64) * 1_000_000);
            self.send_pz(Reliability::ReliableOrdered);
            // Voice off: the game's load tester sends RakVoice.GetMaxDistance() = 0 here
            // (real-server capture 1; notes/client-packets.md section 12 had it unverified).
            if self.voice.is_none() {
                send::sync_radio_data(&mut self.buf, 0, self.x, self.y);
                self.send_pz(Reliability::ReliableOrdered);
            }
        }
        if self.voice.is_some() {
            self.voice_tick(now);
        }
        if self.equip_every_ms > 0 && now >= self.next_equip_ms {
            if self.next_equip_ms == 0 {
                self.next_equip_ms = now + self.equip_every_ms; // the first change one period in
            } else if let Some(hands) = self.bare_hands_id {
                self.next_equip_ms = now + self.equip_every_ms;
                self.holding = !self.holding;
                send::equip(&mut self.buf, if self.holding { hands } else { -1 }, -1);
                self.send_pz(Reliability::ReliableOrdered);
                self.equip_sent += 1;
            }
        }
        if self.item_every_ms > 0 || self.clothes_every_ms > 0 {
            self.item_tick(now);
        }
        if self.chat_every_ms > 0 {
            self.chat_tick(now);
        }
        if now >= self.next_chunks_ms {
            self.next_chunks_ms = now + 1000 / 60;
            self.chunks.follow(self.x, self.y);
            let (x, y) = (self.x, self.y);
            if self.chunks.flush_cancels(&mut self.buf) {
                self.send_pz(Reliability::ReliableOrdered);
            }
            if self.chunks.flush_requests(x, y, &mut self.buf) {
                self.stats.chunk_requests += 1;
                self.send_pz(Reliability::ReliableOrdered);
            }
            let area = self.chunks.area_done();
            if let Some(at) = self.queue_done_pending {
                let in_world_for = self.stats.in_world_ms.map(|w| (now - self.epoch_ms).saturating_sub(w));
                if area.is_some() || in_world_for.is_some_and(|w| w >= QUEUE_DONE_FALLBACK_MS) {
                    self.send_queue_done(now, at);
                }
            }
            if let Some((n, cx, cy)) = area {
                self.log("INFO", &format!("Player {:3} received {n} chunks around ({cx},{cy})", self.online_id));
                if let (Some(w), Some(s)) = (self.witness.as_mut(), self.cfg.witness)
                    && s.every_ms > 0 {
                        w.next_round_ms = Some(now + s.every_ms);
                    }
            }
            self.witness_tick(now);
        }
        if now >= self.next_objstate_ms {
            self.next_objstate_ms = now + 100;
            if self.chunks.flush_object_states(&mut self.buf) {
                self.send_pz(Reliability::ReliableOrdered);
            }
        }
        if self.cfg.zombies == ZombieMode::Echo && now >= self.next_zombies_ms {
            self.next_zombies_ms = now + 100;
            self.send_zombies();
        }
    }

    /// A witness's re-downloads, and freeing the buffers of cancelled requests.
    fn witness_tick(&mut self, now: u64) {
        let Some(w) = self.witness.as_mut() else { return };
        if now >= w.next_retain_ms {
            w.next_retain_ms = now + 250;
            let ch = &self.chunks;
            w.asm.retain(|r| ch.is_outstanding(r));
        }
        if w.next_round_ms.is_some_and(|t| now >= t) {
            w.next_round_ms = None;
            w.round += 1;
            let round = w.round;
            self.chunks.reload_area();
            self.log("INFO", &format!("Player {:3} witness round {round}: requesting the whole area again", self.online_id));
        }
    }

    fn send_zombies(&mut self) {
        let zs = &mut self.zombies;
        // Forget far zombies (the load tester drops them past 100 tiles).
        let (x, y) = (self.x, self.y);
        if zs.known.len() > 64 {
            zs.known.retain(|_, z| (z.x - x).powi(2) + (z.y - y).powi(2) < 100.0 * 100.0);
        }
        let mut owned_known = std::mem::take(&mut self.scratch_ids);
        owned_known.clear();
        owned_known.extend(zs.owned.iter().copied().filter(|id| zs.known.contains_key(id)));
        if owned_known.is_empty() {
            self.scratch_ids = owned_known;
            return;
        }
        let start = zs.cursor % owned_known.len();
        let take = owned_known.len().min(ZOMBIES_PER_PACKET);
        let known = &zs.known;
        let mut it = (0..take).map(|k| known[&owned_known[(start + k) % owned_known.len()]]);
        let n = send::zombie_simulation(&mut self.buf, &mut it);
        zs.cursor = start + take;
        self.scratch_ids = owned_known;
        self.send_pz(Reliability::UnreliableSequenced);
        self.stats.zombie_packets_sent += 1;
        self.stats.zombies_sent += n as u64;
    }

    /// Gives up a login stuck outside the queue for LOGIN_TIMEOUT_MS after RakNet connected.
    pub(crate) fn check_login_timeout(&mut self, now: u64) {
        let Some(t) = self.stats.raknet_connected_ms else { return };
        if self.phase == Phase::Queued {
            self.queued_ms_total += now.saturating_sub(self.last_check_ms.max(self.epoch_ms));
        }
        self.last_check_ms = now;
        let waited = (now - self.epoch_ms).saturating_sub(t).saturating_sub(self.queued_ms_total);
        if waited > LOGIN_TIMEOUT_MS && !matches!(self.phase, Phase::Queued | Phase::InWorld | Phase::Closed) {
            let phase = PHASE_NAMES[self.phase as usize];
            self.close(format!("login timed out in phase {phase} after {} s", waited / 1000));
        }
    }

    /// For the offline replay (src/replay.rs): marks the start of the connection.
    pub(crate) fn set_epoch(&mut self, now: u64) {
        self.epoch_ms = now;
    }

    /// For the offline replay: hands over and clears what the player queued to send.
    pub(crate) fn drain_outbox(&mut self, mut f: impl FnMut(u8, &[u8])) {
        let ob = std::mem::take(&mut self.outbox);
        let mut p = 0;
        while p + 5 <= ob.len() {
            let n = u32::from_le_bytes(ob[p + 1..p + 5].try_into().unwrap()) as usize;
            f(ob[p], &ob[p + 5..p + 5 + n]);
            p += 5 + n;
        }
        self.outbox = ob;
        self.outbox.clear();
    }

    pub fn heap_bytes(&self) -> usize {
        self.outbox.capacity()
            + self.scratch_ids.capacity() * 2
            + self.chunks.heap_bytes()
            + self.zombies.heap_bytes()
            + self.buf.capacity()
            + self.stats.by_type.capacity() * 8
            + self.cfg.username.capacity()
            + self.cfg.password.capacity()
            + self.cfg.version.capacity()
            + self.witness.as_ref().map(|w| std::mem::size_of::<WitnessState>() + w.asm.heap_bytes()).unwrap_or(0)
    }

    pub fn summary(&self, resends: u64, raknet_decode_errors: u64) -> String {
        let mut types = self.stats.by_type.clone();
        types.sort_by_key(|t| std::cmp::Reverse(t.1));
        let types: Vec<String> = types.iter().take(16).map(|(t, n)| format!("{t}:{n}")).collect();
        format!(
            "Player {:3} summary: name={} phase={:?} raknet_ms={} in_world_ms={} msgs_in={} bytes_in={} updates_sent={} chunks={} owned={} known={} zombies_sent={} other_player_updates={} resends={} decode_errors={} outcome={} types(id:count)={}",
            self.online_id,
            self.cfg.username,
            self.phase,
            self.stats.raknet_connected_ms.map(|v| v.to_string()).unwrap_or("-".into()),
            self.stats.in_world_ms.map(|v| v.to_string()).unwrap_or("-".into()),
            self.stats.messages_in,
            self.stats.bytes_in,
            self.stats.updates_sent,
            self.stats.chunks_received,
            self.zombies.owned(),
            self.zombies.known(),
            self.stats.zombies_sent,
            self.stats.other_player_updates,
            resends,
            self.stats.decode_errors + raknet_decode_errors,
            self.outcome.as_deref().unwrap_or("running"),
            types.join(",")
        ) + &match self.witness.as_ref() {
            Some(w) => format!(
                " witness: rounds={} chunks_hashed={} pending={} errors={:?} write_errors={}",
                w.round, w.asm.completed, w.asm.pending(), w.asm.errors, w.write_errors
            ),
            None => String::new(),
        }
    }
}

impl Agent for Player {
    fn link(&self) -> crate::link::Link {
        Player::link(self)
    }

    fn set_local(&mut self, local: SocketAddr) {
        if let SocketAddr::V4(a) = local {
            self.rak.local = a;
        }
    }

    fn start(&mut self, now: u64, out: &mut dyn FnMut(&[u8])) {
        self.b.epoch_ms = now;
        let line = format!("Start client ({}) {} => {} / \"{}\"", self.b.cfg.index, self.rak.local, self.rak.server, self.b.cfg.username);
        self.b.log("INFO", &line);
        self.rak.start(now, out);
    }

    fn on_udp(&mut self, now: u64, data: &[u8], out: &mut dyn FnMut(&[u8])) {
        if self.b.phase == Phase::Closed {
            return;
        }
        let b = &mut self.b;
        self.rak.on_udp(now, data, out, &mut |e| b.on_event(now, e));
        if self.rak.coalesces_acks() {
            return; // answered once the socket is drained (after_drain)
        }
        if !self.b.outbox.is_empty() {
            self.flush();
            self.rak.poll(now, out, &mut |_| {});
        }
        self.leave_if_asked(now, out);
    }

    fn after_drain(&mut self, now: u64, out: &mut dyn FnMut(&[u8])) {
        self.hold_acks_once_in_world();
        if self.b.phase == Phase::Closed || !self.rak.coalesces_acks() {
            return;
        }
        // Everything the drain's datagrams owe in one go: the brain's answers queued, then one
        // ACK of ranges with them (RakNet's update: one ACK a tick, not one a datagram).
        self.flush();
        let b = &mut self.b;
        self.rak.flush(now, out, &mut |e| b.on_event(now, e));
        self.leave_if_asked(now, out);
    }

    fn tick(&mut self, now: u64, out: &mut dyn FnMut(&[u8])) {
        if self.b.phase == Phase::Closed {
            return;
        }
        self.hold_acks_once_in_world();
        if now >= self.b.next_stat_ms && self.b.log.is_some() {
            self.b.next_stat_ms = now + STAT_MS;
            self.log_stat(now);
        }
        if self.b.phase == Phase::InWorld {
            self.b.in_world_tick(now);
        } else {
            self.b.check_login_timeout(now);
        }
        self.flush();
        let b = &mut self.b;
        self.rak.poll(now, out, &mut |e| b.on_event(now, e));
        self.leave_if_asked(now, out);
    }

    fn stop(&mut self, now: u64, out: &mut dyn FnMut(&[u8])) {
        self.b.end_gaps(now);
        self.b.voice_seconds_flush(now, true);
        if self.b.log.is_some() {
            self.log_stat(now);
        }
        let summary = self.summary();
        self.b.log("INFO", &summary);
        if self.b.phase != Phase::Closed {
            self.rak.disconnect(now, out);
            let line = format!("Client disconnected from {}", self.rak.server);
            self.b.log("LOG", &line);
            self.b.set_phase(Phase::Closed);
            if self.b.outcome.is_none() {
                self.b.outcome = Some("stopped at end of run".into());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn brain() -> Brain {
        let cfg = crate::replay::replay_config(1, "Knox1");
        let mut b = Brain::new(cfg, SocketAddrV4::new(std::net::Ipv4Addr::LOCALHOST, 0), None);
        b.set_epoch(1_000);
        b.on_event(1_100, Event::Connected { system_index: 0, mtu: 1492 });
        b
    }

    #[test]
    fn a_stalled_login_times_out_and_names_its_phase() {
        let mut b = brain();
        assert_eq!(b.phase, Phase::LoggingIn);
        b.check_login_timeout(1_100 + LOGIN_TIMEOUT_MS);
        assert_eq!(b.phase, Phase::LoggingIn, "not yet");
        b.check_login_timeout(1_100 + LOGIN_TIMEOUT_MS + 1_001);
        assert_eq!(b.phase, Phase::Closed);
        assert_eq!(b.outcome.as_deref(), Some("login timed out in phase login after 121 s"));
        assert!(b.want_disconnect, "the RakNet connection is closed too");
    }

    #[test]
    fn login_queue_done_on_admission_by_default_and_after_the_load_when_asked() {
        let types = |b: &mut Brain| -> Vec<u16> { sent(b).into_iter().map(|(_, m)| u16::from_be_bytes([m[1], m[2]])).collect() };
        // Default (the game's own load tester): LoginQueueDone at once, then LoadPlayerProfile.
        let mut b = brain();
        b.set_phase(Phase::Queued);
        let _ = sent(&mut b);
        b.on_packet(2_000, pid::LOGIN_QUEUE_REQUEST, &[recv::QUEUE_PLACE_IN_QUEUE, 40]).unwrap();
        b.on_packet(2_100, pid::LOGIN_QUEUE_REQUEST, &[recv::QUEUE_PLACE_IN_QUEUE, 7]).unwrap();
        assert_eq!(b.queue_place_max, 40);
        b.on_packet(3_000, pid::LOGIN_QUEUE_REQUEST, &[recv::QUEUE_CONNECTION_IMMEDIATE]).unwrap();
        assert_eq!(types(&mut b), [pid::LOGIN_QUEUE_DONE, pid::LOAD_PLAYER_PROFILE]);
        assert_eq!(b.queue_done_after_ms, Some(0));
        // --queue-done-after-load: only the profile request on admission; LoginQueueDone at the
        // end of the load (here the fallback, 30 s in the world), with the load's time.
        let mut b = brain();
        b.set_queue_done_after_load(true);
        b.set_phase(Phase::LoggingIn);
        let _ = sent(&mut b);
        b.on_packet(3_000, pid::LOGIN_QUEUE_REQUEST, &[recv::QUEUE_CONNECTION_IMMEDIATE]).unwrap();
        assert_eq!(types(&mut b), [pid::LOAD_PLAYER_PROFILE]);
        b.set_phase(Phase::InWorld);
        b.stats.in_world_ms = Some(10_000 - 1_000); // the brain's epoch is 1,000
        let _ = sent(&mut b);
        b.in_world_tick(10_000 + QUEUE_DONE_FALLBACK_MS - 100);
        assert!(!types(&mut b).contains(&pid::LOGIN_QUEUE_DONE), "not before the load ends");
        b.in_world_tick(10_000 + QUEUE_DONE_FALLBACK_MS + 100);
        let done: Vec<Vec<u8>> = sent(&mut b).into_iter().map(|(_, m)| m).filter(|m| u16::from_be_bytes([m[1], m[2]]) == pid::LOGIN_QUEUE_DONE).collect();
        assert_eq!(done.len(), 1);
        let ms = i64::from_be_bytes(done[0][3..11].try_into().unwrap());
        assert_eq!(ms as u64, 10_000 + QUEUE_DONE_FALLBACK_MS + 100 - 3_000, "the load's time since admission");
        assert_eq!(b.queue_done_after_ms, Some(ms as u64));
        b.in_world_tick(10_000 + QUEUE_DONE_FALLBACK_MS + 5_000);
        assert!(!types(&mut b).contains(&pid::LOGIN_QUEUE_DONE), "once");
    }

    #[test]
    fn time_in_the_login_queue_does_not_count() {
        let mut b = brain();
        b.set_phase(Phase::Queued);
        let mut t = 1_100;
        while t < 1_100 + 3 * LOGIN_TIMEOUT_MS {
            t += 1_000;
            b.check_login_timeout(t);
        }
        assert_eq!(b.phase, Phase::Queued, "a queued player waits");
        b.set_phase(Phase::LoadingProfile);
        b.check_login_timeout(t + LOGIN_TIMEOUT_MS - 2_000);
        assert_eq!(b.phase, Phase::LoadingProfile, "the queue time was not counted");
        b.check_login_timeout(t + LOGIN_TIMEOUT_MS + 2_000);
        assert_eq!(b.phase, Phase::Closed);
    }

    fn voice_brain(v: Voice) -> Brain {
        let mut cfg = crate::replay::replay_config(1, "Knox1");
        cfg.voice = v;
        let mut b = Brain::new(cfg, SocketAddrV4::new(std::net::Ipv4Addr::LOCALHOST, 0), None);
        b.set_epoch(1_000);
        b.online_id = 12;
        b.x = 10720.5;
        b.y = 10631.5;
        b.set_phase(Phase::InWorld);
        b
    }

    fn sent(b: &mut Brain) -> Vec<(u8, Vec<u8>)> {
        let mut v = Vec::new();
        b.drain_outbox(|code, m| v.push((code, m.to_vec())));
        v
    }

    #[derive(Clone, Default)]
    struct Sink(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
    impl Write for Sink {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn a_dressed_player_takes_its_clothes_off_and_on_and_logs_what_it_sends() {
        let dir = std::path::PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/sandbox/unit-rx-log-tx"));
        let _ = std::fs::remove_dir_all(&dir);
        let mut b = voice_brain(Voice::Off);
        b.set_dressed(true);
        b.set_clothes_every_ms(1_000);
        b.set_equip_item_every_ms(1_000);
        b.set_rx_log_dir(&dir).unwrap();
        // Dressed, the client creates its character in the sitting's outfit.
        b.set_phase(Phase::LoadingProfile);
        b.on_packet(1_500, pid::LOAD_PLAYER_PROFILE, &[0, 0]).unwrap();
        let create = sent(&mut b).into_iter().find(|(_, m)| u16::from_be_bytes([m[1], m[2]]) == pid::CREATE_PLAYER).unwrap().1;
        let mut worn_block = Vec::new();
        crate::pz::character::put_worn(&mut worn_block, &crate::pz::character::SITTING_OUTFIT);
        assert!(create.windows(worn_block.len()).any(|w| w == worn_block), "the outfit in CreatePlayer");
        // The real client's reply: 7 items, the 5 worn first, then its ID card and keys.
        let fx = include_str!("../tests/fixtures/sitting-create-player-s2c.hex").lines().nth(2).unwrap();
        let reply = crate::wire::unhex(fx.split_whitespace().nth(1).unwrap()).unwrap();
        b.on_packet(1_600, pid::CREATE_PLAYER, &reply).unwrap();
        b.set_phase(Phase::InWorld);
        let _ = sent(&mut b);
        let (belt, shirt, card) = (47_547_101, 1_776_422_504, 161_716_187);
        assert_eq!(b.worn, [belt, shirt, 133_573_826, 400_491_172, 603_614_135]);
        let mut acts = Vec::new();
        let mut step = |b: &mut Brain, t: u64, reply: Option<u8>| {
            b.in_world_tick(t);
            if let Some(state) = reply {
                let aid = b.action.map(|a| a.0).unwrap();
                b.on_packet(t + 1, pid::NET_TIMED_ACTION, &[aid, state, 0, 12]).unwrap();
            }
            for (_, m) in sent(b) {
                let t = u16::from_be_bytes([m[1], m[2]]);
                if t == pid::NET_TIMED_ACTION {
                    let (_, class, _, item) = recv::action_request(&m[3..]).unwrap();
                    acts.push(format!("{class} {item}"));
                } else if t == pid::EQUIP {
                    acts.push(format!("Equip {}", i32::from_be_bytes([m[5], m[6], m[7], m[8]])));
                }
            }
        };
        step(&mut b, 2_000, None); // both clocks start
        for t in [3_000, 3_100, 4_000, 4_100, 5_000, 5_100] {
            step(&mut b, t, Some(send::ACTION_DONE));
        }
        assert_eq!(
            acts,
            [
                format!("ISEquipWeaponAction {card}"),
                format!("Equip {card}"),
                format!("ISUnequipAction {belt}"),
                format!("Equip {card}"), // undressed: its hands as they are
                format!("ISUnequipAction {card}"),
                "Equip -1".to_string(),
                format!("ISWearClothing {belt}"), // dressed: no Equip
                "ISEquipWeaponAction 1078508965".to_string(),
                "Equip 1078508965".to_string(),
                format!("ISUnequipAction {shirt}"),
                "Equip 1078508965".to_string(),
            ]
        );
        assert_eq!((b.clothes_sent, b.clothes_done, b.actions_done), (3, 3, 6));
        // The rx log holds each of those sends, as tx lines.
        b.finish_rx_log().unwrap();
        let text = std::fs::read_to_string(dir.join("rx-1.log")).unwrap();
        let tx: Vec<&str> = text.lines().filter(|l| l.contains(" tx:")).collect();
        assert_eq!(tx.len(), 11, "{text}");
        assert!(tx[0].contains("tx:NetTimedAction who=12 own=1 len=") && tx[0].ends_with(&format!("action=ISEquipWeaponAction id=1 item={card}")), "{}", tx[0]);
        assert!(tx[1].contains("tx:Equip who=12 own=1 len=10 primary=161716187"), "{}", tx[1]);
        assert!(tx[6].ends_with(&format!("action=ISWearClothing id=4 item={belt}")), "{}", tx[6]);
    }

    #[test]
    fn the_rx_log_has_a_line_for_each_equip_state_and_clothing_with_its_sender() {
        let dir = std::path::PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/sandbox/unit-rx-log"));
        let _ = std::fs::remove_dir_all(&dir);
        let mut b = voice_brain(Voice::Off);
        b.set_rx_log_dir(&dir).unwrap();
        // The sitting's walk start from player 8 (its State, byte for byte), Equip about 9 with an
        // item and about itself (12) with nothing, SyncClothing and SyncVisuals about 9; and a
        // PlayerUpdate, which is not logged.
        let mut st = Vec::new();
        send::state(&mut st, 10721.5, 10630.5, 0.0, 8, send::MOVEMENT_STATE, &[("sprint", false), ("run", false)], send::STAGE_EXIT);
        b.on_packet(2_000, pid::STATE, &st[3..]).unwrap();
        b.on_packet(2_100, pid::EQUIP, &[0, 9, 1, 0, 0, 0, 8]).unwrap();
        b.on_packet(2_200, pid::EQUIP, &[0, 12, 0, 0]).unwrap();
        b.on_packet(2_300, pid::SYNC_CLOTHING, &[0, 9, 5, 1, 2]).unwrap();
        b.on_packet(2_400, pid::SYNC_VISUALS, &[0, 9, 0]).unwrap();
        b.on_packet(2_500, pid::PLAYER_UPDATE_RELIABLE, &[0; 20]).unwrap();
        let end = b.finish_rx_log().unwrap();
        assert!(end.starts_with("rx_log client=1 name=Knox1 online_id=12 lines=5 write_errors=0 clothing=1 visuals=1 file="), "{end}");
        assert!(b.finish_rx_log().is_none(), "once");
        let text = std::fs::read_to_string(dir.join("rx-1.log")).unwrap();
        let rows: Vec<String> = text.lines().map(|l| l.split_whitespace().skip(1).collect::<Vec<_>>().join(" ")).collect();
        assert_eq!(text.lines().next().unwrap(), "# client=1 name=Knox1 fields=unix_ms run_ms type who own len detail");
        assert_eq!(
            rows[1..],
            [
                format!("1000 State who=8 own=0 len={} state=PlayerMovementState stage=2", st.len() - 3),
                "1100 Equip who=9 own=0 len=7 status=1".to_string(),
                "1200 Equip who=12 own=1 len=4 status=0".to_string(),
                "1300 SyncClothing who=9 own=0 len=5 -".to_string(),
                "1400 SyncVisuals who=9 own=0 len=3 -".to_string(),
            ]
        );
        // Without --rx-log: no file, no line.
        let mut off = voice_brain(Voice::Off);
        off.on_packet(2_100, pid::EQUIP, &[0, 9, 1, 0, 0, 0, 8]).unwrap();
        assert!(off.finish_rx_log().is_none() && off.rx_log_lines == 0);
    }

    #[test]
    fn chat_goes_say_then_general_to_the_servers_chat_ids_and_both_ways_are_logged() {
        let dir = std::path::PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/sandbox/unit-rx-log-chat"));
        let _ = std::fs::remove_dir_all(&dir);
        let mut b = voice_brain(Voice::Off);
        b.set_chat_every_ms(1_000);
        b.set_rx_log_dir(&dir).unwrap();
        b.set_phase(Phase::InWorld);
        let _ = sent(&mut b);
        let mut chats = Vec::new();
        let mut step = |b: &mut Brain, t: u64| {
            b.in_world_tick(t);
            for (code, m) in sent(b) {
                if u16::from_be_bytes([m[1], m[2]]) == pid::CHAT_MESSAGE_FROM_PLAYER {
                    let (id, author, text) = recv::chat_message(&m[3..]).unwrap();
                    let tail = m.len() - (3 + 4 + 2 + author.len() + 2 + text.len());
                    chats.push(format!("{code} {id} {author} {text} +{tail}"));
                }
            }
        };
        step(&mut b, 2_000); // the clock starts
        step(&mut b, 3_000); // say is due, but the server has not put the player in it: skipped
        // The sitting's PlayerJoinChat for say (id 1) and general (id 0).
        for body in ["0000000200000000000101013f8000003f8000003f8000003f800000", "0000000000000000000001013f8000003f25a5a6000000003f800000"] {
            b.on_packet(3_500, pid::PLAYER_JOIN_CHAT, &crate::wire::unhex(body).unwrap()).unwrap();
        }
        step(&mut b, 3_900); // not yet due
        step(&mut b, 4_000);
        step(&mut b, 5_000);
        // Reliable (2); general (0) ends with its from-Discord bool, say (1) with the text.
        assert_eq!(chats, ["2 0 Knox1 Knox1 1 +1", "2 1 Knox1 Knox1 2 +0"]);
        // Received: say from another player, then one in a chat this player was not put in.
        let mut m = Vec::new();
        send::chat_message(&mut m, 1, "F2Act0", "F2Act0 4", false);
        b.on_packet(5_200, pid::CHAT_MESSAGE_TO_PLAYER, &m[3..]).unwrap();
        send::chat_message(&mut m, 9, "Server", "hello there", false);
        b.on_packet(5_300, pid::CHAT_MESSAGE_TO_PLAYER, &m[3..]).unwrap();
        assert!(b.on_packet(5_400, pid::CHAT_MESSAGE_TO_PLAYER, &[0, 0, 0, 1, 0, 9]).is_err(), "cut short");
        assert_eq!(b.chat_line(), "chat client=1 name=Knox1 online_id=12 chats=say:1,general:0 sent_say=1 sent_general=1 no_chat=1 rx=2");
        b.finish_rx_log().unwrap();
        let text = std::fs::read_to_string(dir.join("rx-1.log")).unwrap();
        let rows: Vec<String> = text.lines().skip(1).map(|l| l.split_whitespace().skip(1).collect::<Vec<_>>().join(" ")).collect();
        assert_eq!(
            rows,
            [
                "3000 tx:Chat who=12 own=1 len=21 chat=general id=0 author=Knox1 text=Knox1 1",
                "4000 tx:Chat who=12 own=1 len=20 chat=say id=1 author=Knox1 text=Knox1 2",
                "4200 Chat who=-1 own=0 len=22 chat=say id=1 author=F2Act0 text=F2Act0 4",
                "4300 Chat who=-1 own=0 len=25 chat=? id=9 author=Server text=hello there",
                "4400 Chat who=-1 own=0 len=6 -",
            ]
        );
    }

    #[test]
    fn a_listener_with_rx_frames_saves_each_talkers_payloads_in_arrival_order_with_a_header() {
        let dir = std::path::PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/sandbox/unit-rx-frames"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut b = voice_brain(Voice::Listen);
        b.set_rx_frames_dir(dir.clone());
        b.voice_tick(2_000);
        b.on_voice(5_100, &crate::pz::mock::VOICE_REPLY);
        // Each payload is the TOC 0x40 and then its own bytes, so order and content both show.
        let pkt = |seq: u16, id: i32| {
            let mut m = vec![0x2f];
            m.extend_from_slice(&seq.to_le_bytes());
            m.extend_from_slice(&id.to_le_bytes());
            m.extend_from_slice(&[0x40, seq as u8, (id & 0xFF) as u8, 0xAB]);
            m
        };
        for (q, id) in [(5u16, 8), (6, 8), (8, 8), (65535, 3), (0, 3), (7, 8)] {
            b.on_voice(5_300, &pkt(q, id));
        }
        let lines = b.finish_rx_frames();
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(lines[0].starts_with("voice_rx_frames listener=12 talker=8 packets=4 write_errors=0 file="), "{}", lines[0]);
        let t8 = std::fs::read_to_string(dir.join("rx-12-8.frames")).unwrap();
        assert_eq!(
            t8,
            "# listener=12 talker=8 first_seq=5 last_seq=8 packets=4 seq_gaps=1\n400508ab\n400608ab\n400808ab\n400708ab\n",
            "in arrival order, the late 7 last; last_seq and seq_gaps as voice_rx has them"
        );
        let t3 = std::fs::read_to_string(dir.join("rx-12-3.frames")).unwrap();
        assert_eq!(t3, "# listener=12 talker=3 first_seq=65535 last_seq=0 packets=2 seq_gaps=0\n40ff03ab\n400003ab\n");
        // The frames read back as --talk-frames reads them.
        assert_eq!(crate::voice_capture::parse_frames(&t3).unwrap(), vec![vec![0x40, 0xFF, 3, 0xAB], vec![0x40, 0, 3, 0xAB]]);
        assert!(!dir.join("rx-12-8.frames.body").exists(), "the body file is removed");
        assert!(b.finish_rx_frames().is_empty(), "written once");
    }

    #[test]
    fn a_player_with_radios_sends_one_table_entry_per_radio_after_its_own() {
        let mut b = voice_brain(Voice::Listen);
        b.set_radios(vec![(1000, 5000), (2000, 7)]);
        b.voice_tick(2_000);
        let s = sent(&mut b);
        let mut radio = vec![0x86, 0x01, 0x29, 0];
        for v in [12i32, 0, 100, 10720, 10631, 1000, 5000, 10720, 10631, 2000, 7, 10720, 10631] {
            radio.extend_from_slice(&v.to_be_bytes());
        }
        assert_eq!(s[1], (3, radio), "own entry, then each radio at the player's tile");
    }

    #[test]
    fn a_listener_opens_a_channel_sends_its_table_and_counts_by_talker() {
        let mut b = voice_brain(Voice::Listen);
        b.voice_tick(2_000);
        let s = sent(&mut b);
        assert_eq!(s[0], (3, vec![0x2c, 0, 0, 0, 0]), "open channel request, reliable ordered");
        // SyncRadioData: 0x86, type 297, bool false, 4 ints: freq 0, range 100, x, y.
        let mut radio = vec![0x86, 0x01, 0x29, 0];
        for v in [4i32, 0, 100, 10720, 10631] {
            radio.extend_from_slice(&v.to_be_bytes());
        }
        assert_eq!(s[1], (3, radio.clone()));
        assert_eq!(s.len(), 2);
        b.voice_tick(2_000 + RADIO_PERIOD_MS - 1);
        assert!(sent(&mut b).is_empty(), "nothing until the period");
        b.voice_tick(2_000 + RADIO_PERIOD_MS);
        assert_eq!(sent(&mut b), vec![(3, radio)], "the table again after 3.01 s, and no second request");
        // A listener never talks, even with its channel open.
        b.on_voice(5_100, &crate::pz::mock::VOICE_REPLY);
        b.voice_tick(5_200);
        assert!(sent(&mut b).is_empty());
        // Voice from talker 8 (sequence 5, 6, then 8: one lost) and talker -3; seq wraps.
        let pkt = |seq: u16, id: i32, n: usize| {
            let mut m = vec![0x2f];
            m.extend_from_slice(&seq.to_le_bytes());
            m.extend_from_slice(&id.to_le_bytes());
            m.extend(std::iter::repeat_n(0x40, n));
            m
        };
        for (q, id) in [(5u16, 8), (6, 8), (8, 8), (65535, -3), (0, -3)] {
            b.on_voice(5_300, &pkt(q, id, 60));
        }
        b.on_voice(5_300, &pkt(7, 8, 60)); // late: a reorder, not a gap
        let mut rx = b.voice.as_ref().unwrap().rx.clone();
        rx.sort_unstable();
        assert_eq!(rx, vec![(-3, 2, 134, 0), (8, 4, 268, 1)]);
        let lines = b.voice_lines();
        assert_eq!(lines[0], "voice_rx listener=12 talker=-3 packets=2 bytes=134 seq_gaps=0");
        assert_eq!(lines[1], "voice_rx listener=12 talker=8 packets=4 bytes=268 seq_gaps=1");
        assert!(lines[2].starts_with("voice_player client=1 name=Knox1 online_id=12 x=10720.5 y=10631.5 z=0 channel=open reply=2d00000001"), "{}", lines[2]);
        assert!(lines[2].ends_with(" table=10720,10631"), "the table's whole tiles: {}", lines[2]);
        assert_eq!(lines.len(), 3, "no voice_tx line for a listener");
    }

    #[test]
    fn a_voice_player_asks_for_its_channel_before_its_login_as_a_real_client_does() {
        let mut cfg = crate::replay::replay_config(1, "Knox1");
        cfg.voice = Voice::Listen;
        let mut b = Brain::new(cfg, SocketAddrV4::new(std::net::Ipv4Addr::LOCALHOST, 0), None);
        b.set_epoch(1_000);
        b.on_event(1_100, Event::Connected { system_index: 0, mtu: 1492 });
        let s = sent(&mut b);
        assert_eq!(s[0], (3, vec![0x2c, 0, 0, 0, 0]), "first, ReliableOrdered");
        assert_eq!(pz::split(&s[1].1).map(|(t, _)| t), Some(pid::LOGIN));
        b.set_phase(Phase::InWorld);
        b.voice_tick(2_000);
        assert!(sent(&mut b).iter().all(|(_, m)| m[0] != 0x2c), "not asked again in the world");
        // Voice off: the load tester's way, no request at all.
        let mut off = brain();
        assert!(sent(&mut off).iter().all(|(_, m)| m[0] == 0x86));
    }

    #[test]
    fn voice_is_written_per_second_per_talker() {
        let sink = Sink::default();
        let mut b = voice_brain(Voice::Listen);
        b.set_voice_seconds_out(Box::new(sink.clone()));
        let pkt = |id: i32| {
            let mut m = vec![0x2f, 0, 0];
            m.extend_from_slice(&id.to_le_bytes());
            m.extend([0x40; 10]);
            m
        };
        b.voice_seconds_flush(0, false); // fixes this clock's offset to unix time
        let off = b.voice.as_ref().unwrap().unix_offset_ms.unwrap();
        let t0 = (1_000 - off.rem_euclid(1000)) as u64 + 5_000; // a whole second on the unix clock
        for (dt, id) in [(0, 7), (10, 7), (500, 9), (1_000, 7), (2_999, 7)] {
            b.on_voice(t0 + dt, &pkt(id));
        }
        b.voice_tick(t0 + 4_000); // seconds 2 and 3 end: second 2 is written, 3 had none
        let unix = (t0 as i64 + off) / 1000;
        let want = format!(
            "voice_s unix={} listener=12 talker=7 packets=2 bytes=34\nvoice_s unix={} listener=12 talker=9 packets=1 bytes=17\nvoice_s unix={} listener=12 talker=7 packets=1 bytes=17\nvoice_s unix={} listener=12 talker=7 packets=1 bytes=17\n",
            unix,
            unix,
            unix + 1,
            unix + 2
        );
        assert_eq!(String::from_utf8(sink.0.lock().unwrap().clone()).unwrap(), want);
    }

    #[test]
    fn a_talker_sends_two_packets_every_20_ms_once_its_channel_is_open() {
        let mut b = voice_brain(Voice::Talk);
        b.voice_tick(2_000);
        assert_eq!(sent(&mut b).len(), 2, "request and table only: no voice before the reply");
        b.voice_tick(2_100);
        assert!(sent(&mut b).is_empty(), "still no reply");
        b.on_voice(2_150, &crate::pz::mock::VOICE_REPLY);
        b.voice_tick(2_150);
        b.voice_tick(2_169);
        b.voice_tick(2_170);
        b.voice_tick(2_250);
        let s = sent(&mut b);
        // 2,150 and 2,170 by the 20 ms rule, then 2,190 .. 2,250 caught up at 2,250: 6 rounds.
        assert_eq!(s.len(), 12);
        for (k, (code, m)) in s.iter().enumerate() {
            assert_eq!(*code, 0, "unreliable");
            assert_eq!(m.len(), 7 + TALK_PAYLOAD);
            assert_eq!(m[0], 0x2f);
            assert_eq!(u16::from_le_bytes([m[1], m[2]]), k as u16, "sequence +1 each");
            assert_eq!(i32::from_le_bytes([m[3], m[4], m[5], m[6]]), 12, "the talker's online id, little-endian");
            assert_eq!(m[7], TALK_TOC);
        }
        // After a 2 s stall it catches up at most 0.4 s: 21 rounds, not 100.
        b.voice_tick(4_250);
        assert_eq!(sent(&mut b).len(), 2 * 21);
        let v = b.voice.as_ref().unwrap();
        assert_eq!((v.tx_packets, v.tx_bytes), (54, 54 * 67));
        assert!(b.voice_lines().contains(&"voice_tx talker=12 packets=54 bytes=3618".to_string()));
    }

    #[test]
    fn a_talker_with_frames_sends_them_in_turn_from_its_start_and_repeats_them() {
        let mut b = voice_brain(Voice::Talk);
        let frames = std::sync::Arc::new(vec![vec![0x40, 1], vec![0x40, 2, 2], vec![0x40, 3, 3, 3]]);
        b.set_talk_frames(frames, 4); // starts at frame 4 mod 3 = 1
        b.voice_tick(2_000);
        b.on_voice(2_050, &crate::pz::mock::VOICE_REPLY);
        sent(&mut b);
        b.voice_tick(2_050);
        b.voice_tick(2_070);
        let s: Vec<Vec<u8>> = sent(&mut b).into_iter().filter(|(_, m)| m[0] == 0x2f).map(|(_, m)| m).collect();
        let payloads: Vec<&[u8]> = s.iter().map(|m| &m[7..]).collect();
        assert_eq!(payloads, [&[0x40, 2, 2][..], &[0x40, 3, 3, 3], &[0x40, 1], &[0x40, 2, 2]], "in turn, then round again");
        for (k, m) in s.iter().enumerate() {
            assert_eq!(u16::from_le_bytes([m[1], m[2]]), k as u16, "sequence +1 each");
            assert_eq!(i32::from_le_bytes([m[3], m[4], m[5], m[6]]), 12, "the talker's own id");
        }
        assert_eq!(b.voice.as_ref().unwrap().tx_bytes, 10 + 11 + 9 + 10, "bytes counted as sent");
    }

    #[test]
    fn a_talker_on_arrival_is_silent_while_it_walks_and_talks_once_it_stands() {
        let mut cfg = crate::replay::replay_config(1, "Knox1");
        cfg.voice = Voice::Talk;
        cfg.path = Path::Goto { x: 103.0, y: 100.0 };
        cfg.speed = 3.0;
        let mut b = Brain::new(cfg, SocketAddrV4::new(std::net::Ipv4Addr::LOCALHOST, 0), None);
        b.set_epoch(0);
        b.online_id = 12;
        b.origin = (100.0, 100.0);
        b.walk_start_ms = 0;
        b.set_phase(Phase::InWorld);
        b.set_talk_on_arrival(true);
        b.set_talk_window(0, 500);
        b.voice_tick(0);
        b.on_voice(0, &crate::pz::mock::VOICE_REPLY);
        let mut at = Vec::new();
        let mut t = 0;
        while t <= 2_000 {
            b.walk(t);
            b.voice_tick(t);
            at.extend(sent(&mut b).iter().filter(|(_, m)| m[0] == 0x2f).map(|_| t));
            t += 10;
        }
        // 3 tiles at 3 tiles a second: it stands at 1,000 ms, then talks its 500 ms.
        assert_eq!(at.first(), Some(&1_000), "silent while walking");
        assert_eq!(at.len(), 2 * 25, "two every 20 ms for 500 ms");
        assert!(*at.last().unwrap() < 1_500, "and stops on time");
    }

    #[test]
    fn a_talker_in_bursts_sends_nothing_in_the_silences_and_its_sequence_runs_on() {
        // 100 ms on, 60 ms off, no jitter: bursts of 5 send slots (10 packets), 3 empty slots.
        let run = |seed: u64, jitter: u64| {
            let mut b = voice_brain(Voice::Talk);
            b.set_talk_bursts(100, 60, jitter, seed);
            b.voice_tick(2_000);
            b.on_voice(2_000, &crate::pz::mock::VOICE_REPLY);
            let mut pk: Vec<(u64, u16)> = Vec::new();
            let mut t = 2_000;
            while t < 3_000 {
                b.voice_tick(t);
                for (_, m) in sent(&mut b).into_iter().filter(|(_, m)| m[0] == 0x2f) {
                    pk.push((t, u16::from_le_bytes([m[1], m[2]])));
                }
                t += 5;
            }
            (pk, b.voice.as_ref().unwrap().bursts.as_ref().unwrap().log.clone(), b.voice_lines())
        };
        let (pk, log, lines) = run(1, 0);
        assert!(pk.windows(2).all(|w| w[1].1 == w[0].1.wrapping_add(1)), "the sequence +1 a packet, over the silences");
        // Packets go out in slots 20 ms apart; a silence shows as a step of 80 ms (3 slots skipped).
        let steps: Vec<u64> = pk.windows(2).map(|w| w[1].0 - w[0].0).filter(|d| *d > 0).collect();
        assert!(steps.iter().all(|d| *d == 20 || *d == 80), "{steps:?}");
        assert_eq!(steps.iter().filter(|d| **d == 80).count(), log.len() - 1, "one silence between bursts");
        assert_eq!(log.len(), 7, "1,000 ms of 160 ms cycles: 7 bursts begun");
        for (k, (n, seq, _, packets)) in log.iter().enumerate() {
            assert_eq!((*n as usize, *seq as usize), (k + 1, 10 * k), "burst {n}'s first sequence");
            if k + 1 < log.len() {
                assert_eq!(*packets, 10, "5 slots of 2 packets");
            }
        }
        assert!(lines.iter().any(|l| l.starts_with("voice_burst talker=12 n=2 seq=10 t=") && l.ends_with(" packets=10")), "{lines:?}");
        // Jitter: lengths vary within ±40 ms, the same for the same seed, not for another.
        let (a, la, _) = run(7, 40);
        let (b2, lb, _) = run(7, 40);
        let (_, lc, _) = run(8, 40);
        assert_eq!((a.len(), la.iter().map(|e| e.1).collect::<Vec<_>>()), (b2.len(), lb.iter().map(|e| e.1).collect::<Vec<_>>()));
        assert_ne!(la.iter().map(|e| e.1).collect::<Vec<_>>(), lc.iter().map(|e| e.1).collect::<Vec<_>>(), "another seed, other lengths");
        assert!(la.iter().rev().skip(1).all(|e| (6..=14).contains(&e.3)), "60 to 140 ms of 20 ms slots: {la:?}");
    }

    #[test]
    fn item_actions_equip_then_unequip_each_item_and_equip_when_the_server_says_done() {
        let mut b = voice_brain(Voice::Off);
        b.set_equip_item_every_ms(1_000);
        let tick = |b: &mut Brain, t: u64| -> Vec<(u8, Vec<u8>)> {
            b.in_world_tick(t);
            sent(b).into_iter().filter(|(_, m)| m.len() > 3 && m[0] == 0x86 && [pid::NET_TIMED_ACTION, pid::EQUIP].contains(&u16::from_be_bytes([m[1], m[2]]))).collect()
        };
        assert!(tick(&mut b, 2_000).is_empty() && tick(&mut b, 3_500).is_empty(), "no items: nothing");
        // The items come from the CreatePlayer reply (the sitting's load-client reply: 2 items).
        let fx = include_str!("../tests/fixtures/sitting-create-player-s2c.hex").lines().next().unwrap();
        let reply = crate::wire::unhex(fx.split_whitespace().nth(1).unwrap()).unwrap();
        b.set_phase(Phase::Creating);
        b.on_packet(3_600, pid::CREATE_PLAYER, &reply).unwrap();
        b.set_phase(Phase::InWorld);
        let _ = sent(&mut b);
        assert_eq!(b.items, [582_979_754, 1_920_034_627]);
        let (card, ring) = (582_979_754, 1_920_034_627);
        let want_action = |aid: u8, equip: bool, item: i32| {
            let mut m = Vec::new();
            if equip {
                send::equip_weapon_action(&mut m, aid, 12, item);
            } else {
                send::unequip_action(&mut m, aid, 12, item);
            }
            (OUT_RELIABLE_ORDERED_CH1, m)
        };
        let equip_msg = |h: i32| {
            let mut m = Vec::new();
            send::equip(&mut m, h, -1);
            (3u8, m)
        };
        // One period in: equip the card, on channel 1. Nothing more while it is in flight.
        assert_eq!(tick(&mut b, 4_000), [want_action(1, true, card)]);
        assert!(tick(&mut b, 5_000).is_empty() && tick(&mut b, 6_000).is_empty(), "one action at a time");
        // The server's Accept, then Done: the client's own Equip with the card.
        b.on_packet(6_100, pid::NET_TIMED_ACTION, &[1, 2, 0, 12, 0, 0, 0, 0, 0, 0, 3, 0xe8]).unwrap();
        assert!(sent(&mut b).is_empty());
        b.on_packet(6_200, pid::NET_TIMED_ACTION, &[1, 3, 0, 12]).unwrap();
        assert_eq!(sent(&mut b), [equip_msg(card)]);
        // Then unequip the card (Done: Equip of nothing), then the key ring.
        assert_eq!(tick(&mut b, 6_300), [want_action(2, false, card)]);
        b.on_packet(6_400, pid::NET_TIMED_ACTION, &[2, 3, 0, 12]).unwrap();
        assert_eq!(sent(&mut b), [equip_msg(-1)]);
        assert!(tick(&mut b, 7_000).is_empty(), "the period");
        assert_eq!(tick(&mut b, 7_300), [want_action(3, true, ring)]);
        // A reply about another action changes nothing; a Reject ends this one with no Equip.
        b.on_packet(7_400, pid::NET_TIMED_ACTION, &[9, 3, 0, 12]).unwrap();
        b.on_packet(7_500, pid::NET_TIMED_ACTION, &[3, 0, 0, 12]).unwrap();
        assert!(sent(&mut b).is_empty());
        // No answer at all: given up after ACTION_TIMEOUT_MS, and the cycle goes on.
        assert_eq!(tick(&mut b, 8_300), [want_action(4, false, ring)]);
        assert!(tick(&mut b, 8_300 + ACTION_TIMEOUT_MS - 1).is_empty());
        assert_eq!(tick(&mut b, 8_300 + ACTION_TIMEOUT_MS), [want_action(5, true, card)]);
        // Equip about itself is counted apart from the others'.
        b.on_packet(9_000, pid::EQUIP, &[0, 12, 1, 0, 0, 0, 8]).unwrap();
        b.on_packet(9_000, pid::EQUIP, &[0, 9, 1, 0, 0, 0, 8]).unwrap();
        assert_eq!((b.equip_rx, b.equip_rx_item, b.equip_rx_own), (1, 1, 1));
        assert_eq!(
            b.items_line(),
            "items client=1 name=Knox1 online_id=12 items=2 sent=5 accepted=1 done=2 rejected=1 timed_out=1 stray=1 equip_sent=2 rx_own=1 worn=0 clothes_sent=0 clothes_done=0"
        );
        // Off (the default): nothing, items or not.
        let mut off = voice_brain(Voice::Off);
        off.items = vec![card];
        for t in (0..20_000).step_by(500) {
            assert!(tick(&mut off, t).is_empty());
        }
    }

    #[test]
    fn a_player_with_equip_every_s_toggles_its_bare_hands_and_counts_what_it_hears() {
        let mut b = voice_brain(Voice::Off);
        b.set_equip_every_ms(1_000);
        let equips = |b: &mut Brain, t: u64| -> Vec<Vec<u8>> {
            b.in_world_tick(t);
            sent(b).into_iter().map(|(_, m)| m).filter(|m| m.len() > 3 && m[0] == 0x86 && u16::from_be_bytes([m[1], m[2]]) == pid::EQUIP).collect()
        };
        assert!(equips(&mut b, 2_000).is_empty() && equips(&mut b, 3_500).is_empty(), "no bare hands id yet: nothing");
        b.bare_hands_id = Some(77);
        let mut e = Vec::new();
        for t in (4_000..8_000).step_by(100) {
            e.extend(equips(&mut b, t));
        }
        // From the first send on, one a second: bare hands, none, bare hands, none.
        let mut want = Vec::new();
        for h in [77i32, -1, 77, -1] {
            let mut m = vec![0x86, 0, 19, 0, 0];
            m.extend_from_slice(&h.to_be_bytes());
            m.extend_from_slice(&(-1i32).to_be_bytes());
            want.push(m);
        }
        assert_eq!(e, want);
        assert_eq!(b.equip_sent, 4);
        // Equip about another player: its id, then the primary hand's status.
        b.on_packet(9_000, pid::EQUIP, &[0, 9, 1, 0, 0, 0, 8]).unwrap();
        b.on_packet(9_000, pid::EQUIP, &[0, 9, 0, 0]).unwrap();
        assert!(b.on_packet(9_000, pid::EQUIP, &[0, 9, 7]).is_err(), "status past SameItemAsPrimary");
        assert_eq!((b.equip_rx, b.equip_rx_item, b.equip_rx_nothing), (2, 1, 1));
        assert_eq!(b.equip_line(), "equip client=1 name=Knox1 online_id=12 bare_hands_id=77 sent=4 rx=2 rx_item=1 rx_nothing=1");
        // Off (the default): nothing, whatever the time.
        let mut off = voice_brain(Voice::Off);
        off.bare_hands_id = Some(77);
        for t in (0..20_000).step_by(500) {
            assert!(equips(&mut off, t).is_empty());
        }
    }

    #[test]
    fn a_talk_window_starts_without_a_burst_and_ends_on_time() {
        let mut b = voice_brain(Voice::Talk);
        b.set_talk_window(1_000, 2_000);
        b.voice_tick(10_000); // in the world: request + table
        b.on_voice(10_050, &crate::pz::mock::VOICE_REPLY);
        let mut n = 0;
        let mut t = 10_000;
        while t <= 14_000 {
            b.voice_tick(t);
            n += sent(&mut b).iter().filter(|(_, m)| m[0] == 0x2f).count();
            if t == 10_995 {
                assert_eq!(n, 0, "silent before the window");
            }
            t += 5;
        }
        assert_eq!(n, 100, "1 s of talking: 50 rounds of 2, no catch-up burst at the start");
    }

    #[test]
    fn relayed_tables_are_logged_as_hex_for_voice_players_only() {
        let body = [0x00, 0x04, 0x00, 0x00, 0x00, 0x00, 0x04];
        let sink = Sink::default();
        let mut b = voice_brain(Voice::Listen);
        b.set_radio_out(Box::new(sink.clone()));
        b.on_packet(3_500, pid::SYNC_RADIO_DATA, &body).unwrap();
        assert_eq!(String::from_utf8(sink.0.lock().unwrap().clone()).unwrap(), "00040000000004 # listener=12 t=2500\n");
        assert_eq!(b.voice.as_ref().unwrap().radio_in, 1);
        // A player with voice off has no table log and sends its table the load tester's way.
        let mut off = voice_brain(Voice::Off);
        off.set_radio_out(Box::new(sink.clone()));
        off.on_packet(3_500, pid::SYNC_RADIO_DATA, &body).unwrap();
        assert_eq!(sink.0.lock().unwrap().iter().filter(|&&c| c == b'\n').count(), 1);
        assert!(off.voice_lines().is_empty());
        off.in_world_tick(4_000);
        let s = sent(&mut off);
        assert!(s.iter().all(|(_, m)| m[0] == 0x86), "no RakVoice message");
        let radio: Vec<&Vec<u8>> = s.iter().map(|(_, m)| m).filter(|m| m[1..3] == [0x01, 0x29]).collect();
        assert_eq!(radio.len(), 1);
        assert_eq!(radio[0][12..16], [0, 0, 0, 0], "range 0, as the load tester");
    }

    #[test]
    fn the_longest_server_silence_in_the_world_is_kept_with_when_it_ended() {
        let mut pkt = Vec::new();
        pz::begin(&mut pkt, pid::PLAYER_UPDATE_RELIABLE);
        // Before the world nothing counts, however long the wait.
        let mut b = brain();
        b.on_event(2_000, Event::User(&pkt));
        b.on_event(9_000, Event::User(&pkt));
        assert_eq!((b.stats.longest_gap_ms, b.stats.pz_in_world), (0, 0));
        let mut b = voice_brain(Voice::Off);
        b.stats.in_world_ms = Some(900);
        for t in [2_000, 2_100, 2_600, 2_700] {
            b.on_event(t, Event::User(&pkt));
        }
        assert_eq!((b.stats.longest_gap_ms, b.stats.longest_gap_end_ms, b.stats.longest_gap_trailing), (500, 1_600, false));
        assert!(b.gap_line().unwrap().starts_with("gap client=1 name=Knox1 online_id=12 longest_s2c_gap_ms=500 ends_at="));
        b.end_gaps(4_000); // leaving the world 1.3 s after the last packet
        assert_eq!((b.stats.longest_gap_ms, b.stats.longest_gap_end_ms, b.stats.longest_gap_trailing), (1_300, 3_000, true));
        assert!(b.gap_line().unwrap().ends_with(" ends_s=3.000 trailing=yes pz_in_world=4"), "{}", b.gap_line().unwrap());
        b.end_gaps(9_000);
        assert_eq!(b.stats.longest_gap_ms, 1_300, "counted once");
        let l = b.silence_line();
        let f: Vec<&str> = l.split(' ').collect();
        assert_eq!((f.len(), f[0], f[1], f[2]), (4, "silence", "Knox1", "1300"), "{l}");
        let at: u64 = f[3].parse().unwrap();
        let unix_now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as u64;
        assert!(at <= unix_now && unix_now - at < 60_000, "when it ended, unix ms: {at}");
        assert_eq!(brain().silence_line(), "silence Knox1 never-heard -", "a player with no packet in the world is listed");
    }

    #[test]
    fn goto_walks_straight_to_the_tile_and_stands() {
        let mut cfg = crate::replay::replay_config(1, "Knox1");
        cfg.path = Path::Goto { x: 103.0, y: 104.0 };
        cfg.speed = 5.0;
        let mut b = Brain::new(cfg, SocketAddrV4::new(std::net::Ipv4Addr::LOCALHOST, 0), None);
        b.origin = (100.0, 100.0);
        b.walk_start_ms = 0;
        b.walk(500); // 2.5 of 5 tiles
        assert!((b.x - 101.5).abs() < 1e-4 && (b.y - 102.0).abs() < 1e-4, "({}, {})", b.x, b.y);
        assert!(b.moving);
        b.walk(1_000);
        assert!((b.x - 103.0).abs() < 1e-4 && (b.y - 104.0).abs() < 1e-4);
        assert!(!b.moving, "arrived");
        b.walk(60_000);
        assert_eq!((b.x, b.y, b.moving), (103.0, 104.0, false), "and stays");
    }
    /// `--walk-states` and `--stop-go`: a 10-tile walk at 5 tiles/s with 1 s walking and 1 s
    /// standing sends the real client's States at each change (the sitting): MovementState
    /// entered (stage 0); then MovementState left (2) and IdleState entered (0); again on
    /// resuming, and at the arrival. The path's clock stops while standing: it arrives after 2 s
    /// of walking (3 s of time), not before. Control: the switch off, the same walk sends none.
    #[test]
    fn walk_states_mark_each_start_and_stop_of_a_stop_go_walk() {
        type Seen = (Vec<(String, i32)>, Vec<(u64, f32)>);
        let run = |states: bool| -> Seen {
            let mut cfg = crate::replay::replay_config(1, "Knox1");
            cfg.path = Path::Goto { x: 110.0, y: 100.0 };
            cfg.speed = 5.0;
            let mut b = Brain::new(cfg, SocketAddrV4::new(std::net::Ipv4Addr::LOCALHOST, 0), None);
            b.set_epoch(1_000);
            b.set_phase(Phase::InWorld);
            b.online_id = 12;
            b.origin = (100.0, 100.0);
            b.walk_start_ms = 0;
            b.set_walk_states(states);
            b.set_stop_go(1_000, 1_000);
            let (mut got, mut xs) = (Vec::new(), Vec::new());
            for t in (0..6_000).step_by(50) {
                b.in_world_tick(t);
                xs.push((t, b.x));
                for (_, m) in sent(&mut b) {
                    if m.len() > 3 && u16::from_be_bytes([m[1], m[2]]) == pid::STATE {
                        let (who, class, params, stage) = recv::state(&m[3..]).expect("a State the strict reader takes");
                        assert_eq!(who, 12, "its own online id");
                        if class == send::MOVEMENT_STATE {
                            assert_eq!(params, vec![("sprint", false), ("run", false)]);
                        }
                        got.push((class.rsplit('.').next().unwrap().to_string(), stage));
                    }
                }
            }
            (got, xs)
        };
        let (got, xs) = run(true);
        let m = |s: i32| ("PlayerMovementState".to_string(), s);
        let idle = ("IdleState".to_string(), 0);
        assert_eq!(got, vec![m(0), m(2), idle.clone(), m(0), m(2), idle.clone()], "start, stand, resume, arrive");
        let at = |t: u64| xs.iter().find(|e| e.0 == t).unwrap().1;
        assert!((at(1_500) - 105.0).abs() < 1e-3 && (at(1_950) - 105.0).abs() < 1e-3, "standing at 5 tiles: {}", at(1_500));
        assert!(at(2_500) > 105.0 && at(2_500) < 110.0, "walking again");
        assert!((at(3_000) - 110.0).abs() < 1e-3, "arrived after 2 s of walking");
        let (none, _) = run(false);
        assert!(none.is_empty(), "control: no State with the switch off");
    }
    /// `--acks world`: ACKs at once through the login, held from the first tick in the world.
    #[test]
    fn acks_world_holds_only_once_the_player_is_in_the_world() {
        let cfg = crate::replay::replay_config(1, "Knox1");
        let mut p = Player::new(cfg, SocketAddrV4::new(std::net::Ipv4Addr::LOCALHOST, 9), 7, None);
        p.hold_acks_in_world = true;
        use crate::runner::Agent;
        p.tick(10, &mut |_| {});
        assert!(!p.rak.coalesces_acks(), "not yet: logging in");
        p.b.set_phase(Phase::InWorld);
        p.tick(20, &mut |_| {});
        assert!(p.rak.coalesces_acks(), "held once in the world");
        let mut q = Player::new(crate::replay::replay_config(2, "Knox2"), SocketAddrV4::new(std::net::Ipv4Addr::LOCALHOST, 9), 8, None);
        q.b.set_phase(Phase::InWorld);
        q.tick(20, &mut |_| {});
        assert!(!q.rak.coalesces_acks(), "control: without the switch, nothing changes");
    }
}
