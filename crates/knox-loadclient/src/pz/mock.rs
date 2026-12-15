//! An offline stand-in for the 42.22.2 server's login path, for end-to-end tests and the
//! `mock-server` subcommand. It answers with the layouts in notes/server-packets.md and
//! parses every client packet strictly (a byte left over or missing is an error), applying
//! the server rules from notes/server-login.md that a load client can break: exact version,
//! non-empty password, character required before PlayerConnect, local player index 0,
//! speed <= 20 tiles/s, no cheat/debug flag bits.
//!
//! It is written from the same notes as the client, so it proves the client is consistent
//! with the notes, not that the notes are right. Only the real server can do that.

use super::{begin, id, put_utf, read_utf, split};
use crate::raknet::mock::{MockRakServer, ServerEvent};
use crate::raknet::Reliability;
use crate::wire::{Put, Reader, WResult, WireError};
use std::collections::HashMap;
use std::net::SocketAddrV4;

#[derive(Default, Debug, Clone)]
pub struct PeerState {
    pub username: String,
    pub logged_in: bool,
    pub queued: bool,
    pub created: bool,
    pub in_world: bool,
    pub online_id: i16,
    pub updates: u64,
    pub last_pos: Option<(f32, f32, u64)>,
    pub max_speed: f32,
    pub chunk_requests: u64,
    pub zombie_updates: u64,
    pub errors: Vec<String>,
    /// RakVoice (with `MockPzServer::voice`): an open channel, the last table it sent
    /// (can hear all, entries freq/range/x/y), and voice bytes in from it and out to it.
    pub voice_open: bool,
    pub can_hear_all: bool,
    pub radio: Vec<[i32; 4]>,
    pub radio_sent: u64,
    pub voice_in: (u64, u64),
    pub voice_out: (u64, u64),
    /// The inventory the mock's CreatePlayer reply gave this player: an id for each worn item it
    /// was created in, first, then `MOCK_ITEMS` ids. `worn` holds the first ones.
    pub items: Vec<i32>,
    pub worn: Vec<i32>,
}

#[derive(Default, Debug, Clone, Copy)]
pub struct MockTotals {
    pub logins: u64,
    pub in_world: u64,
    pub updates: u64,
    pub chunks_sent: u64,
    pub zombie_updates: u64,
    pub errors: u64,
    pub speed_violations: u64,
    pub voice_channels: u64,
    pub voice_in: u64,
    pub voice_forwarded: u64,
    /// Voice packets forwarded spoilt (`voice_spoil`), counted once a packet received.
    pub voice_spoilt: u64,
    /// World ticks sent (`world_tick_ms`), one per tick whatever the number of players.
    pub world_ticks: u64,
    /// Bursts sent (`burst_every_ms`), and their messages summed over players.
    pub bursts: u64,
    pub burst_messages: u64,
    /// Voice packets not forwarded by `voice_drop_burst_start`.
    pub voice_dropped: u64,
    /// Equip (19) received, with a primary id the player does not have, and forwarded.
    pub equip_in: u64,
    pub equip_unknown_id: u64,
    pub equip_forwarded: u64,
    /// State (87) taken under the strict parser (`recv::state`), and passed on.
    pub state_in: u64,
    pub state_forwarded: u64,
    /// Voice from a client with no open channel (the stock server drops it).
    pub voice_no_channel: u64,
    pub radio_relayed: u64,
    /// NetTimedAction (122) taken under the strict reader (`recv::action_request`); of those,
    /// rejected (an item the player does not have) and done (the action's time over: Equip to
    /// every player in the world, Done to the player).
    pub actions_in: u64,
    pub actions_rejected: u64,
    pub actions_done: u64,
    /// Of the actions done, those on clothes (ISUnequipAction of a worn item, ISWearClothing):
    /// each sent SyncClothing and SyncVisuals to every player in the world, and no Equip.
    pub clothing_done: u64,
    /// ChatMessageFromPlayer taken (strictly: a chat the mock put the player in, the player's
    /// own username as author), and ChatMessageToPlayer sent to the others.
    pub chat_in: u64,
    pub chat_forwarded: u64,
}

/// The stock 42.22.2 server's open-channel reply (knox-voip's NOTE-voip-wire.md section 2):
/// VoIP on, 24,000 Hz, 20 ms, complexity 5, buffering 8,000, min 10.0, max 100.0, 3-D on.
pub const VOICE_REPLY: [u8; 33] = [
    0x2d, 0, 0, 0, 1, 0, 0, 0x5d, 0xc0, 0, 0, 0, 0x14, 0, 0, 0, 5, 0, 0, 0x1f, 0x40, 0x41, 0x20, 0, 0, 0x42, 0xc8, 0, 0, 0,
    0, 0, 1,
];

/// How many items the mock's CreatePlayer reply gives each player (a load client's own reply
/// from the real server holds two: an ID card and a key ring).
pub const MOCK_ITEMS: usize = 2;
/// What an accepted timed action does at its end (`MockPzServer::action_tick`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MockAction {
    /// ISEquipWeaponAction: Equip with the item to every player in the world.
    Equip,
    /// ISUnequipAction of a held item: Equip with nothing.
    Unequip,
    /// ISUnequipAction of a worn item, or ISWearClothing: SyncClothing and SyncVisuals.
    Clothes,
}

/// The chats the mock puts every player in, as the sitting's server did (PlayerJoinChat,
/// the sitting's bodies for general and say), under ids of the mock's own (the sitting's server
/// had general 0 and say 1), so a client that does not read them sends to the wrong chat.
pub const MOCK_CHAT_GENERAL_ID: i32 = 20;
pub const MOCK_CHAT_SAY_ID: i32 = 21;
const SITTING_JOIN_GENERAL: &str = "0000000000000000000001013f8000003f25a5a6000000003f80000000084469616c6f67756501000001010100010101bf80000000";
const SITTING_JOIN_SAY: &str = "0000000200000000000101013f8000003f8000003f8000003f80000000084469616c6f6775650101010100010101010141f000000141700000";

/// How long the mock's timed actions take: the real server's Accept said 1,000 ms (the sitting).
pub const MOCK_ACTION_MS: u64 = 1_000;

/// The bare hands' item id the mock's ConnectedPlayer gives a player (`1000 + online id`): the
/// one item each mock player has, so the only id its Equip handler finds in that inventory.
pub fn mock_bare_hands_id(online_id: i16) -> i32 {
    1000 + online_id as i32
}

/// The stock rule (`RakVoice::OnVoiceData`, server branch, as NOTE-voip-wire.md section 4 reads
/// it): forward when the receiver can hear all, or when an entry of the sender and an entry
/// of the receiver share a frequency and lie closer than the sender entry's range, in 2-D.
pub fn stock_hears(sender: &[[i32; 4]], receiver: &[[i32; 4]], can_hear_all: bool) -> bool {
    stock_hears_by(sender, receiver, can_hear_all, true)
}

/// The stock rule; with `radio` false, only each table's first entry (the player's own, freq 0)
/// counts: the mock's `--voice-fault no-radio`, a control that must miss voice heard by radio.
pub fn stock_hears_by(sender: &[[i32; 4]], receiver: &[[i32; 4]], can_hear_all: bool, radio: bool) -> bool {
    let n = |t: &[[i32; 4]]| if radio { t.len() } else { t.len().min(1) };
    can_hear_all
        || sender[..n(sender)].iter().any(|s| {
            receiver[..n(receiver)].iter().any(|r| {
                let (dx, dy) = ((s[2] - r[2]) as f32, (s[3] - r[3]) as f32);
                s[0] == r[0] && (dx * dx + dy * dy).sqrt() < s[1] as f32
            })
        })
}

pub struct MockPzServer {
    pub rak: MockRakServer,
    pub peers: HashMap<SocketAddrV4, PeerState>,
    pub spawn: (f32, f32),
    pub chunk_bytes: usize,
    pub zombies_per_player: i16,
    /// Chunks "changed" by a test (a grief): their bytes depend on this edit number, so a
    /// witness sees them differ; removing the entry is the rollback.
    pub chunk_edits: HashMap<(i32, i32), u8>,
    next_online: i16,
    pub totals: MockTotals,
    /// Answer RakVoice and relay SyncRadioData to every other player in the world, as the
    /// stock server does (off by default: the relay costs players squared).
    pub voice: bool,
    /// A fault for controls: forward every voice packet to every open channel, whatever the
    /// tables say.
    pub voice_forward_all: bool,
    /// A fault for controls: voice from this talker id is forwarded with its payload spoilt
    /// (the first byte, Opus's TOC, kept; every byte after it replaced by filler counting up from
    /// the sequence), the lengths unchanged. Its listeners then receive what it did not send.
    pub voice_spoil: Option<i32>,
    /// A fault for controls: the stock rule without its radio part (only the own entries).
    pub voice_no_radio: bool,
    /// A fault for controls: the first `voice_drop_burst_start` voice packets of each burst of a
    /// talker (a packet after 100 ms or more of none from it starts one) are not forwarded:
    /// a clipped first word.
    pub voice_drop_burst_start: u32,
    /// Per talker id: its last voice packet's time, and how many of its next packets to drop.
    voice_last: HashMap<i32, (u64, u32)>,
    /// Every `world_tick_ms` (0: never, the default), one PZ packet to each player in the world
    /// (an empty ZombieSyncUnreliable, as a server's tick sends): a steady stream, so a client's
    /// longest server silence measures the server and not how little it has to say.
    pub world_tick_ms: u64,
    next_world_tick_ms: u64,
    /// Every `burst_every_ms` (0: never, the default), `burst_n` ObjectModData messages of
    /// `burst_bytes` filler each to every player in the world at once, ReliableOrdered: a
    /// stand-in for the real server's mod-data burst (knox-frontdoor saw 414 to every player),
    /// for request 11's ACK check. The client ignores the type; it only has to acknowledge it.
    pub burst_every_ms: u64,
    pub burst_n: usize,
    pub burst_bytes: usize,
    next_burst_ms: u64,
    /// Voice per online id, kept after the player leaves: [packets in, bytes in, packets
    /// forwarded to it, bytes forwarded to it] (the server's own view, as GetChannelStatistics).
    pub voice_by_id: std::collections::BTreeMap<i16, [u64; 4]>,
    /// Item ids given out so far (each reply's items are new ids).
    next_item_id: i32,
    /// Accepted timed actions: (done at ms, the player, action id, item, what it does).
    actions: Vec<(u64, SocketAddrV4, u8, i32, MockAction)>,
    buf: Vec<u8>,
    replies: Vec<(SocketAddrV4, Reliability, Vec<u8>)>,
}

/// CreatePlayer as the server loads it (worldVersion 251): index, spawn region, SurvivorDesc,
/// WornItems, HumanVisual, traits. Returns the forename and how many worn items it has.
pub fn parse_create_player(b: &[u8]) -> WResult<(String, usize)> {
    let mut r = Reader::new(b);
    if r.u8()? > 3 {
        return Err(WireError::Invalid("player index"));
    }
    read_utf(&mut r)?;
    r.i32be()?; // descriptor id
    let fore = read_utf(&mut r)?.to_string();
    read_utf(&mut r)?; // surname
    read_utf(&mut r)?; // torso
    r.i32be()?; // female
    let prof = read_utf(&mut r)?;
    if !prof.contains(':') {
        return Err(WireError::Invalid("profession location"));
    }
    if r.i32be()? != 0 {
        let n = r.i32be()?;
        for _ in 0..n {
            read_utf(&mut r)?;
        }
    }
    let xp = r.i32be()?;
    for _ in 0..xp {
        read_utf(&mut r)?;
        r.i32be()?;
    }
    read_utf(&mut r)?; // voice prefix (worldVersion >= 208)
    r.f32be()?;
    r.i32be()?;
    // WornItems (notes/client-packets.md 7.4): per item 3 UTF, Color, 2 i32, tint.
    let worn = r.i16be()?;
    if !(0..=16).contains(&worn) {
        return Err(WireError::Invalid("worn items count"));
    }
    for _ in 0..worn {
        for _ in 0..3 {
            if read_utf(&mut r)?.is_empty() {
                return Err(WireError::Invalid("worn item with an empty name"));
            }
        }
        r.skip(16 + 8 + 16)?;
    }
    let flags = r.u8()?;
    for bit in [0x04u8, 0x02, 0x08] {
        if flags & bit != 0 {
            r.skip(3)?;
        }
    }
    r.skip(3)?; // body hair, skin texture, rot stage
    for bit in [0x40u8, 0x10, 0x20] {
        if flags & bit != 0 {
            read_utf(&mut r)?;
        }
    }
    for _ in 0..3 {
        let n = r.u8()?;
        r.skip(n as usize)?;
    }
    if r.u8()? != 0 {
        return Err(WireError::Invalid("mock: body visuals not modelled"));
    }
    read_utf(&mut r)?;
    let nat = r.u8()?;
    for bit in [0x04u8, 0x02] {
        if nat & bit != 0 {
            r.skip(3)?;
        }
    }
    let traits = r.i16be()?;
    for _ in 0..traits {
        read_utf(&mut r)?;
    }
    if !r.is_empty() {
        return Err(WireError::Invalid("trailing bytes after CreatePlayer"));
    }
    Ok((fore, worn as usize))
}

/// PlayerUpdate as `PlayerPacket.parse` reads it. Returns (index, x, y, flags).
pub fn parse_player_update(b: &[u8]) -> WResult<(i16, f32, f32, i16)> {
    let mut r = Reader::new(b);
    let index = r.i16be()?;
    let kind = r.u8()?;
    let (x, y, _z) = (r.f32be()?, r.f32be()?, r.f32be()?);
    r.f32be()?;
    r.f32be()?;
    r.f32be()?;
    r.i8()?;
    if kind == 2 {
        r.skip(8)?;
    }
    let flags = r.i16be()?;
    let nv = r.u8()?;
    if nv > 2 {
        return Err(WireError::Invalid("variables count"));
    }
    r.skip(nv as usize * 5)?;
    r.bool8()?;
    r.i16be()?;
    if !r.is_empty() {
        return Err(WireError::Invalid("trailing bytes after PlayerUpdate"));
    }
    Ok((index, x, y, flags))
}

impl MockPzServer {
    pub fn new(addr: SocketAddrV4) -> Self {
        MockPzServer {
            rak: MockRakServer::new(addr, 0x4d4f434b),
            peers: HashMap::new(),
            spawn: (10630.0, 9790.0),
            chunk_bytes: 1200,
            zombies_per_player: 8,
            chunk_edits: HashMap::new(),
            next_online: 0,
            totals: MockTotals::default(),
            voice: false,
            voice_forward_all: false,
            voice_spoil: None,
            voice_no_radio: false,
            voice_drop_burst_start: 0,
            voice_last: HashMap::new(),
            world_tick_ms: 0,
            next_world_tick_ms: 0,
            burst_every_ms: 0,
            burst_n: 0,
            burst_bytes: 0,
            next_burst_ms: 0,
            voice_by_id: Default::default(),
            next_item_id: 5_000,
            actions: Vec::new(),
            buf: Vec::new(),
            replies: Vec::new(),
        }
    }

    pub fn on_udp(&mut self, now: u64, from: SocketAddrV4, d: &[u8], out: &mut dyn FnMut(SocketAddrV4, &[u8])) {
        let mut users: Vec<(SocketAddrV4, Vec<u8>)> = Vec::new();
        let mut gone: Vec<SocketAddrV4> = Vec::new();
        self.rak.on_udp(now, from, d, out, &mut |e| match e {
            ServerEvent::User(a, m) => users.push((a, m.to_vec())),
            ServerEvent::Disconnected(a) => gone.push(a),
            ServerEvent::Connected(_) => {}
        });
        for a in gone {
            self.peers.remove(&a);
        }
        for (a, m) in users {
            if m[0] != crate::raknet::id::USER_PACKET {
                self.on_voice(now, a, &m);
            } else if let Some((t, body)) = split(&m)
                && let Err(e) = self.on_packet(now, a, t, body) {
                    self.totals.errors += 1;
                    let p = self.peers.entry(a).or_default();
                    if p.errors.len() < 8 {
                        p.errors.push(format!("packet {t}: {e}"));
                    }
                }
        }
        for (a, rel, m) in self.replies.drain(..) {
            self.rak.send(a, rel, &m);
        }
        self.rak.poll(now, out);
    }

    /// The world tick (`world_tick_ms`): when due, one empty ZombieSyncUnreliable, unreliable,
    /// to every player in the world. Returns how many were sent.
    pub fn world_tick(&mut self, now: u64, out: &mut dyn FnMut(SocketAddrV4, &[u8])) -> usize {
        if self.world_tick_ms == 0 || now < self.next_world_tick_ms {
            return 0;
        }
        self.next_world_tick_ms = now + self.world_tick_ms;
        begin(&mut self.buf, id::ZOMBIE_SYNC_UNRELIABLE);
        self.buf.put_bool8(false);
        self.buf.put_i16be(0);
        let to: Vec<SocketAddrV4> = self.peers.iter().filter(|(_, p)| p.in_world).map(|(a, _)| *a).collect();
        for a in &to {
            self.rak.send(*a, Reliability::Unreliable, &self.buf);
        }
        self.totals.world_ticks += 1;
        self.rak.poll(now, out);
        to.len()
    }

    /// The burst (`burst_every_ms`): when due, `burst_n` ObjectModData to every player in the
    /// world, all queued before one transmit, so they leave as one run of datagrams.
    pub fn burst_tick(&mut self, now: u64, out: &mut dyn FnMut(SocketAddrV4, &[u8])) -> usize {
        if self.burst_every_ms == 0 || self.burst_n == 0 {
            return 0;
        }
        if self.next_burst_ms == 0 {
            self.next_burst_ms = now + self.burst_every_ms;
        }
        if now < self.next_burst_ms {
            return 0;
        }
        self.next_burst_ms = now + self.burst_every_ms;
        let to: Vec<SocketAddrV4> = self.peers.iter().filter(|(_, p)| p.in_world).map(|(a, _)| *a).collect();
        for k in 0..self.burst_n {
            begin(&mut self.buf, id::OBJECT_MOD_DATA);
            self.buf.put_i32be(k as i32);
            self.buf.put_bytes(&vec![0x5a; self.burst_bytes]);
            for a in &to {
                self.rak.send(*a, Reliability::ReliableOrdered, &self.buf);
            }
        }
        self.totals.bursts += 1;
        self.totals.burst_messages += (self.burst_n * to.len()) as u64;
        self.rak.poll(now, out);
        to.len()
    }

    /// Timed actions whose time is over (`NetTimedAction`): Equip to every player in the world
    /// (the item as a stand-in after ItemExist, or Nothing), then Done to the player. Returns
    /// how many ended.
    pub fn action_tick(&mut self, now: u64, out: &mut dyn FnMut(SocketAddrV4, &[u8])) -> usize {
        if self.actions.is_empty() || self.actions[0].0 > now {
            return 0;
        }
        let due: Vec<_> = self.actions.iter().copied().take_while(|x| x.0 <= now).collect();
        self.actions.drain(..due.len());
        for &(_, a, aid, _item, kind) in &due {
            let Some(oid) = self.peers.get(&a).filter(|p| p.in_world).map(|p| p.online_id) else { continue };
            let to: Vec<SocketAddrV4> = self.peers.iter().filter(|(_, q)| q.in_world).map(|(k, _)| *k).collect();
            if kind == MockAction::Clothes {
                // Stand-ins: the online id, then a count byte and filler (the real ones carry the
                // worn list and the visual, 247 to 1,154 bytes in the sitting).
                for (t, n) in [(id::SYNC_CLOTHING, 24usize), (id::SYNC_VISUALS, 64)] {
                    begin(&mut self.buf, t);
                    self.buf.put_i16be(oid);
                    self.buf.put_u8(1);
                    self.buf.put_bytes(&vec![0u8; n]);
                    for &t in &to {
                        self.rak.send(t, Reliability::ReliableOrdered, &self.buf);
                    }
                }
                self.totals.clothing_done += 1;
            } else {
                begin(&mut self.buf, id::EQUIP);
                self.buf.put_i16be(oid);
                if kind == MockAction::Equip {
                    self.buf.put_u8(1);
                    self.buf.put_i32be(8);
                    self.buf.put_bytes(&[0u8; 8]);
                    self.buf.put_u8(0);
                } else {
                    self.buf.put_u8(0);
                }
                self.buf.put_u8(0);
                for &t in &to {
                    self.rak.send(t, Reliability::ReliableOrdered, &self.buf);
                }
            }
            begin(&mut self.buf, id::NET_TIMED_ACTION);
            self.buf.put_u8(aid);
            self.buf.put_u8(crate::pz::send::ACTION_DONE);
            self.buf.put_i16be(oid);
            self.rak.send(a, Reliability::ReliableOrdered, &self.buf);
            self.totals.actions_done += 1;
        }
        self.rak.poll(now, out);
        due.len()
    }

    fn error(&mut self, a: SocketAddrV4, e: String) {
        self.totals.errors += 1;
        let p = self.peers.entry(a).or_default();
        if p.errors.len() < 8 {
            p.errors.push(e);
        }
    }

    /// A RakVoice message from a client.
    fn on_voice(&mut self, now: u64, a: SocketAddrV4, m: &[u8]) {
        use crate::raknet::id as rid;
        if !self.voice {
            self.error(a, format!("RakVoice message {} while the mock's voice is off", m[0]));
            return;
        }
        match m[0] {
            rid::VOICE_OPEN_REQUEST if m.len() == 5 => {
                let p = self.peers.entry(a).or_default();
                if !p.voice_open {
                    p.voice_open = true;
                    self.totals.voice_channels += 1;
                }
                self.replies.push((a, Reliability::ReliableOrdered, VOICE_REPLY.to_vec()));
            }
            rid::VOICE_CLOSE => {
                if let Some(p) = self.peers.get_mut(&a) {
                    p.voice_open = false;
                }
            }
            rid::VOICE_DATA if m.len() >= 7 => {
                let Some(sp) = self.peers.get_mut(&a).filter(|p| p.voice_open) else {
                    self.totals.voice_no_channel += 1;
                    return;
                };
                sp.voice_in.0 += 1;
                sp.voice_in.1 += m.len() as u64;
                self.totals.voice_in += 1;
                let e = self.voice_by_id.entry(sp.online_id).or_default();
                e[0] += 1;
                e[1] += m.len() as u64;
                let sender = sp.radio.clone();
                let all = self.voice_forward_all;
                let no_radio = self.voice_no_radio;
                let talker = i32::from_le_bytes([m[3], m[4], m[5], m[6]]);
                if self.voice_drop_burst_start > 0 {
                    let k = self.voice_drop_burst_start;
                    let e = self.voice_last.entry(talker).or_insert((0, 0));
                    if e.0 == 0 || now.saturating_sub(e.0) >= 100 {
                        e.1 = k; // a burst starts: drop its first k
                    }
                    e.0 = now.max(1);
                    if e.1 > 0 {
                        e.1 -= 1;
                        self.totals.voice_dropped += 1;
                        return;
                    }
                }
                let spoilt;
                let m = if self.voice_spoil == Some(talker) && m.len() > 8 {
                    let seq = u16::from_le_bytes([m[1], m[2]]) as usize;
                    let mut s = m.to_vec();
                    for (k, b) in s[8..].iter_mut().enumerate() {
                        *b = ((k + 1 + seq) & 0xFF) as u8;
                    }
                    self.totals.voice_spoilt += 1;
                    spoilt = s;
                    &spoilt[..]
                } else {
                    m
                };
                for (to, r) in self.peers.iter_mut() {
                    if *to != a && r.voice_open && (all || stock_hears_by(&sender, &r.radio, r.can_hear_all, !no_radio)) {
                        r.voice_out.0 += 1;
                        r.voice_out.1 += m.len() as u64;
                        let e = self.voice_by_id.entry(r.online_id).or_default();
                        e[2] += 1;
                        e[3] += m.len() as u64;
                        self.totals.voice_forwarded += 1;
                        self.replies.push((*to, Reliability::Unreliable, m.to_vec()));
                    }
                }
            }
            other => self.error(a, format!("RakVoice message {other} of {} bytes not expected", m.len())),
        }
    }

    /// For the offline replay: the answers are not sent anywhere.
    pub(crate) fn discard_replies(&mut self) {
        self.replies.clear();
    }

    fn reply(&mut self, to: SocketAddrV4) {
        self.replies.push((to, Reliability::ReliableOrdered, self.buf.clone()));
    }

    /// One client packet, parsed strictly. `pub(crate)` for the offline replay, which feeds
    /// it the game's own load tester's packets from a real-server capture.
    pub(crate) fn on_packet(&mut self, now: u64, a: SocketAddrV4, t: u16, b: &[u8]) -> WResult<()> {
        let mut r = Reader::new(b);
        match t {
            id::LOGIN => {
                let user = read_utf(&mut r)?.to_string();
                let pw = read_utf(&mut r)?.to_string();
                let ver = read_utf(&mut r)?.to_string();
                r.i32be()?;
                if !r.is_empty() {
                    return Err(WireError::Invalid("trailing bytes after Login"));
                }
                let deny = if ver != "42.22.2" {
                    Some("ClientVersionMismatch")
                } else if pw.is_empty() {
                    Some("UserPasswordRequired")
                } else if self.peers.values().any(|p| p.username == user) {
                    Some("UserAlreadyConnected")
                } else {
                    None
                };
                if let Some(why) = deny {
                    begin(&mut self.buf, id::ACCESS_DENIED);
                    put_utf(&mut self.buf, why);
                    self.reply(a);
                    return Ok(());
                }
                let p = self.peers.entry(a).or_default();
                p.username = user;
                p.logged_in = true;
                self.totals.logins += 1;
            }
            id::LOGIN_QUEUE_REQUEST => {
                if !r.is_empty() {
                    return Err(WireError::Invalid("LoginQueueRequest has a body"));
                }
                if !self.peers.get(&a).is_some_and(|p| p.logged_in) {
                    return Err(WireError::Invalid("queue request before login"));
                }
                self.peers.get_mut(&a).unwrap().queued = true;
                begin(&mut self.buf, id::LOGIN_QUEUE_REQUEST);
                self.buf.put_u8(1);
                self.reply(a);
            }
            id::LOGIN_QUEUE_DONE => {
                r.i64be()?;
            }
            id::LOAD_PLAYER_PROFILE => {
                let idx = r.u8()?;
                let created = self.peers.get(&a).is_some_and(|p| p.created);
                let user = self.peers.get(&a).map(|p| p.username.clone()).unwrap_or_default();
                begin(&mut self.buf, id::LOAD_PLAYER_PROFILE);
                self.buf.put_bool8(created);
                self.buf.put_u8(idx);
                if created {
                    self.buf.put_f32be(self.spawn.0);
                    self.buf.put_f32be(self.spawn.1);
                    self.buf.put_f32be(0.0);
                    self.buf.put_i32be(251);
                    self.buf.put_bool8(false);
                    put_utf(&mut self.buf, &user);
                    self.buf.put_i32be(4);
                    self.buf.put_bytes(&[1, 2, 3, 4]);
                }
                self.reply(a);
            }
            id::CREATE_PLAYER => {
                let (_, worn) = parse_create_player(b)?;
                let n = (worn + MOCK_ITEMS) as i32;
                let items: Vec<i32> = (0..n).map(|k| self.next_item_id + k).collect();
                self.next_item_id += n;
                let p = self.peers.entry(a).or_default();
                p.created = true;
                p.items = items.clone();
                p.worn = items[..worn].to_vec();
                // Stands in for the IsoPlayer blob: zeros around the inventory list in the
                // layout `recv::player_items` reads (i16 count; per item i32 1, i32 the size
                // after it, i16 a registry id, 0xff, i32 the id, the rest of the item).
                begin(&mut self.buf, id::CREATE_PLAYER);
                self.buf.put_u8(0);
                self.buf.put_bytes(&[0u8; 32]);
                self.buf.put_i16be(items.len() as i16);
                for (k, &item) in items.iter().enumerate() {
                    self.buf.put_i32be(1);
                    self.buf.put_i32be(16);
                    self.buf.put_i16be(528 + k as i16);
                    self.buf.put_u8(0xff);
                    self.buf.put_i32be(item);
                    self.buf.put_bytes(&[0u8; 9]);
                }
                self.buf.put_bytes(&[0u8; 32]);
                self.reply(a);
            }
            id::PLAYER_CONNECT => {
                let (_idx, range, flags) = (r.u8()?, r.u8()?, r.u8()?);
                let _ = (range, flags);
                let p = self.peers.entry(a).or_default();
                if !p.created {
                    begin(&mut self.buf, id::KICKED);
                    put_utf(&mut self.buf, "UI_LoadPlayerProfileError");
                    put_utf(&mut self.buf, "");
                    self.reply(a);
                    return Ok(());
                }
                p.in_world = true;
                p.online_id = self.next_online;
                self.next_online += 4;
                let (oid, user) = (p.online_id, p.username.clone());
                self.totals.in_world += 1;
                begin(&mut self.buf, id::CONNECTED_PLAYER);
                self.buf.put_i16be(-1);
                self.buf.put_u8(0);
                self.buf.put_i16be(oid);
                self.buf.put_bytes(&[0u8; 44]);
                self.buf.put_u8(1);
                self.buf.put_i32be(1); // a one-entry Lua table
                self.buf.put_u8(0);
                put_utf(&mut self.buf, "k");
                self.buf.put_u8(3);
                self.buf.put_u8(1);
                self.buf.put_i32be(mock_bare_hands_id(oid));
                self.buf.put_f32be(self.spawn.0);
                self.buf.put_f32be(self.spawn.1);
                self.buf.put_f32be(0.0);
                put_utf(&mut self.buf, &user);
                self.reply(a);
                // ExtraInfo: role "user", no capabilities.
                begin(&mut self.buf, id::EXTRA_INFO);
                self.buf.put_i16be(oid);
                put_utf(&mut self.buf, "user");
                put_utf(&mut self.buf, "");
                self.buf.put_bytes(&[0u8; 20]);
                self.buf.put_u8(0);
                self.buf.put_bool8(false);
                self.reply(a);
                // Its chats: general and say (the sitting's PlayerJoinChat, the mock's ids).
                for (body, chat) in [(SITTING_JOIN_GENERAL, MOCK_CHAT_GENERAL_ID), (SITTING_JOIN_SAY, MOCK_CHAT_SAY_ID)] {
                    let mut b = crate::wire::unhex(body).expect("the sitting's PlayerJoinChat");
                    b[6..10].copy_from_slice(&chat.to_be_bytes());
                    begin(&mut self.buf, id::PLAYER_JOIN_CHAT);
                    self.buf.put_bytes(&b);
                    self.reply(a);
                }
                // Hand it some zombies and tell it what they look like.
                let n = self.zombies_per_player;
                begin(&mut self.buf, id::ZOMBIE_LIST);
                self.buf.put_i16be(n);
                for k in 0..n {
                    self.buf.put_i16be(oid * 100 + k);
                }
                self.reply(a);
                begin(&mut self.buf, id::ZOMBIE_SYNC_UNRELIABLE);
                self.buf.put_bool8(false);
                self.buf.put_i16be(n);
                for k in 0..n {
                    let z = super::recv::Zombie {
                        id: oid * 100 + k,
                        x: self.spawn.0 + k as f32,
                        y: self.spawn.1,
                        z: 0,
                        outfit: 5,
                        health: 1000,
                        walk_type: 1,
                        bool_vars: 0,
                        dir: 0.0,
                        skin: 0,
                    };
                    super::send::put_idle_zombie(&mut self.buf, &z);
                }
                self.reply(a);
            }
            id::PLAYER_UPDATE_RELIABLE | id::PLAYER_UPDATE_UNRELIABLE => {
                let (idx, x, y, flags) = parse_player_update(b)?;
                if idx != 0 {
                    return Err(WireError::Invalid("player index != 0"));
                }
                if flags & 0x0c00 != 0 {
                    return Err(WireError::Invalid("cheat/debug flag bits (Power anticheat)"));
                }
                let p = self.peers.entry(a).or_default();
                if !p.in_world {
                    return Err(WireError::Invalid("update before PlayerConnect"));
                }
                if let Some((px, py, pt)) = p.last_pos {
                    let dt = now.saturating_sub(pt).max(1) as f32 / 1000.0;
                    let v = ((x - px).powi(2) + (y - py).powi(2)).sqrt() / dt;
                    if dt >= 0.2 {
                        p.max_speed = p.max_speed.max(v);
                        if v > 20.0 {
                            self.totals.speed_violations += 1;
                        }
                    }
                }
                if p.last_pos.is_none_or(|(_, _, pt)| now.saturating_sub(pt) >= 200) {
                    p.last_pos = Some((x, y, now));
                }
                p.updates += 1;
                self.totals.updates += 1;
            }
            id::REQUEST_ZIP_LIST => {
                // Per chunk: i32 request, i32 wx, i32 wy, i64 crc, in one loop
                // (RequestZipListPacket.parse). A load client caches nothing, so every crc is
                // 0, and request numbers are distinct: a layout that splits the crcs off reads
                // as non-zero crcs and repeated numbers here.
                let n = r.i32be()?;
                if !(0..=4096).contains(&n) {
                    return Err(WireError::Invalid("RequestZipList count"));
                }
                let mut reqs: Vec<(i32, i32, i32)> = Vec::with_capacity(n as usize);
                for _ in 0..n {
                    let q = (r.i32be()?, r.i32be()?, r.i32be()?);
                    if r.i64be()? != 0 {
                        return Err(WireError::Invalid("RequestZipList crc != 0"));
                    }
                    if reqs.iter().any(|p| p.0 == q.0) {
                        return Err(WireError::Invalid("RequestZipList repeats a request number"));
                    }
                    reqs.push(q);
                }
                if !r.is_empty() {
                    return Err(WireError::Invalid("trailing bytes after RequestZipList"));
                }
                self.peers.entry(a).or_default().chunk_requests += 1;
                let size = self.chunk_bytes as i32;
                let parts = (size + 999) / 1000;
                for (req, wx, wy) in reqs {
                    // Bytes that depend on the chunk and its edit number, the same every time
                    // it is sent (as the real server's were in capture 1 when nothing changed).
                    let edit = self.chunk_edits.get(&(wx, wy)).copied().unwrap_or(0) as u32;
                    let seed = (wx as u32).wrapping_mul(0x9e37_79b9) ^ (wy as u32).wrapping_mul(0x85eb_ca6b) ^ edit.wrapping_mul(0xc2b2_ae35);
                    for part in 0..parts {
                        let off = part * 1000;
                        let len = (size - off).min(1000);
                        begin(&mut self.buf, id::SENT_CHUNK);
                        for v in [req, parts, part, size, off, len] {
                            self.buf.put_i32be(v);
                        }
                        for k in off..off + len {
                            self.buf.push((seed.wrapping_add(k as u32).wrapping_mul(0x2545_f491) >> 24) as u8);
                        }
                        self.reply(a);
                    }
                    self.totals.chunks_sent += 1;
                }
            }
            id::NOT_REQUIRED_IN_ZIP => {
                let n = r.i32be()?;
                r.skip(4 * n.max(0) as usize)?;
            }
            id::CHUNK_OBJECT_STATE_REQUEST => {
                let n = r.i32be()?;
                r.skip(2 * n.max(0) as usize)?;
            }
            id::ISO_REGION_CLIENT_REQUEST_FULL_UPDATE => {}
            id::TIME_SYNC => {
                let c = r.i64be()?;
                r.i64be()?;
                begin(&mut self.buf, id::TIME_SYNC);
                self.buf.put_i64be(c);
                self.buf.put_i64be(now as i64 * 1_000_000);
                self.reply(a);
            }
            id::SYNC_RADIO_DATA => {
                // GameServer.receiveSyncRadioData: bool, i32 n, n ints, four per entry (the
                // JNI wrapper refuses more than 1,024).
                let all = r.bool8()?;
                let n = r.i32be()?;
                if !(0..=1024).contains(&n) || n % 4 != 0 {
                    return Err(WireError::Invalid("SyncRadioData int count"));
                }
                let mut entries = Vec::with_capacity(n as usize / 4);
                for _ in 0..n / 4 {
                    entries.push([r.i32be()?, r.i32be()?, r.i32be()?, r.i32be()?]);
                }
                if !r.is_empty() {
                    return Err(WireError::Invalid("trailing bytes after SyncRadioData"));
                }
                let p = self.peers.entry(a).or_default();
                p.can_hear_all = all;
                p.radio = entries;
                p.radio_sent += 1;
                if self.voice {
                    // Relayed to every other connection as [i16 sender's online id] + the body.
                    let oid = p.online_id;
                    let to: Vec<SocketAddrV4> = self.peers.iter().filter(|(k, q)| **k != a && q.in_world).map(|(k, _)| *k).collect();
                    for t in to {
                        begin(&mut self.buf, id::SYNC_RADIO_DATA);
                        self.buf.put_i16be(oid);
                        self.buf.put_bytes(b);
                        self.reply(t);
                        self.totals.radio_relayed += 1;
                    }
                }
            }
            id::STATE => {
                // The real server passes a player's State to the others byte for byte (the
                // sitting). The mock takes only the walk's form, strictly, with the sender's own
                // online id, and forwards the bytes as they came.
                let (who, class, _, stage) = super::recv::state(b)?;
                let p = self.peers.entry(a).or_default();
                if !p.in_world {
                    return Err(WireError::Invalid("State before PlayerConnect"));
                }
                if who != p.online_id {
                    return Err(WireError::Invalid("State with another player's online id"));
                }
                if class != crate::pz::send::MOVEMENT_STATE && class != crate::pz::send::IDLE_STATE {
                    return Err(WireError::Invalid("State of a kind the mock does not know"));
                }
                if stage != crate::pz::send::STAGE_ENTER && stage != crate::pz::send::STAGE_EXIT {
                    return Err(WireError::Invalid("State stage"));
                }
                self.totals.state_in += 1;
                let to: Vec<SocketAddrV4> = self.peers.iter().filter(|(k, q)| **k != a && q.in_world).map(|(k, _)| *k).collect();
                for t in to {
                    begin(&mut self.buf, id::STATE);
                    self.buf.put_bytes(b);
                    self.reply(t);
                    self.totals.state_forwarded += 1;
                }
            }
            id::EQUIP => {
                // EquipPacket.parse, server branch: the player index (i16, ConnectionPlayer), i32
                // primary, i32 secondary. Then, as processServer does: an id in the player's
                // inventory is equipped, -1 or any other id equips nothing (here the inventory
                // is the bare hands, id 0, the mock's ConnectedPlayer), and every other player
                // in the world gets the server's own form (`recv::equip`): its online id and
                // each hand's status, the item written out after ItemExist.
                let idx = r.i16be()?;
                let (primary, secondary) = (r.i32be()?, r.i32be()?);
                if idx != 0 {
                    return Err(WireError::Invalid("Equip player index != 0"));
                }
                if !r.is_empty() {
                    return Err(WireError::Invalid("trailing bytes after Equip"));
                }
                let p = self.peers.entry(a).or_default();
                if !p.in_world {
                    return Err(WireError::Invalid("Equip before PlayerConnect"));
                }
                let oid = p.online_id;
                let hands = mock_bare_hands_id(oid);
                let has = |h: i32| h == hands || p.items.contains(&h);
                let (has_primary, has_secondary) = (has(primary), has(secondary));
                self.totals.equip_in += 1;
                if primary != -1 && !has_primary {
                    self.totals.equip_unknown_id += 1;
                }
                let to: Vec<SocketAddrV4> = self.peers.iter().filter(|(k, q)| **k != a && q.in_world).map(|(k, _)| *k).collect();
                for t in to {
                    begin(&mut self.buf, id::EQUIP);
                    self.buf.put_i16be(oid);
                    for (k, (hand, held)) in [(primary, has_primary), (secondary, has_secondary)].into_iter().enumerate() {
                        if held && k == 1 && primary == hand {
                            self.buf.put_u8(2); // SameItemAsPrimary
                        } else if held {
                            self.buf.put_u8(1); // ItemExist: the item (here a stand-in of 8 bytes, size first), no visual
                            self.buf.put_i32be(8);
                            self.buf.put_bytes(&[0u8; 8]);
                            self.buf.put_u8(0);
                        } else {
                            self.buf.put_u8(0); // Nothing
                        }
                    }
                    self.reply(t);
                    self.totals.equip_forwarded += 1;
                }
            }
            id::CHAT_MESSAGE_FROM_PLAYER => {
                // ChatServer.processMessageFromPlayerPacket: the chat must exist and have the
                // connection as a member, the author must be a player of the connection; then
                // every other member gets ChatMessageToPlayer (say: those in range; the mock has
                // every player in range), never the sender. Strict here: general ends with its
                // from-Discord bool (false), say with the text.
                let (chat, author, text) = super::recv::chat_message(b)?;
                let rest = &b[4 + 2 + author.len() + 2 + text.len()..];
                let p = self.peers.entry(a).or_default();
                if !p.in_world {
                    return Err(WireError::Invalid("chat before PlayerConnect"));
                }
                if author != p.username {
                    return Err(WireError::Invalid("chat with another player's name as author"));
                }
                if text.is_empty() {
                    return Err(WireError::Invalid("empty chat text"));
                }
                match (chat, rest) {
                    (MOCK_CHAT_GENERAL_ID, [0]) | (MOCK_CHAT_SAY_ID, []) => {}
                    (MOCK_CHAT_GENERAL_ID | MOCK_CHAT_SAY_ID, _) => return Err(WireError::Invalid("chat message's end does not fit its chat")),
                    _ => return Err(WireError::Invalid("chat id the mock did not join the player to")),
                }
                self.totals.chat_in += 1;
                let to: Vec<SocketAddrV4> = self.peers.iter().filter(|(k, q)| **k != a && q.in_world).map(|(k, _)| *k).collect();
                for t in to {
                    begin(&mut self.buf, id::CHAT_MESSAGE_TO_PLAYER);
                    self.buf.put_bytes(b);
                    self.reply(t);
                    self.totals.chat_forwarded += 1;
                }
            }
            id::NET_TIMED_ACTION => {
                // The real server runs the action itself (the sitting): Accept with its time at
                // once, and at its end Equip with the item (or nothing) to every player in the
                // world, the player included, and Done to the player. Never passed on as sent.
                let (aid, class, who, item) = super::recv::action_request(b)?;
                let p = self.peers.entry(a).or_default();
                if !p.in_world {
                    return Err(WireError::Invalid("NetTimedAction before PlayerConnect"));
                }
                if who != p.online_id {
                    return Err(WireError::Invalid("NetTimedAction for another player's character"));
                }
                let worn = p.worn.contains(&item);
                let kind = match class {
                    crate::pz::send::EQUIP_WEAPON_ACTION => MockAction::Equip,
                    crate::pz::send::UNEQUIP_ACTION if worn => MockAction::Clothes,
                    crate::pz::send::UNEQUIP_ACTION => MockAction::Unequip,
                    crate::pz::send::WEAR_CLOTHING_ACTION if worn => MockAction::Clothes,
                    crate::pz::send::WEAR_CLOTHING_ACTION => return Err(WireError::Invalid("ISWearClothing of an item that is not clothing")),
                    _ => return Err(WireError::Invalid("NetTimedAction of a kind the mock does not know")),
                };
                let (oid, has) = (p.online_id, p.items.contains(&item));
                self.totals.actions_in += 1;
                begin(&mut self.buf, id::NET_TIMED_ACTION);
                self.buf.put_u8(aid);
                if has {
                    self.buf.put_u8(crate::pz::send::ACTION_ACCEPT);
                    self.buf.put_i16be(oid);
                    self.buf.put_i64be(MOCK_ACTION_MS as i64);
                    self.actions.push((now + MOCK_ACTION_MS, a, aid, item, kind));
                } else {
                    self.buf.put_u8(crate::pz::send::ACTION_REJECT);
                    self.buf.put_i16be(oid);
                    self.totals.actions_rejected += 1;
                }
                self.reply(a);
            }
            id::ZOMBIE_REQUEST => {
                let n = r.i16be()?;
                r.skip(2 * n.max(0) as usize)?;
            }
            id::ZOMBIE_SIMULATION_UNRELIABLE => {
                let n = r.i16be()?;
                for _ in 0..n {
                    super::recv::zombie(&mut r)?;
                }
                if !r.is_empty() {
                    return Err(WireError::Invalid("trailing bytes after ZombieSimulation"));
                }
                self.totals.zombie_updates += n as u64;
                self.peers.entry(a).or_default().zombie_updates += n as u64;
            }
            other => return Err(WireError::Invalid(if other == id::TELEPORT { "Teleport needs a capability (kick)" } else { "unexpected packet type" })),
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_mock_accepts_an_action_only_on_the_players_own_item_and_ends_it_after_its_time() {
        use super::*;
        use crate::pz::send;
        let (a, b) = (SocketAddrV4::new(std::net::Ipv4Addr::LOCALHOST, 1), SocketAddrV4::new(std::net::Ipv4Addr::LOCALHOST, 2));
        let mut m = MockPzServer::new(SocketAddrV4::new(std::net::Ipv4Addr::LOCALHOST, 9));
        for (addr, oid) in [(a, 4i16), (b, 8)] {
            let p = m.peers.entry(addr).or_default();
            p.in_world = true;
            p.online_id = oid;
            p.items = vec![5000 + oid as i32, 5001 + oid as i32];
        }
        let body = |msg: Vec<u8>| msg[3..].to_vec();
        let mut v = Vec::new();
        // The player's own item: Accept (id, 2, online id, i64 the action's time), and nothing else yet.
        send::equip_weapon_action(&mut v, 7, 4, 5004);
        m.on_packet(100, a, id::NET_TIMED_ACTION, &body(v.clone())).unwrap();
        let r = std::mem::take(&mut m.replies);
        assert_eq!(r.len(), 1);
        assert_eq!((r[0].0, crate::pz::recv::action_reply(&r[0].2[3..]).unwrap()), (a, (7, 2, 4, Some(MOCK_ACTION_MS as i64))));
        // Another player's item, and an id nobody has: Reject, nothing scheduled.
        for item in [5008, 777] {
            send::unequip_action(&mut v, 8, 4, item);
            m.on_packet(200, a, id::NET_TIMED_ACTION, &body(v.clone())).unwrap();
            let r = std::mem::take(&mut m.replies);
            assert_eq!(crate::pz::recv::action_reply(&r[0].2[3..]).unwrap(), (8, 0, 4, None), "item {item}");
        }
        assert_eq!((m.totals.actions_in, m.totals.actions_rejected, m.actions.len()), (3, 2, 1));
        // Another player's character: an error, not an action.
        send::equip_weapon_action(&mut v, 9, 8, 5004);
        assert!(m.on_packet(300, a, id::NET_TIMED_ACTION, &body(v.clone())).is_err());
        // Its time over, and not before: the action ends (Equip to both players, Done to the actor).
        // (These peers have no RakNet connection here, so nothing leaves; the end-to-end test
        // item_actions_run_on_the_mock_and_the_others_see_the_item_equipped sees it arrive.)
        assert_eq!(m.action_tick(100 + MOCK_ACTION_MS - 1, &mut |_, _| {}), 0);
        assert_eq!(m.action_tick(100 + MOCK_ACTION_MS, &mut |_, _| {}), 1);
        assert_eq!((m.totals.actions_done, m.actions.len()), (1, 0));
    }

    #[test]
    fn the_mock_takes_chat_only_as_the_real_server_would_and_never_echoes_it() {
        use super::*;
        use crate::pz::send;
        let addr = |p: u16| SocketAddrV4::new(std::net::Ipv4Addr::LOCALHOST, p);
        let mut m = MockPzServer::new(addr(9));
        for (p, name) in [(1, "K1"), (2, "K2"), (3, "K3")] {
            let q = m.peers.entry(addr(p)).or_default();
            q.in_world = true;
            q.username = name.into();
        }
        let mut v = Vec::new();
        // Say and general from K1, as the client writes them: the two others, never K1.
        for (chat, general) in [(MOCK_CHAT_SAY_ID, false), (MOCK_CHAT_GENERAL_ID, true)] {
            send::chat_message(&mut v, chat, "K1", "K1 0", general);
            m.on_packet(100, addr(1), id::CHAT_MESSAGE_FROM_PLAYER, &v[3..]).unwrap();
            let mut to: Vec<u16> = std::mem::take(&mut m.replies).into_iter().map(|r| r.0.port()).collect();
            to.sort();
            assert_eq!(to, [2, 3]);
        }
        assert_eq!((m.totals.chat_in, m.totals.chat_forwarded), (2, 4));
        // Refused: another player's name as author, a chat it was not put in, say with general's
        // bool, general without it, an empty text.
        for (chat, author, text, general) in [
            (MOCK_CHAT_SAY_ID, "K2", "K1 1", false),
            (0, "K1", "K1 1", false),
            (MOCK_CHAT_SAY_ID, "K1", "K1 1", true),
            (MOCK_CHAT_GENERAL_ID, "K1", "K1 1", false),
            (MOCK_CHAT_SAY_ID, "K1", "", false),
        ] {
            send::chat_message(&mut v, chat, author, text, general);
            assert!(m.on_packet(200, addr(1), id::CHAT_MESSAGE_FROM_PLAYER, &v[3..]).is_err(), "{chat} {author} {text:?} {general}");
        }
        assert!(m.replies.is_empty());
        assert_eq!(m.totals.chat_in, 2);
    }

    #[test]
    fn the_stock_rule_forwards_by_radio_on_a_shared_frequency_within_the_talkers_range() {
        use super::{stock_hears, stock_hears_by};
        let t = [[0, 100, 0, 0], [1000, 5000, 0, 0]];
        let r1 = [[0, 100, 300, 0], [1000, 5000, 300, 0]];
        let r2 = [[0, 100, -300, 0], [2000, 5000, -300, 0]];
        let n = [[0, 100, 10, 0]];
        assert!(stock_hears(&t, &r1, false), "300 tiles, the same frequency: by radio");
        assert!(!stock_hears(&t, &r2, false), "another frequency");
        assert!(stock_hears(&t, &n, false), "10 tiles: direct");
        assert!(!stock_hears(&t, &[[0, 100, 300, 0]], false), "300 tiles, no radio");
        assert!(!stock_hears(&[[0, 100, 0, 0], [1000, 0, 0, 0]], &r1, false), "range 0 matches nothing");
        // The control fault: the rule without radios misses R1 and still hears N.
        assert!(!stock_hears_by(&t, &r1, false, false));
        assert!(stock_hears_by(&t, &n, false, false));
    }
}
