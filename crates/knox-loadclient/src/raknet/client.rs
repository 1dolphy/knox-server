//! One RakNet client connection: the offline handshake, the connection request, then a
//! connected [`Session`]. No socket inside: the caller feeds datagrams in and sends what
//! comes out, so thousands of these can share a few threads.

use super::reliability::{FLAG_VALID, Session};
use super::{control, id, offline, Address, Reliability, DEFAULT_PROTOCOL_VERSION, MTU_SIZES};
use crate::wire::Reader;
use std::net::SocketAddrV4;

/// RakPeer::Connect defaults: 12 attempts, 500 ms apart, MTU stepping down every 4.
const CONNECT_ATTEMPTS: u32 = 12;
const ATTEMPT_INTERVAL_MS: u64 = 500;
const ACCEPT_TIMEOUT_MS: u64 = 10_000;
/// A reliable ping this often keeps both sides' dead-connection detectors quiet.
const KEEPALIVE_MS: u64 = 3_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CloseReason {
    /// No offline reply after every attempt.
    NoReply,
    IncompatibleProtocol(u8),
    /// Refused by the server with this RakNet message ID (banned, no free slots, ...).
    Refused(u8),
    /// The server's security flag was set; this client does not do libcat security.
    SecurityRequired,
    AcceptTimeout,
    ServerDisconnected,
    /// No datagram from the server for the timeout period.
    Timeout,
    /// We closed it.
    Local,
    /// The reliability session failed (send queue overflow, broken invariant); see
    /// `Session::failure`.
    Internal(&'static str),
}

impl CloseReason {
    pub fn describe(&self) -> String {
        match self {
            CloseReason::NoReply => "no reply to open-connection requests".into(),
            CloseReason::IncompatibleProtocol(v) => format!("incompatible protocol (server wants {v})"),
            CloseReason::Refused(i) => format!("refused: {} ({i})", id::name(*i)),
            CloseReason::SecurityRequired => "server requires RakNet security".into(),
            CloseReason::AcceptTimeout => "connection request not accepted in time".into(),
            CloseReason::ServerDisconnected => "server sent disconnection notification".into(),
            CloseReason::Timeout => "server silent past timeout".into(),
            CloseReason::Local => "closed locally".into(),
            CloseReason::Internal(why) => format!("internal: {why}"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum State {
    Idle,
    /// Sending open-connection request 1 (and 2 once reply 1 arrived).
    Opening { attempts: u32, next_ms: u64, reply1: Option<offline::Reply1> },
    /// Connection request sent inside the reliability layer, waiting for acceptance.
    Requesting { since_ms: u64 },
    Connected,
    Closed(CloseReason),
}

pub enum Event<'a> {
    Connected { system_index: u16, mtu: u16 },
    /// A message for the application (`id::is_user`): a Project Zomboid packet (134) or a
    /// RakVoice message (44 to 47).
    User(&'a [u8]),
    Closed(CloseReason),
}

/// Called with each user packet (reliability, channel, bytes after the RakNet header).
pub type UserFn<'a> = dyn FnMut(Reliability, u8, &[u8]) + 'a;

#[derive(Debug, Default, Clone, Copy)]
pub struct ClientStats {
    pub pings_in: u64,
    pub pongs_in: u64,
    pub last_rtt_ms: u64,
    pub control_in: u64,
    /// Round trips by bucket (`link::RTT_EDGES_MS`), one per connected pong.
    pub rtt_hist: [u32; crate::link::RTT_BUCKETS],
    /// User messages that arrived before the connection was accepted (dropped).
    pub user_before_connected: u64,
}

/// How long a coalescing client holds its ACKs after the first datagram they cover. The game's
/// libRakNet, measured (verify/ack_native.sh): 400 datagrams 1 ms apart drew 35 ACK datagrams,
/// one about every 11 ms; 400 at once, 1.
pub const ACK_DELAY_MS: u64 = 10;

pub struct RakClient {
    pub guid: u64,
    pub server: SocketAddrV4,
    pub local: SocketAddrV4,
    pub protocol: u8,
    password: Vec<u8>,
    pub state: State,
    pub session: Option<Session>,
    pub server_guid: u64,
    pub system_index: u16,
    pub timeout_ms: u64,
    last_keepalive_ms: u64,
    scratch: Vec<u8>,
    ctl_in: Vec<u8>, // control messages delivered during a datagram, length-prefixed
    /// Off (the default): every datagram is answered at once, its ACK in a datagram of its own.
    /// On (`set_coalesce_acks`): `on_udp` only records what came in; ACKs are held until
    /// `ACK_DELAY_MS` after the first datagram they cover and then sent as one run of ranges, by
    /// whichever `flush` or `poll` comes after that. The game's own libRakNet does the same
    /// (verify/ack_native.sh). The caller then must call `poll` (or `flush`) at least every few
    /// ms, as it does for its timers, and after draining its socket.
    coalesce_acks: bool,
    pub stats: ClientStats,
}

impl RakClient {
    pub fn new(guid: u64, server: SocketAddrV4, local: SocketAddrV4, password: &[u8]) -> Self {
        RakClient {
            guid,
            server,
            local,
            protocol: DEFAULT_PROTOCOL_VERSION,
            password: password.to_vec(),
            state: State::Idle,
            session: None,
            server_guid: 0,
            system_index: 0,
            timeout_ms: 30_000,
            last_keepalive_ms: 0,
            scratch: Vec::new(),
            ctl_in: Vec::new(),
            coalesce_acks: false,
            stats: ClientStats::default(),
        }
    }

    /// Coalesce ACKs as RakNet does, held up to `ACK_DELAY_MS` (see the field). Off by
    /// default, so a caller that does not poll often keeps r11's behaviour.
    pub fn set_coalesce_acks(&mut self, on: bool) {
        self.coalesce_acks = on;
        if let Some(sess) = self.session.as_mut() {
            sess.set_ack_delay_ms(if on { ACK_DELAY_MS } else { 0 });
        }
    }

    pub fn coalesces_acks(&self) -> bool {
        self.coalesce_acks
    }

    /// Sends what is due: the answers the datagrams since the last transmit owe (pongs, frames
    /// queued), and with ACKs coalesced, the ACK once it is due (one run of ranges, split only
    /// where the ranges pass the MTU). `poll` does it too, with its timers.
    pub fn flush(&mut self, now_ms: u64, out: &mut dyn FnMut(&[u8]), ev: &mut dyn FnMut(Event<'_>)) {
        if matches!(self.state, State::Requesting { .. } | State::Connected)
            && let Some(s) = self.session.as_mut()
        {
            s.poll_transmit(now_ms, out);
        }
        self.close_if_failed(ev);
    }

    pub fn is_connected(&self) -> bool {
        self.state == State::Connected
    }

    pub fn is_closed(&self) -> bool {
        matches!(self.state, State::Closed(_))
    }

    fn mtu_for_attempt(attempts: u32) -> u16 {
        let per = (CONNECT_ATTEMPTS / MTU_SIZES.len() as u32).max(1);
        MTU_SIZES[((attempts / per) as usize).min(MTU_SIZES.len() - 1)]
    }

    pub fn start(&mut self, now_ms: u64, out: &mut dyn FnMut(&[u8])) {
        self.state = State::Opening { attempts: 0, next_ms: now_ms, reply1: None };
        self.poll(now_ms, out, &mut |_| {});
    }

    /// Queues a message for the server (only while connected).
    pub fn send(&mut self, reliability: Reliability, channel: u8, payload: &[u8]) -> bool {
        match (&self.state, self.session.as_mut()) {
            (State::Connected, Some(s)) => {
                s.send(reliability, channel, payload);
                true
            }
            _ => false,
        }
    }

    /// Sends a disconnection notification and marks the connection closed.
    pub fn disconnect(&mut self, now_ms: u64, out: &mut dyn FnMut(&[u8])) {
        if let (State::Connected, Some(s)) = (&self.state, self.session.as_mut()) {
            s.send(Reliability::ReliableOrdered, 0, &[id::DISCONNECTION_NOTIFICATION]);
            s.poll_transmit(now_ms, out);
        }
        self.state = State::Closed(CloseReason::Local);
    }

    fn close(&mut self, reason: CloseReason, ev: &mut dyn FnMut(Event<'_>)) {
        if !self.is_closed() {
            self.state = State::Closed(reason.clone());
            ev(Event::Closed(reason));
        }
    }

    /// Timers: handshake retries, keepalive, resends, timeouts. Call often (every few ms).
    pub fn poll(&mut self, now_ms: u64, out: &mut dyn FnMut(&[u8]), ev: &mut dyn FnMut(Event<'_>)) {
        match self.state.clone() {
            State::Opening { attempts, next_ms, reply1 } => {
                if now_ms < next_ms {
                    return;
                }
                if attempts >= CONNECT_ATTEMPTS {
                    self.close(CloseReason::NoReply, ev);
                    return;
                }
                match reply1 {
                    None => {
                        offline::write_request_1(&mut self.scratch, self.protocol, Self::mtu_for_attempt(attempts));
                    }
                    Some(r1) => {
                        offline::write_request_2(&mut self.scratch, Address::V4(self.server), r1.mtu, self.guid);
                    }
                }
                out(&self.scratch);
                self.state = State::Opening { attempts: attempts + 1, next_ms: now_ms + ATTEMPT_INTERVAL_MS, reply1 };
            }
            State::Requesting { since_ms } => {
                if now_ms.saturating_sub(since_ms) > ACCEPT_TIMEOUT_MS {
                    self.close(CloseReason::AcceptTimeout, ev);
                    return;
                }
                if let Some(s) = self.session.as_mut() {
                    s.poll_transmit(now_ms, out);
                }
            }
            State::Connected => {
                let s = self.session.as_mut().expect("connected without session");
                if now_ms.saturating_sub(s.last_receive_ms) > self.timeout_ms {
                    self.close(CloseReason::Timeout, ev);
                    return;
                }
                if now_ms.saturating_sub(self.last_keepalive_ms) >= KEEPALIVE_MS {
                    self.last_keepalive_ms = now_ms;
                    control::write_ping(&mut self.scratch, now_ms);
                    s.send(Reliability::Reliable, 0, &self.scratch);
                }
                s.poll_transmit(now_ms, out);
            }
            State::Idle | State::Closed(_) => {}
        }
        self.close_if_failed(ev);
    }

    /// A failed session cannot keep its guarantees: close the connection (the server then
    /// times the slot out; nothing more is sent on a failed session).
    fn close_if_failed(&mut self, ev: &mut dyn FnMut(Event<'_>)) {
        if let Some(why) = self.session.as_ref().and_then(|s| s.failure()) {
            self.close(CloseReason::Internal(why), ev);
        }
    }

    /// One UDP datagram from the server.
    pub fn on_udp(
        &mut self,
        now_ms: u64,
        data: &[u8],
        out: &mut dyn FnMut(&[u8]),
        ev: &mut dyn FnMut(Event<'_>),
    ) {
        self.on_udp_inner(now_ms, data, out, ev, None);
    }

    /// The same, but each user message goes to `user` with its reliability and ordering
    /// channel (0 for unordered ones) instead of to `ev` as `Event::User`; every other event
    /// still goes to `ev`. For a relay that sends each message on with its own class.
    pub fn on_udp_meta(
        &mut self,
        now_ms: u64,
        data: &[u8],
        out: &mut dyn FnMut(&[u8]),
        ev: &mut dyn FnMut(Event<'_>),
        user: &mut dyn FnMut(Reliability, u8, &[u8]),
    ) {
        self.on_udp_inner(now_ms, data, out, ev, Some(user));
    }

    fn on_udp_inner(
        &mut self,
        now_ms: u64,
        data: &[u8],
        out: &mut dyn FnMut(&[u8]),
        ev: &mut dyn FnMut(Event<'_>),
        mut user: Option<&mut UserFn<'_>>,
    ) {
        if data.is_empty() || self.is_closed() {
            return;
        }
        if data[0] & FLAG_VALID == 0 {
            self.on_offline(now_ms, data, out, ev);
            return;
        }
        let Some(session) = self.session.as_mut() else { return };
        self.ctl_in.clear();
        let ctl = &mut self.ctl_in;
        let connected = self.state == State::Connected;
        session.on_datagram_with(now_ms, data, &mut |rel, ch, m: &[u8]| {
            if id::is_user(m[0]) && connected {
                match user.as_mut() {
                    Some(u) => u(rel, ch, m),
                    None => ev(Event::User(m)),
                }
            } else {
                // Until the connection is up, every message waits here in arrival order. If the
                // datagram with CONNECTION_REQUEST_ACCEPTED was lost, its resend releases the
                // user messages held behind it in this same call: they are handled after it.
                ctl.extend_from_slice(&(m.len() as u32).to_le_bytes());
                ctl.extend_from_slice(&[rel as u8, ch]);
                ctl.extend_from_slice(m);
            }
        });
        if !self.ctl_in.is_empty() {
            let msgs = std::mem::take(&mut self.ctl_in);
            let mut p = 0;
            while p + 6 <= msgs.len() {
                let n = u32::from_le_bytes(msgs[p..p + 4].try_into().unwrap()) as usize;
                let (rel, ch) = (Reliability::from_wire(msgs[p + 4]).unwrap_or(Reliability::ReliableOrdered), msgs[p + 5]);
                let m = &msgs[p + 6..p + 6 + n];
                p += 6 + n;
                if id::is_user(m[0]) {
                    if self.state == State::Connected {
                        match user.as_mut() {
                            Some(u) => u(rel, ch, m),
                            None => ev(Event::User(m)),
                        }
                    } else {
                        self.stats.user_before_connected += 1;
                    }
                } else {
                    self.on_control(now_ms, m, ev);
                }
            }
            self.ctl_in = msgs;
        }
        // Answer at once (ACKs, pongs); RakNet peers expect ACKs within their update tick. With
        // ACKs coalesced the caller's `flush` (or `poll`) after its drain answers instead.
        if !self.coalesce_acks
            && let Some(s) = self.session.as_mut()
        {
            s.poll_transmit(now_ms, out);
        }
        self.close_if_failed(ev);
    }

    fn on_offline(&mut self, now_ms: u64, data: &[u8], out: &mut dyn FnMut(&[u8]), ev: &mut dyn FnMut(Event<'_>)) {
        let State::Opening { attempts, reply1, .. } = self.state.clone() else { return };
        match data[0] {
            id::OPEN_CONNECTION_REPLY_1 => {
                let Ok(r1) = offline::read_reply_1(data) else { return };
                if r1.security {
                    self.close(CloseReason::SecurityRequired, ev);
                    return;
                }
                self.server_guid = r1.server_guid;
                offline::write_request_2(&mut self.scratch, Address::V4(self.server), r1.mtu, self.guid);
                out(&self.scratch);
                self.state = State::Opening { attempts, next_ms: now_ms + ATTEMPT_INTERVAL_MS, reply1: Some(r1) };
            }
            id::OPEN_CONNECTION_REPLY_2 => {
                let Ok(r2) = offline::read_reply_2(data) else { return };
                if reply1.is_none() {
                    return;
                }
                if r2.security {
                    self.close(CloseReason::SecurityRequired, ev);
                    return;
                }
                self.server_guid = r2.server_guid;
                if let Address::V4(a) = r2.client_addr
                    && !a.ip().is_unspecified() {
                        self.local = a;
                    }
                let mut s = Session::new(r2.mtu, now_ms);
                if self.coalesce_acks {
                    s.set_ack_delay_ms(ACK_DELAY_MS);
                }
                control::write_connection_request(&mut self.scratch, self.guid, now_ms, &self.password);
                s.send(Reliability::Reliable, 0, &self.scratch);
                s.poll_transmit(now_ms, out);
                self.session = Some(s);
                self.state = State::Requesting { since_ms: now_ms };
            }
            id::INCOMPATIBLE_PROTOCOL_VERSION => {
                let v = offline::read_incompatible(data).map(|(v, _)| v).unwrap_or(0);
                self.close(CloseReason::IncompatibleProtocol(v), ev);
            }
            id::NO_FREE_INCOMING_CONNECTIONS
            | id::CONNECTION_BANNED
            | id::ALREADY_CONNECTED
            | id::IP_RECENTLY_CONNECTED
            | id::INVALID_PASSWORD => self.close(CloseReason::Refused(data[0]), ev),
            _ => {}
        }
    }

    fn on_control(&mut self, now_ms: u64, m: &[u8], ev: &mut dyn FnMut(Event<'_>)) {
        self.stats.control_in += 1;
        match m[0] {
            id::CONNECTION_REQUEST_ACCEPTED => {
                if !matches!(self.state, State::Requesting { .. }) {
                    return;
                }
                let Ok(acc) = control::read_accepted(m) else { return };
                self.system_index = acc.system_index;
                if let Address::V4(a) = acc.client_addr
                    && !a.ip().is_unspecified() {
                        self.local = a;
                    }
                let s = self.session.as_mut().unwrap();
                control::write_new_incoming(
                    &mut self.scratch,
                    &control::NewIncoming {
                        server: Address::V4(self.server),
                        internal: control::internal_list(Address::V4(self.local)),
                        server_time: acc.server_time,
                        time: now_ms,
                    },
                );
                s.send(Reliability::ReliableOrdered, 0, &self.scratch);
                control::write_ping(&mut self.scratch, now_ms);
                s.send(Reliability::Unreliable, 0, &self.scratch);
                self.last_keepalive_ms = now_ms;
                self.state = State::Connected;
                let mtu = s.mtu();
                ev(Event::Connected { system_index: acc.system_index, mtu });
            }
            id::CONNECTED_PING => {
                self.stats.pings_in += 1;
                if let (Ok(t), Some(s)) = (control::read_ping(m), self.session.as_mut()) {
                    control::write_pong(&mut self.scratch, t, now_ms);
                    s.send(Reliability::Unreliable, 0, &self.scratch);
                }
            }
            id::CONNECTED_PONG => {
                self.stats.pongs_in += 1;
                let mut r = Reader::new(&m[1..]);
                if let Ok(t) = r.u64be() {
                    let rtt = now_ms.saturating_sub(t);
                    self.stats.last_rtt_ms = rtt;
                    self.stats.rtt_hist[crate::link::rtt_bucket(rtt)] += 1;
                }
            }
            id::DISCONNECTION_NOTIFICATION | id::CONNECTION_LOST => {
                self.close(CloseReason::ServerDisconnected, ev)
            }
            id::CONNECTION_BANNED | id::INVALID_PASSWORD | id::NO_FREE_INCOMING_CONNECTIONS => {
                self.close(CloseReason::Refused(m[0]), ev)
            }
            _ => {} // DETECT_LOST_CONNECTIONS and anything else: nothing to do
        }
    }

    pub fn heap_bytes(&self) -> usize {
        self.password.capacity()
            + self.scratch.capacity()
            + self.ctl_in.capacity()
            + self.session.as_ref().map(|s| s.heap_bytes()).unwrap_or(0)
    }
}
