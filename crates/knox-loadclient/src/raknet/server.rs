//! A RakNet 4 server side, sans-IO like the rest of this crate, for the front door
//! (knox-frontdoor's ask 1, 2026-11-29): it terminates real 42.22.2 clients, which speak the
//! game's native libRakNet. The caller owns the socket: [`RakServer::on_udp`] takes each
//! datagram, [`RakServer::poll`] runs the timers, and every datagram to send goes to `out`.
//!
//! What it does, and where the behavior was taken from (real-server capture 1, the stock
//! 42.22.2 server's native RakNet, unless said otherwise):
//! - Open connection request 1 at any of the client's MTU tries (1492, 1200, 576): the reply
//!   carries the MTU the request's length implies, capped at `max_mtu`. Stateless, so a
//!   repeated request 1 is simply answered again. A request 1 shorter than the smallest MTU
//!   is ignored, so no reply is ever larger than the request that caused it.
//! - Open connection request 2: a peer slot is made. A repeat from the same address and guid
//!   while the handshake is under way gets the same reply 2 again; an address or guid that
//!   is connected gets ALREADY_CONNECTED; no slot free gets NO_FREE_INCOMING_CONNECTIONS.
//! - CONNECTION_REQUEST: the password is checked (INVALID_PASSWORD and a close if wrong), then
//!   CONNECTION_REQUEST_ACCEPTED, ReliableOrdered on channel 0 as the native server sends it.
//! - NEW_INCOMING_CONNECTION: the peer is connected, `Event::Connected`, and a connected ping
//!   goes out at once (the native server does the same).
//! - Pings both ways: a pong for every ping; a ping every `ping_ms` (5,000 ms, the native
//!   server's measured interval), both Unreliable.
//! - DISCONNECTION_NOTIFICATION from the client: `Event::Disconnected(ClientLeft)`.
//! - Timeouts: a connected peer silent for `timeout_ms` is dropped (`TimedOut`); a handshake
//!   not finished in `handshake_ms` is dropped silently.
//! - [`RakServer::close`]: DISCONNECTION_NOTIFICATION, ReliableOrdered on channel 0, resent
//!   until acknowledged (as the native server does) or `close_linger_ms` passes.
//! - Messages released together with NEW_INCOMING_CONNECTION (its datagram was lost and the
//!   resend freed what was held behind it) are handled in arrival order, not dropped.
//!
//! Bounds: at most `max_peers` slots, handshakes included; each peer's session is bounded by
//! `reliability` (send queue, window, held and split messages); nothing is kept for an
//! address without a slot.

use super::reliability::{Session, FLAG_VALID};
use super::{control, id, offline, Address, Reliability, MTU_SIZES, OFFLINE_MAGIC};
use crate::wire::Put;
use std::collections::HashMap;
use std::net::SocketAddrV4;

#[derive(Debug, Clone)]
pub struct ServerConfig {
    /// The address the server is reached at (written into ACCEPTED's internal list).
    pub addr: SocketAddrV4,
    pub guid: u64,
    pub protocol: u8,
    /// The connection password as the client sends it (PZ: `PZcrypt.hash(password, true)`,
    /// empty for a server without one).
    pub password: Vec<u8>,
    pub max_peers: usize,
    pub max_mtu: u16,
    pub timeout_ms: u64,
    pub ping_ms: u64,
    pub handshake_ms: u64,
    pub close_linger_ms: u64,
}

impl ServerConfig {
    pub fn new(addr: SocketAddrV4, guid: u64) -> Self {
        ServerConfig {
            addr,
            guid,
            protocol: super::DEFAULT_PROTOCOL_VERSION,
            password: Vec::new(),
            max_peers: 1024,
            max_mtu: MTU_SIZES[0],
            timeout_ms: 10_000,
            ping_ms: 5_000,
            handshake_ms: 10_000,
            close_linger_ms: 1_000,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DisconnectReason {
    ClientLeft,
    TimedOut,
    /// The session could no longer keep its guarantees (send queue overflow and the like).
    Failed(&'static str),
}

#[derive(Debug)]
pub enum Event<'a> {
    Connected { addr: SocketAddrV4, guid: u64, system_index: u16, mtu: u16 },
    User { addr: SocketAddrV4, reliability: Reliability, channel: u8, data: &'a [u8] },
    /// A connected peer is gone (not sent for peers the caller closed itself).
    Disconnected { addr: SocketAddrV4, reason: DisconnectReason },
}

#[derive(Debug, Default, Clone, Copy)]
pub struct ServerStats {
    pub request1: u64,
    pub request2: u64,
    pub refused_protocol: u64,
    pub refused_full: u64,
    pub refused_already: u64,
    pub refused_password: u64,
    pub ignored_offline: u64,
    pub unknown_peer_datagrams: u64,
    pub handshakes_expired: u64,
    pub connected: u64,
    pub client_left: u64,
    pub timed_out: u64,
    pub failed: u64,
    pub closed: u64,
    pub pings_out: u64,
    pub pings_in: u64,
    pub pongs_in: u64,
    pub user_before_connected: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PeerState {
    Handshake { since_ms: u64 },
    Connected,
    Closing { until_ms: u64 },
}

pub struct Peer {
    pub addr: SocketAddrV4,
    pub guid: u64,
    pub system_index: u16,
    pub session: Session,
    pub state: PeerState,
    pub last_ping_ms: u64,
    pub rtt_ms: Option<u64>,
}

pub struct RakServer {
    pub cfg: ServerConfig,
    peers: HashMap<SocketAddrV4, Peer>,
    by_guid: HashMap<u64, SocketAddrV4>,
    free_index: Vec<u16>,
    next_index: u16,
    scratch: Vec<u8>,
    held: Vec<(Reliability, u8, Vec<u8>)>,
    gone: Vec<(SocketAddrV4, Option<DisconnectReason>)>,
    /// Set by a DISCONNECTION_NOTIFICATION while a datagram is handled: the peer is freed only
    /// after that datagram is acknowledged (or the client resends its notification until it
    /// times out, as the native client did before this).
    leaving: Option<Option<DisconnectReason>>,
    pub stats: ServerStats,
}

impl RakServer {
    pub fn new(cfg: ServerConfig) -> Self {
        RakServer {
            cfg,
            peers: HashMap::new(),
            by_guid: HashMap::new(),
            free_index: Vec::new(),
            next_index: 0,
            scratch: Vec::new(),
            held: Vec::new(),
            gone: Vec::new(),
            leaving: None,
            stats: ServerStats::default(),
        }
    }

    /// Peer slots in use, handshakes and closing peers included.
    pub fn peer_count(&self) -> usize {
        self.peers.len()
    }

    pub fn connected_count(&self) -> usize {
        self.peers.values().filter(|p| p.state == PeerState::Connected).count()
    }

    pub fn peer(&self, addr: &SocketAddrV4) -> Option<&Peer> {
        self.peers.get(addr)
    }

    pub fn peers(&self) -> impl Iterator<Item = &Peer> {
        self.peers.values()
    }

    /// Queues a message for a connected peer; false if there is none at `to`.
    pub fn send(&mut self, to: SocketAddrV4, reliability: Reliability, channel: u8, payload: &[u8]) -> bool {
        match self.peers.get_mut(&to) {
            Some(p) if p.state == PeerState::Connected => {
                p.session.send(reliability, channel, payload);
                true
            }
            _ => false,
        }
    }

    /// Closes a peer: DISCONNECTION_NOTIFICATION, resent until acknowledged or
    /// `close_linger_ms` passes; then the slot is freed. No `Disconnected` event follows (the
    /// caller asked for it). False if there is no open peer at `addr`.
    pub fn close(&mut self, now_ms: u64, addr: SocketAddrV4, out: &mut dyn FnMut(SocketAddrV4, &[u8])) -> bool {
        let linger = self.cfg.close_linger_ms;
        let Some(p) = self.peers.get_mut(&addr) else { return false };
        if matches!(p.state, PeerState::Closing { .. }) {
            return false;
        }
        p.session.send(Reliability::ReliableOrdered, 0, &[id::DISCONNECTION_NOTIFICATION]);
        p.state = PeerState::Closing { until_ms: now_ms + linger };
        p.session.poll_transmit(now_ms, &mut |b| out(addr, b));
        self.stats.closed += 1;
        true
    }

    /// One datagram from `from`.
    pub fn on_udp(
        &mut self,
        now_ms: u64,
        from: SocketAddrV4,
        d: &[u8],
        out: &mut dyn FnMut(SocketAddrV4, &[u8]),
        ev: &mut dyn FnMut(Event<'_>),
    ) {
        if d.is_empty() {
            return;
        }
        if d[0] & FLAG_VALID == 0 {
            self.on_offline(now_ms, from, d, out);
            return;
        }
        let Some(p) = self.peers.get_mut(&from) else {
            self.stats.unknown_peer_datagrams += 1;
            return;
        };
        let held = &mut self.held;
        held.clear();
        let state = p.state;
        p.session.on_datagram_with(now_ms, d, &mut |rel, ch, m: &[u8]| {
            if state == PeerState::Connected && id::is_user(m[0]) {
                ev(Event::User { addr: from, reliability: rel, channel: ch, data: m });
            } else {
                // Control messages, and everything before the connection is up, in arrival
                // order: a Login freed together with NEW_INCOMING_CONNECTION comes after it.
                held.push((rel, ch, m.to_vec()));
            }
        });
        let msgs = std::mem::take(&mut self.held);
        self.leaving = None;
        for (rel, ch, m) in &msgs {
            let Some(p) = self.peers.get_mut(&from) else { break };
            if self.leaving.is_some() {
                break; // nothing after the client's goodbye
            }
            if id::is_user(m[0]) {
                if p.state == PeerState::Connected {
                    ev(Event::User { addr: from, reliability: *rel, channel: *ch, data: m });
                } else {
                    self.stats.user_before_connected += 1;
                }
            } else {
                self.on_control(now_ms, from, m, ev);
            }
        }
        self.held = msgs;
        if let Some(p) = self.peers.get_mut(&from) {
            p.session.poll_transmit(now_ms, &mut |b| out(from, b));
            if let Some(reason) = self.leaving.take() {
                self.drop_peer(from, reason, ev);
            } else if let Some(why) = p.session.failure() {
                self.drop_peer(from, Some(DisconnectReason::Failed(why)), ev);
            }
        }
    }

    fn on_offline(&mut self, now_ms: u64, from: SocketAddrV4, d: &[u8], out: &mut dyn FnMut(SocketAddrV4, &[u8])) {
        let guid = self.cfg.guid;
        match d[0] {
            id::OPEN_CONNECTION_REQUEST_1 => {
                let Ok((proto, implied)) = offline::read_request_1(d) else {
                    self.stats.ignored_offline += 1;
                    return;
                };
                if implied < MTU_SIZES[MTU_SIZES.len() - 1] {
                    // Shorter than any real client's request: answering could amplify.
                    self.stats.ignored_offline += 1;
                    return;
                }
                self.stats.request1 += 1;
                if proto != self.cfg.protocol {
                    self.stats.refused_protocol += 1;
                    let s = &mut self.scratch;
                    s.clear();
                    s.put_u8(id::INCOMPATIBLE_PROTOCOL_VERSION);
                    s.put_u8(self.cfg.protocol);
                    s.put_bytes(&OFFLINE_MAGIC);
                    s.put_u64be(guid);
                    out(from, s);
                    return;
                }
                offline::write_reply_1(&mut self.scratch, guid, implied.min(self.cfg.max_mtu));
                out(from, &self.scratch);
            }
            id::OPEN_CONNECTION_REQUEST_2 => {
                let Ok((_dialled, mtu, client_guid)) = offline::read_request_2(d) else {
                    self.stats.ignored_offline += 1;
                    return;
                };
                self.stats.request2 += 1;
                let mtu = mtu.clamp(MTU_SIZES[MTU_SIZES.len() - 1], self.cfg.max_mtu);
                if let Some(p) = self.peers.get(&from) {
                    if p.guid == client_guid && matches!(p.state, PeerState::Handshake { .. }) {
                        // Our reply 2 was lost: the same answer again.
                        let m = p.session.mtu();
                        offline::write_reply_2(&mut self.scratch, guid, Address::V4(from), m);
                        out(from, &self.scratch);
                    } else {
                        self.refuse(from, id::ALREADY_CONNECTED, out);
                    }
                    return;
                }
                if self.by_guid.contains_key(&client_guid) {
                    self.refuse(from, id::ALREADY_CONNECTED, out);
                    return;
                }
                if self.peers.len() >= self.cfg.max_peers {
                    self.stats.refused_full += 1;
                    self.refuse(from, id::NO_FREE_INCOMING_CONNECTIONS, out);
                    return;
                }
                let system_index = self.free_index.pop().unwrap_or_else(|| {
                    self.next_index += 1;
                    self.next_index - 1
                });
                self.peers.insert(
                    from,
                    Peer {
                        addr: from,
                        guid: client_guid,
                        system_index,
                        session: Session::new(mtu, now_ms),
                        state: PeerState::Handshake { since_ms: now_ms },
                        last_ping_ms: now_ms,
                        rtt_ms: None,
                    },
                );
                self.by_guid.insert(client_guid, from);
                offline::write_reply_2(&mut self.scratch, guid, Address::V4(from), mtu);
                out(from, &self.scratch);
            }
            _ => self.stats.ignored_offline += 1,
        }
    }

    /// `id | magic | server guid`, the layout of the native refusals.
    fn refuse(&mut self, to: SocketAddrV4, why: u8, out: &mut dyn FnMut(SocketAddrV4, &[u8])) {
        if why == id::ALREADY_CONNECTED {
            self.stats.refused_already += 1;
        }
        let s = &mut self.scratch;
        s.clear();
        s.put_u8(why);
        s.put_bytes(&OFFLINE_MAGIC);
        s.put_u64be(self.cfg.guid);
        out(to, s);
    }

    fn on_control(&mut self, now_ms: u64, from: SocketAddrV4, m: &[u8], ev: &mut dyn FnMut(Event<'_>)) {
        let (server_addr, linger) = (self.cfg.addr, self.cfg.close_linger_ms);
        let Some(p) = self.peers.get_mut(&from) else { return };
        match m[0] {
            id::CONNECTION_REQUEST => {
                if !matches!(p.state, PeerState::Handshake { .. }) {
                    return;
                }
                let Ok(r) = control::read_connection_request(m) else { return };
                if r.password != self.cfg.password.as_slice() {
                    self.stats.refused_password += 1;
                    p.session.send(Reliability::Reliable, 0, &[id::INVALID_PASSWORD]);
                    p.state = PeerState::Closing { until_ms: now_ms + linger };
                    return;
                }
                let a = control::Accepted {
                    client_addr: Address::V4(from),
                    system_index: p.system_index,
                    internal: control::internal_list(Address::V4(server_addr)),
                    request_time: r.time,
                    server_time: now_ms,
                };
                control::write_accepted(&mut self.scratch, &a);
                p.session.send(Reliability::ReliableOrdered, 0, &self.scratch);
            }
            id::NEW_INCOMING_CONNECTION => {
                if matches!(p.state, PeerState::Handshake { .. }) {
                    p.state = PeerState::Connected;
                    p.last_ping_ms = now_ms;
                    control::write_ping(&mut self.scratch, now_ms);
                    p.session.send(Reliability::Unreliable, 0, &self.scratch);
                    self.stats.pings_out += 1;
                    self.stats.connected += 1;
                    let (guid, system_index, mtu) = (p.guid, p.system_index, p.session.mtu());
                    ev(Event::Connected { addr: from, guid, system_index, mtu });
                }
            }
            id::CONNECTED_PING => {
                self.stats.pings_in += 1;
                if let Ok(t) = control::read_ping(m) {
                    control::write_pong(&mut self.scratch, t, now_ms);
                    p.session.send(Reliability::Unreliable, 0, &self.scratch);
                }
            }
            id::CONNECTED_PONG => {
                self.stats.pongs_in += 1;
                if let Ok(t) = control::read_ping(m) {
                    p.rtt_ms = Some(now_ms.saturating_sub(t));
                }
            }
            id::DISCONNECTION_NOTIFICATION => {
                let was = p.state;
                if was == PeerState::Connected {
                    self.stats.client_left += 1;
                }
                // Freed by `on_udp` once this datagram is acknowledged.
                self.leaving = Some((was == PeerState::Connected).then_some(DisconnectReason::ClientLeft));
            }
            _ => {}
        }
    }

    /// Frees a slot; `reason` set means the caller is told (`Event::Disconnected`).
    fn drop_peer(&mut self, addr: SocketAddrV4, reason: Option<DisconnectReason>, ev: &mut dyn FnMut(Event<'_>)) {
        if let Some(p) = self.peers.remove(&addr) {
            self.by_guid.remove(&p.guid);
            self.free_index.push(p.system_index);
            if let Some(r) = reason {
                if let DisconnectReason::Failed(_) = r {
                    self.stats.failed += 1;
                }
                ev(Event::Disconnected { addr, reason: r });
            }
        }
    }

    /// Timers: resends and ACKs, pings, timeouts, expired handshakes, closes that are done.
    /// Sends what one peer has queued now: its ACKs (and NAKs), resends that are due, and new
    /// frames, as `poll` would for it, but for that peer alone and without its timers (pings,
    /// timeouts, expiry stay in `poll`). For a relay that wants each client's messages out as
    /// soon as they are queued rather than at the end of a pass over every peer (knox-frontdoor).
    /// False if there is no such peer. A session that fails here is dropped by the next `poll`.
    /// Never called, the server's output is what it was.
    pub fn flush_peer(&mut self, now_ms: u64, to: SocketAddrV4, out: &mut dyn FnMut(SocketAddrV4, &[u8])) -> bool {
        match self.peers.get_mut(&to) {
            Some(p) => {
                p.session.poll_transmit(now_ms, &mut |b| out(to, b));
                true
            }
            None => false,
        }
    }

    pub fn poll(&mut self, now_ms: u64, out: &mut dyn FnMut(SocketAddrV4, &[u8]), ev: &mut dyn FnMut(Event<'_>)) {
        let cfg = &self.cfg;
        let mut gone = std::mem::take(&mut self.gone);
        gone.clear();
        for (&a, p) in self.peers.iter_mut() {
            match p.state {
                PeerState::Handshake { since_ms } if now_ms.saturating_sub(since_ms) > cfg.handshake_ms => {
                    self.stats.handshakes_expired += 1;
                    gone.push((a, None));
                    continue;
                }
                PeerState::Connected if now_ms.saturating_sub(p.session.last_receive_ms) > cfg.timeout_ms => {
                    self.stats.timed_out += 1;
                    gone.push((a, Some(DisconnectReason::TimedOut)));
                    continue;
                }
                PeerState::Connected if now_ms.saturating_sub(p.last_ping_ms) >= cfg.ping_ms => {
                    p.last_ping_ms = now_ms;
                    control::write_ping(&mut self.scratch, now_ms);
                    p.session.send(Reliability::Unreliable, 0, &self.scratch);
                    self.stats.pings_out += 1;
                }
                PeerState::Closing { until_ms } if now_ms >= until_ms || p.session.unacked() + p.session.queued() == 0 => {
                    p.session.poll_transmit(now_ms, &mut |b| out(a, b));
                    gone.push((a, None));
                    continue;
                }
                _ => {}
            }
            p.session.poll_transmit(now_ms, &mut |b| out(a, b));
            if let Some(why) = p.session.failure() {
                let reason = (p.state == PeerState::Connected).then_some(DisconnectReason::Failed(why));
                gone.push((a, reason));
            }
        }
        for &(a, r) in &gone {
            self.drop_peer(a, r, ev);
        }
        self.gone = gone;
    }
}

#[cfg(test)]
mod tests {
    use super::super::client::{CloseReason, Event as CEvent, RakClient, State};
    use super::*;
    use std::net::Ipv4Addr;

    fn addr(p: u16) -> SocketAddrV4 {
        SocketAddrV4::new(Ipv4Addr::LOCALHOST, p)
    }

    /// One client against the server, in memory, with optional loss and a hook each step.
    struct Wire {
        c: RakClient,
        s: RakServer,
        to_s: Vec<Vec<u8>>,
        to_c: Vec<Vec<u8>>,
        server_ev: Vec<String>,
        client_ev: Vec<String>,
        now: u64,
    }

    impl Wire {
        fn new(cfg: ServerConfig, password: &[u8]) -> Wire {
            let c = RakClient::new(42, cfg.addr, addr(50000), password);
            Wire { c, s: RakServer::new(cfg), to_s: Vec::new(), to_c: Vec::new(), server_ev: Vec::new(), client_ev: Vec::new(), now: 0 }
        }
        fn start(&mut self) {
            let to_s = &mut self.to_s;
            self.c.start(0, &mut |d| to_s.push(d.to_vec()));
        }
        /// One 10 ms step; `lose_s`/`lose_c` decide per datagram whether it is lost.
        fn step(&mut self, lose_s: &mut dyn FnMut(&[u8]) -> bool, lose_c: &mut dyn FnMut(&[u8]) -> bool) {
            self.now += 10;
            let now = self.now;
            let ca = self.c.local;
            let (to_c, sev) = (&mut self.to_c, &mut self.server_ev);
            for d in std::mem::take(&mut self.to_s) {
                if lose_s(&d) {
                    continue;
                }
                self.s.on_udp(now, ca, &d, &mut |_, b| to_c.push(b.to_vec()), &mut |e| sev.push(fmt_s(&e)));
            }
            self.s.poll(now, &mut |_, b| to_c.push(b.to_vec()), &mut |e| sev.push(fmt_s(&e)));
            let (to_s, cev) = (&mut self.to_s, &mut self.client_ev);
            for d in std::mem::take(&mut self.to_c) {
                if lose_c(&d) {
                    continue;
                }
                self.c.on_udp(now, &d, &mut |b| to_s.push(b.to_vec()), &mut |e| cev.push(fmt_c(&e)));
            }
            self.c.poll(now, &mut |b| to_s.push(b.to_vec()), &mut |e| cev.push(fmt_c(&e)));
        }
        fn run_until(&mut self, steps: u64, mut done: impl FnMut(&Wire) -> bool) -> bool {
            for _ in 0..steps {
                self.step(&mut |_| false, &mut |_| false);
                if done(self) {
                    return true;
                }
            }
            false
        }
    }

    fn fmt_s(e: &Event<'_>) -> String {
        match e {
            Event::Connected { system_index, mtu, .. } => format!("connected {system_index} {mtu}"),
            Event::User { reliability, channel, data, .. } => format!("user {reliability:?} {channel} {data:02x?}"),
            Event::Disconnected { reason, .. } => format!("disconnected {reason:?}"),
        }
    }

    fn fmt_c(e: &CEvent<'_>) -> String {
        match e {
            CEvent::Connected { .. } => "connected".into(),
            CEvent::User(m) => format!("user {m:02x?}"),
            CEvent::Closed(r) => format!("closed {r:?}"),
        }
    }

    fn cfg() -> ServerConfig {
        ServerConfig::new(addr(27421), 7)
    }

    #[test]
    fn connects_exchanges_and_the_client_leaves() {
        let mut w = Wire::new(cfg(), b"");
        w.start();
        assert!(w.run_until(100, |w| w.c.is_connected() && w.s.connected_count() == 1));
        assert_eq!(w.server_ev, vec!["connected 0 1492"]);
        assert!(w.c.send(Reliability::ReliableOrdered, 9, &[id::USER_PACKET, 1, 2]));
        assert!(w.s.send(w.c.local, Reliability::Reliable, 0, &[id::USER_PACKET, 3]));
        assert!(w.run_until(50, |w| w.server_ev.len() == 2 && w.client_ev.len() == 2));
        assert_eq!(w.server_ev[1], "user ReliableOrdered 9 [86, 01, 02]");
        assert_eq!(w.client_ev[1], "user [86, 03]");
        // Pings both ways: the server's first ping went out at the connection, and was answered.
        assert!(w.s.stats.pings_out >= 1 && w.s.stats.pongs_in >= 1);
        assert!(w.c.stats.pings_in >= 1);
        let ca = w.c.local;
        assert!(w.s.peer(&ca).unwrap().rtt_ms.is_some());
        let (now, to_s) = (w.now, &mut w.to_s);
        w.c.disconnect(now, &mut |d| to_s.push(d.to_vec()));
        let mut acked = false;
        for _ in 0..50 {
            w.step(&mut |_| false, &mut |d| {
                acked |= d[0] & 0xc0 == 0xc0; // an ACK datagram to the leaving client
                false
            });
            if w.s.peer_count() == 0 {
                break;
            }
        }
        assert!(acked, "the goodbye was acknowledged before the slot was freed");
        assert_eq!(w.s.peer_count(), 0);
        assert_eq!(w.server_ev.last().unwrap(), "disconnected ClientLeft");
        assert_eq!(w.s.stats.client_left, 1);
    }

    #[test]
    fn the_server_pings_every_period_and_a_silent_client_times_out() {
        let mut c = cfg();
        c.ping_ms = 200;
        c.timeout_ms = 1_000;
        let mut w = Wire::new(c, b"");
        w.start();
        assert!(w.run_until(100, |w| w.c.is_connected()));
        let pings = w.s.stats.pings_out;
        w.run_until(100, |_| false);
        assert!(w.s.stats.pings_out >= pings + 4, "about one ping each 200 ms: {} -> {}", pings, w.s.stats.pings_out);
        // The client goes silent: everything it sends is lost.
        for _ in 0..150 {
            w.step(&mut |_| true, &mut |_| false);
        }
        assert_eq!(w.s.peer_count(), 0);
        assert_eq!(w.server_ev.last().unwrap(), "disconnected TimedOut");
    }

    #[test]
    fn close_sends_the_notification_until_it_is_acknowledged() {
        let mut w = Wire::new(cfg(), b"");
        w.start();
        assert!(w.run_until(100, |w| w.c.is_connected()));
        let (now, ca) = (w.now, w.c.local);
        let to_c = &mut w.to_c;
        let mut lost_first = true;
        assert!(w.s.close(now, ca, &mut |_, b| to_c.push(b.to_vec())));
        assert!(!w.s.send(ca, Reliability::Reliable, 0, &[id::USER_PACKET]), "no sends to a closing peer");
        // The notification's first datagram is lost: it is resent.
        for _ in 0..200 {
            w.step(&mut |_| false, &mut |d| {
                let lose = lost_first && d[0] & FLAG_VALID != 0 && d[0] & 0x60 == 0;
                lost_first &= !lose;
                lose
            });
            if w.s.peer_count() == 0 && w.c.is_closed() {
                break;
            }
        }
        assert!(!lost_first, "the scenario ran");
        assert_eq!(w.c.state, State::Closed(CloseReason::ServerDisconnected));
        assert_eq!(w.s.peer_count(), 0);
        assert!(!w.server_ev.iter().any(|e| e.starts_with("disconnected")), "no event for a close the caller made");
    }

    #[test]
    fn a_login_released_with_new_incoming_is_delivered() {
        let mut w = Wire::new(cfg(), b"");
        w.start();
        let (mut dropped, mut sent) = (false, false);
        for _ in 0..300 {
            w.step(
                &mut |d| {
                    let n = (d.len() >= 4 && d[0] & 0x80 != 0 && d[0] & 0x60 == 0).then(|| d[1] as u32 | (d[2] as u32) << 8);
                    let lose = !dropped && n == Some(1);
                    dropped |= lose;
                    lose
                },
                &mut |_| false,
            );
            if w.c.is_connected() && !sent {
                sent = w.c.send(Reliability::ReliableOrdered, 0, &[id::USER_PACKET, 0xAB]);
            }
            if w.server_ev.iter().any(|e| e.starts_with("user")) {
                break;
            }
        }
        assert!(dropped && sent);
        assert_eq!(w.server_ev, vec!["connected 0 1492", "user ReliableOrdered 0 [86, ab]"]);
        assert_eq!(w.s.stats.user_before_connected, 0);
    }

    #[test]
    fn request_1_at_each_mtu_and_never_amplified() {
        let mut s = RakServer::new(cfg());
        let mut req = Vec::new();
        for &mtu in &MTU_SIZES {
            offline::write_request_1(&mut req, 6, mtu);
            let mut got = Vec::new();
            s.on_udp(0, addr(50001), &req, &mut |_, b| got.push(b.to_vec()), &mut |_| {});
            s.on_udp(1, addr(50001), &req, &mut |_, b| got.push(b.to_vec()), &mut |_| {}); // repeated
            assert_eq!(got.len(), 2, "answered both times");
            for g in &got {
                assert_eq!(offline::read_reply_1(g).unwrap().mtu, mtu);
                assert!(g.len() <= req.len());
            }
        }
        // A request 1 shorter than the smallest MTU gets nothing.
        offline::write_request_1(&mut req, 6, 400);
        let mut got = 0;
        s.on_udp(2, addr(50001), &req, &mut |_, _| got += 1, &mut |_| {});
        assert_eq!((got, s.stats.ignored_offline), (0, 1));
        // A client that offers more than the server's cap gets the cap.
        let mut small = RakServer::new(ServerConfig { max_mtu: 1200, ..cfg() });
        offline::write_request_1(&mut req, 6, 1492);
        let mut r = Vec::new();
        small.on_udp(0, addr(50001), &req, &mut |_, b| r = b.to_vec(), &mut |_| {});
        assert_eq!(offline::read_reply_1(&r).unwrap().mtu, 1200);
    }

    #[test]
    fn a_lost_reply_2_is_answered_again_and_refusals_are_native_shaped() {
        let mut s = RakServer::new(ServerConfig { max_peers: 1, ..cfg() });
        let mut req = Vec::new();
        offline::write_request_2(&mut req, Address::V4(addr(27421)), 1492, 0xAA);
        let mut got = Vec::new();
        s.on_udp(0, addr(50001), &req, &mut |_, b| got.push(b.to_vec()), &mut |_| {});
        s.on_udp(5, addr(50001), &req, &mut |_, b| got.push(b.to_vec()), &mut |_| {});
        assert_eq!(got.len(), 2);
        assert_eq!(got[0], got[1], "the same reply 2 again");
        assert_eq!(s.peer_count(), 1);
        // The same guid from elsewhere, and a second client with no slot left.
        let mut r = Vec::new();
        s.on_udp(6, addr(50002), &req, &mut |_, b| r = b.to_vec(), &mut |_| {});
        assert_eq!((r[0], &r[1..17], r.len()), (id::ALREADY_CONNECTED, &OFFLINE_MAGIC[..], 25));
        offline::write_request_2(&mut req, Address::V4(addr(27421)), 1492, 0xBB);
        s.on_udp(7, addr(50003), &req, &mut |_, b| r = b.to_vec(), &mut |_| {});
        assert_eq!(r[0], id::NO_FREE_INCOMING_CONNECTIONS);
        assert_eq!(s.stats.refused_full, 1);
        // A handshake never finished is dropped.
        s.poll(20_000, &mut |_, _| {}, &mut |_| {});
        assert_eq!((s.peer_count(), s.stats.handshakes_expired), (0, 1));
    }

    #[test]
    fn wrong_protocol_and_wrong_password_are_refused() {
        let mut w = Wire::new(cfg(), b"");
        w.c.protocol = 5;
        w.start();
        w.run_until(100, |w| w.c.is_closed());
        assert_eq!(w.c.state, State::Closed(CloseReason::IncompatibleProtocol(6)));
        let mut w = Wire::new(ServerConfig { password: b"secret".to_vec(), ..cfg() }, b"nope");
        w.start();
        w.run_until(200, |w| w.c.is_closed());
        assert_eq!(w.c.state, State::Closed(CloseReason::Refused(id::INVALID_PASSWORD)));
        assert_eq!(w.s.stats.refused_password, 1);
        assert!(w.server_ev.is_empty());
        // Control: the right password connects.
        let mut w = Wire::new(ServerConfig { password: b"secret".to_vec(), ..cfg() }, b"secret");
        w.start();
        assert!(w.run_until(100, |w| w.c.is_connected()));
    }

    #[test]
    fn slots_are_reused_and_bounded() {
        let mut s = RakServer::new(ServerConfig { max_peers: 3, ..cfg() });
        let mut req = Vec::new();
        for k in 0..10u16 {
            offline::write_request_2(&mut req, Address::V4(addr(27421)), 1492, 1000 + k as u64);
            s.on_udp(0, addr(51000 + k), &req, &mut |_, _| {}, &mut |_| {});
        }
        assert_eq!(s.peer_count(), 3);
        assert_eq!(s.stats.refused_full, 7);
        let idx: Vec<u16> = { let mut v: Vec<u16> = s.peers().map(|p| p.system_index).collect(); v.sort(); v };
        assert_eq!(idx, vec![0, 1, 2]);
        s.poll(20_000, &mut |_, _| {}, &mut |_| {});
        offline::write_request_2(&mut req, Address::V4(addr(27421)), 1492, 2000);
        s.on_udp(20_001, addr(52000), &req, &mut |_, _| {}, &mut |_| {});
        assert!(s.peer(&addr(52000)).unwrap().system_index <= 2, "a freed index is used again");
    }
    /// knox-frontdoor's "send as you go": `flush_peer` sends one peer's queue now and nothing of
    /// another's. Two servers get the same two connections and the same messages; one flushes
    /// peer A before its poll, the other only polls. Each peer's datagrams are byte for byte the
    /// same on both (A's only sooner); B's are untouched by A's flush (control: B still queued).
    #[test]
    fn flush_peer_sends_one_peers_queue_and_changes_no_bytes() {
        type Sent = Vec<(SocketAddrV4, Vec<u8>)>;
        let run = |flush_first: bool| -> (Sent, Sent, usize) {
            let mut s = RakServer::new(ServerConfig::new(addr(27450), 9));
            let mut clients = [RakClient::new(1, addr(27450), addr(51001), b""), RakClient::new(2, addr(27450), addr(51002), b"")];
            let mut to_s: Vec<(SocketAddrV4, Vec<u8>)> = Vec::new();
            for c in clients.iter_mut() {
                let a = c.local;
                c.start(0, &mut |d| to_s.push((a, d.to_vec())));
            }
            for step in 0..200u64 {
                let now = step * 5;
                let mut to_c: Vec<(SocketAddrV4, Vec<u8>)> = Vec::new();
                for (a, d) in std::mem::take(&mut to_s) {
                    s.on_udp(now, a, &d, &mut |t, b| to_c.push((t, b.to_vec())), &mut |_| {});
                }
                s.poll(now, &mut |t, b| to_c.push((t, b.to_vec())), &mut |_| {});
                for c in clients.iter_mut() {
                    let a = c.local;
                    for (_, d) in to_c.iter().filter(|(t, _)| *t == a) {
                        c.on_udp(now, d, &mut |b| to_s.push((a, b.to_vec())), &mut |_| {});
                    }
                    c.poll(now, &mut |b| to_s.push((a, b.to_vec())), &mut |_| {});
                }
                if clients.iter().all(|c| c.is_connected()) && s.connected_count() == 2 && to_s.is_empty() {
                    break;
                }
            }
            assert_eq!(s.connected_count(), 2);
            let (a, b) = (clients[0].local, clients[1].local);
            for k in 0..5u8 {
                s.send(a, Reliability::ReliableOrdered, 0, &[id::USER_PACKET, 0xA0, k]);
                s.send(b, Reliability::ReliableOrdered, 0, &[id::USER_PACKET, 0xB0, k]);
            }
            let mut early = Vec::new();
            let mut b_queued = 0;
            if flush_first {
                assert!(s.flush_peer(2_000, a, &mut |t, d| early.push((t, d.to_vec()))));
                b_queued = s.peer(&b).unwrap().session.queued();
                assert!(!s.flush_peer(2_000, addr(59999), &mut |_, _| panic!("no such peer")));
            }
            let mut late = Vec::new();
            s.poll(2_000, &mut |t, d| late.push((t, d.to_vec())), &mut |_| {});
            (early, late, b_queued)
        };
        let (early, late, b_queued) = run(true);
        let (_, plain, _) = run(false);
        let a = addr(51001);
        assert!(!early.is_empty() && early.iter().all(|(t, _)| *t == a), "the flush sent A's datagrams only");
        assert!(b_queued > 0, "B's messages still queued after A's flush");
        let pick = |v: &[(SocketAddrV4, Vec<u8>)], who: SocketAddrV4| v.iter().filter(|(t, _)| *t == who).map(|(_, d)| d.clone()).collect::<Vec<_>>();
        let mut flushed: Vec<(SocketAddrV4, Vec<u8>)> = early.clone();
        flushed.extend(late.iter().cloned());
        assert_eq!(pick(&flushed, a), pick(&plain, a), "A's datagrams byte for byte the same, only sooner");
        assert_eq!(pick(&late, addr(51002)), pick(&plain, addr(51002)), "B's untouched");
        assert!(pick(&late, a).is_empty(), "nothing of A's left for the poll");
    }
}
