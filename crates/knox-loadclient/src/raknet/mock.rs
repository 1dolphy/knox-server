//! A minimal RakNet server side, built from this crate's own encoders, for offline tests of
//! the client state machine and for the `mock-server` subcommand. It is not a model of the
//! Project Zomboid server; the PZ-level replies live in `crate::pz::mock`.

use super::reliability::{Session, FLAG_VALID};
use super::{control, id, offline, Address, Reliability};
use std::collections::HashMap;
use std::net::SocketAddrV4;

/// Called with each user packet from a peer (its address, reliability, channel, bytes).
pub type ServerUserFn<'a> = dyn FnMut(SocketAddrV4, Reliability, u8, &[u8]) + 'a;

pub struct Peer {
    pub addr: SocketAddrV4,
    pub guid: u64,
    pub session: Session,
    pub connected: bool,
    pub index: u16,
}

/// What the RakNet layer hands up: user packets and connection changes.
pub enum ServerEvent<'a> {
    Connected(SocketAddrV4),
    User(SocketAddrV4, &'a [u8]),
    Disconnected(SocketAddrV4),
}

pub struct MockRakServer {
    pub guid: u64,
    pub addr: SocketAddrV4,
    pub password: Vec<u8>,
    pub protocol: u8,
    pub peers: HashMap<SocketAddrV4, Peer>,
    next_index: u16,
    scratch: Vec<u8>,
    ctl: Vec<(SocketAddrV4, Reliability, u8, Vec<u8>)>,
}

impl MockRakServer {
    pub fn new(addr: SocketAddrV4, guid: u64) -> Self {
        MockRakServer {
            guid,
            addr,
            password: Vec::new(),
            protocol: super::DEFAULT_PROTOCOL_VERSION,
            peers: HashMap::new(),
            next_index: 0,
            scratch: Vec::new(),
            ctl: Vec::new(),
        }
    }

    /// One datagram from `from`. Replies go to `out(to, bytes)`.
    pub fn on_udp(
        &mut self,
        now_ms: u64,
        from: SocketAddrV4,
        d: &[u8],
        out: &mut dyn FnMut(SocketAddrV4, &[u8]),
        ev: &mut dyn FnMut(ServerEvent<'_>),
    ) {
        self.on_udp_inner(now_ms, from, d, out, ev, None);
    }

    /// The same, but each user message goes to `user(from, reliability, channel, bytes)`
    /// instead of to `ev` as `ServerEvent::User`; connections and disconnections still go to
    /// `ev`.
    pub fn on_udp_meta(
        &mut self,
        now_ms: u64,
        from: SocketAddrV4,
        d: &[u8],
        out: &mut dyn FnMut(SocketAddrV4, &[u8]),
        ev: &mut dyn FnMut(ServerEvent<'_>),
        user: &mut ServerUserFn<'_>,
    ) {
        self.on_udp_inner(now_ms, from, d, out, ev, Some(user));
    }

    fn on_udp_inner(
        &mut self,
        now_ms: u64,
        from: SocketAddrV4,
        d: &[u8],
        out: &mut dyn FnMut(SocketAddrV4, &[u8]),
        ev: &mut dyn FnMut(ServerEvent<'_>),
        mut user: Option<&mut ServerUserFn<'_>>,
    ) {
        if d.is_empty() {
            return;
        }
        if d[0] & FLAG_VALID == 0 {
            match d[0] {
                id::OPEN_CONNECTION_REQUEST_1 => {
                    let Ok((proto, mtu)) = offline::read_request_1(d) else { return };
                    if proto != self.protocol {
                        let mut v = vec![id::INCOMPATIBLE_PROTOCOL_VERSION, self.protocol];
                        v.extend_from_slice(&super::OFFLINE_MAGIC);
                        v.extend_from_slice(&self.guid.to_be_bytes());
                        out(from, &v);
                        return;
                    }
                    offline::write_reply_1(&mut self.scratch, self.guid, mtu);
                    out(from, &self.scratch);
                }
                id::OPEN_CONNECTION_REQUEST_2 => {
                    let Ok((_, mtu, guid)) = offline::read_request_2(d) else { return };
                    self.peers.entry(from).or_insert_with(|| {
                        let index = self.next_index;
                        self.next_index += 1;
                        Peer { addr: from, guid, session: Session::new(mtu, now_ms), connected: false, index }
                    });
                    offline::write_reply_2(&mut self.scratch, self.guid, Address::V4(from), mtu);
                    out(from, &self.scratch);
                }
                _ => {}
            }
            return;
        }
        let Some(p) = self.peers.get_mut(&from) else { return };
        let ctl = &mut self.ctl;
        let connected = p.connected;
        p.session.on_datagram_with(now_ms, d, &mut |rel, ch, m: &[u8]| {
            if id::is_user(m[0]) && connected {
                match user.as_mut() {
                    Some(u) => u(from, rel, ch, m),
                    None => ev(ServerEvent::User(from, m)),
                }
            } else {
                // Until NEW_INCOMING_CONNECTION, every message waits here in arrival order: if
                // its datagram was lost, the resend releases the user messages held behind it
                // (the Login) in this same call, and they are handled after it.
                ctl.push((from, rel, ch, m.to_vec()));
            }
        });
        let msgs = std::mem::take(&mut self.ctl);
        for (from, rel, ch, m) in &msgs {
            if id::is_user(m[0]) {
                if self.peers.get(from).is_some_and(|p| p.connected) {
                    match user.as_mut() {
                        Some(u) => u(*from, *rel, *ch, m),
                        None => ev(ServerEvent::User(*from, m)),
                    }
                }
            } else {
                self.on_control(now_ms, *from, m, ev);
            }
        }
        self.ctl = msgs;
        self.ctl.clear();
        if let Some(p) = self.peers.get_mut(&from) {
            p.session.poll_transmit(now_ms, &mut |b| out(from, b));
        }
    }

    fn on_control(&mut self, now_ms: u64, from: SocketAddrV4, m: &[u8], ev: &mut dyn FnMut(ServerEvent<'_>)) {
        let server_addr = self.addr;
        let Some(p) = self.peers.get_mut(&from) else { return };
        match m[0] {
            id::CONNECTION_REQUEST => {
                let Ok(r) = control::read_connection_request(m) else { return };
                if r.password != self.password.as_slice() {
                    p.session.send(Reliability::Reliable, 0, &[id::INVALID_PASSWORD]);
                    return;
                }
                let a = control::Accepted {
                    client_addr: Address::V4(from),
                    system_index: p.index,
                    internal: control::internal_list(Address::V4(server_addr)),
                    request_time: r.time,
                    server_time: now_ms,
                };
                control::write_accepted(&mut self.scratch, &a);
                p.session.send(Reliability::ReliableOrdered, 0, &self.scratch);
            }
            id::NEW_INCOMING_CONNECTION => {
                if !p.connected {
                    p.connected = true;
                    ev(ServerEvent::Connected(from));
                }
            }
            id::CONNECTED_PING => {
                if let Ok(t) = control::read_ping(m) {
                    control::write_pong(&mut self.scratch, t, now_ms);
                    p.session.send(Reliability::Unreliable, 0, &self.scratch);
                }
            }
            id::DISCONNECTION_NOTIFICATION => {
                self.peers.remove(&from);
                ev(ServerEvent::Disconnected(from));
            }
            _ => {}
        }
    }

    pub fn send(&mut self, to: SocketAddrV4, rel: Reliability, payload: &[u8]) {
        if let Some(p) = self.peers.get_mut(&to) {
            p.session.send(rel, 0, payload);
        }
    }

    pub fn poll(&mut self, now_ms: u64, out: &mut dyn FnMut(SocketAddrV4, &[u8])) {
        for (a, p) in self.peers.iter_mut() {
            let a = *a;
            p.session.poll_transmit(now_ms, &mut |b| out(a, b));
        }
        // A failed session is dropped, as a real server drops a broken connection.
        self.peers.retain(|_, p| p.session.failure().is_none());
    }
}

#[cfg(test)]
mod tests {
    use super::super::client::{Event, RakClient, State};
    use super::*;
    use std::net::Ipv4Addr;

    fn addr(p: u16) -> SocketAddrV4 {
        SocketAddrV4::new(Ipv4Addr::LOCALHOST, p)
    }

    /// Runs client and server against each other in memory until `done` or 200 steps.
    fn run(c: &mut RakClient, s: &mut MockRakServer, mut each: impl FnMut(&mut RakClient, &mut MockRakServer, u64) -> bool) -> u64 {
        let ca = c.local;
        let mut to_server: Vec<Vec<u8>> = Vec::new();
        let mut to_client: Vec<Vec<u8>> = Vec::new();
        c.start(0, &mut |d| to_server.push(d.to_vec()));
        for step in 0..400u64 {
            let now = step * 10;
            for d in std::mem::take(&mut to_server) {
                s.on_udp(now, ca, &d, &mut |_, b| to_client.push(b.to_vec()), &mut |_| {});
            }
            s.poll(now, &mut |_, b| to_client.push(b.to_vec()));
            for d in std::mem::take(&mut to_client) {
                c.on_udp(now, &d, &mut |b| to_server.push(b.to_vec()), &mut |_| {});
            }
            c.poll(now, &mut |b| to_server.push(b.to_vec()), &mut |_| {});
            if each(c, s, now) {
                return now;
            }
        }
        u64::MAX
    }

    #[test]
    fn client_connects_to_mock_server() {
        let mut c = RakClient::new(42, addr(27421), addr(50000), b"");
        let mut s = MockRakServer::new(addr(27421), 7);
        let t = run(&mut c, &mut s, |c, s, _| c.is_connected() && s.peers.values().any(|p| p.connected));
        assert!(t < 1000, "connected within a second of simulated time");
        assert_eq!(c.server_guid, 7);
    }

    #[test]
    fn wrong_protocol_is_reported() {
        let mut c = RakClient::new(42, addr(27421), addr(50000), b"");
        c.protocol = 5;
        let mut s = MockRakServer::new(addr(27421), 7);
        run(&mut c, &mut s, |c, _, _| c.is_closed());
        assert_eq!(c.state, State::Closed(super::super::client::CloseReason::IncompatibleProtocol(6)));
    }

    #[test]
    fn wrong_password_is_refused() {
        let mut c = RakClient::new(42, addr(27421), addr(50000), b"nope");
        let mut s = MockRakServer::new(addr(27421), 7);
        let mut closed = None;
        run(&mut c, &mut s, |c, _, _| {
            if let State::Closed(r) = &c.state {
                closed = Some(r.clone());
            }
            c.is_closed() || c.is_connected()
        });
        assert_eq!(closed, Some(super::super::client::CloseReason::Refused(id::INVALID_PASSWORD)));
    }

    fn data_number(d: &[u8]) -> Option<u32> {
        (d.len() >= 4 && d[0] & 0x80 != 0 && d[0] & 0x60 == 0).then(|| d[1] as u32 | (d[2] as u32) << 8 | (d[3] as u32) << 16)
    }

    /// The 2026-11-29 login stall (verify/link_mock.sh, 1 in 10 lost): the client's datagram
    /// with NEW_INCOMING_CONNECTION (#1) is lost and its Login (#2) arrives first, held behind
    /// it in order. The resend releases both in one call; the server must deliver the Login.
    #[test]
    fn a_user_message_released_with_new_incoming_is_delivered() {
        let mut c = RakClient::new(42, addr(27421), addr(50000), b"");
        let mut s = MockRakServer::new(addr(27421), 7);
        let ca = c.local;
        let (mut to_server, mut to_client): (Vec<Vec<u8>>, Vec<Vec<u8>>) = (Vec::new(), Vec::new());
        let (mut dropped, mut sent, mut got) = (false, false, Vec::new());
        c.start(0, &mut |d| to_server.push(d.to_vec()));
        for step in 0..400u64 {
            let now = step * 10;
            for d in std::mem::take(&mut to_server) {
                if !dropped && data_number(&d) == Some(1) {
                    dropped = true; // lose NEW_INCOMING_CONNECTION once
                    continue;
                }
                s.on_udp(now, ca, &d, &mut |_, b| to_client.push(b.to_vec()), &mut |e| {
                    if let ServerEvent::User(_, m) = e {
                        got.push(m.to_vec());
                    }
                });
            }
            s.poll(now, &mut |_, b| to_client.push(b.to_vec()));
            for d in std::mem::take(&mut to_client) {
                c.on_udp(now, &d, &mut |b| to_server.push(b.to_vec()), &mut |_| {});
            }
            if c.is_connected() && !sent {
                sent = c.send(Reliability::ReliableOrdered, 0, &[id::USER_PACKET, 0xAB]);
            }
            c.poll(now, &mut |b| to_server.push(b.to_vec()), &mut |_| {});
            if !got.is_empty() {
                break;
            }
        }
        assert!(dropped && sent, "the scenario ran: #1 lost, the user message sent");
        assert_eq!(got, vec![vec![id::USER_PACKET, 0xAB]], "the held user message reached the server");
        assert!(s.peers.values().all(|p| p.connected));
    }

    /// The same on the client's side: the server's datagram with CONNECTION_REQUEST_ACCEPTED is
    /// lost and a user message sent right after it arrives first; the resend releases both, and
    /// the client must hand the user message up after it connects.
    #[test]
    fn a_user_message_released_with_accepted_is_delivered() {
        let mut c = RakClient::new(42, addr(27421), addr(50000), b"");
        let mut s = MockRakServer::new(addr(27421), 7);
        let ca = c.local;
        let (mut to_server, mut to_client): (Vec<Vec<u8>>, Vec<Vec<u8>>) = (Vec::new(), Vec::new());
        let (mut dropped, mut injected, mut got) = (false, false, Vec::new());
        c.start(0, &mut |d| to_server.push(d.to_vec()));
        for step in 0..400u64 {
            let now = step * 10;
            for d in std::mem::take(&mut to_server) {
                s.on_udp(now, ca, &d, &mut |_, b| to_client.push(b.to_vec()), &mut |_| {});
            }
            if !injected
                && let Some(p) = s.peers.values_mut().find(|p| p.session.stats.numbered_out > 0) {
                    p.session.send(Reliability::ReliableOrdered, 0, &[id::USER_PACKET, 0xCD]);
                    injected = true;
                }
            s.poll(now, &mut |_, b| to_client.push(b.to_vec()));
            for d in std::mem::take(&mut to_client) {
                if !dropped && data_number(&d) == Some(0) {
                    dropped = true; // lose CONNECTION_REQUEST_ACCEPTED once
                    continue;
                }
                c.on_udp(now, &d, &mut |b| to_server.push(b.to_vec()), &mut |e| {
                    if let Event::User(m) = e {
                        got.push(m.to_vec());
                    }
                });
            }
            c.poll(now, &mut |b| to_server.push(b.to_vec()), &mut |_| {});
            if !got.is_empty() {
                break;
            }
        }
        assert!(dropped && injected, "the scenario ran");
        assert!(c.is_connected());
        assert_eq!(got, vec![vec![id::USER_PACKET, 0xCD]], "the held user message reached the client");
        assert_eq!(c.stats.user_before_connected, 0);
    }

    /// Delivery with each message's class (`on_udp_meta`): what the client sent, with which
    /// reliability and on which channel, is what the server is told, both ways.
    #[test]
    fn user_messages_carry_their_reliability_and_channel() {
        let mut c = RakClient::new(42, addr(27421), addr(50000), b"");
        let mut s = MockRakServer::new(addr(27421), 7);
        let ca = c.local;
        let sent = [
            (Reliability::ReliableOrdered, 0u8, 1u8),
            (Reliability::UnreliableSequenced, 3, 2),
            (Reliability::Reliable, 0, 3),
            (Reliability::Unreliable, 0, 4),
            (Reliability::ReliableSequenced, 5, 5),
            (Reliability::ReliableOrdered, 7, 6),
        ];
        let (mut to_server, mut to_client): (Vec<Vec<u8>>, Vec<Vec<u8>>) = (Vec::new(), Vec::new());
        let (mut at_server, mut at_client, mut plain) = (Vec::new(), Vec::new(), 0);
        let (mut done, mut client_sent) = (false, false);
        c.start(0, &mut |d| to_server.push(d.to_vec()));
        for step in 0..400u64 {
            let now = step * 10;
            for d in std::mem::take(&mut to_server) {
                s.on_udp_meta(now, ca, &d, &mut |_, b| to_client.push(b.to_vec()), &mut |e| {
                    if let ServerEvent::User(..) = e {
                        plain += 1;
                    }
                }, &mut |_, rel, ch, m| at_server.push((rel, ch, m[1])));
            }
            if !done && s.peers.values().any(|p| p.connected) {
                // The server answers in the same classes.
                let p = s.peers.values_mut().next().unwrap();
                for &(rel, ch, tag) in &sent {
                    p.session.send(rel, ch, &[id::USER_PACKET, tag]);
                }
                done = true;
            }
            s.poll(now, &mut |_, b| to_client.push(b.to_vec()));
            for d in std::mem::take(&mut to_client) {
                c.on_udp_meta(now, &d, &mut |b| to_server.push(b.to_vec()), &mut |e| {
                    if let Event::User(_) = e {
                        plain += 1;
                    }
                }, &mut |rel, ch, m| at_client.push((rel, ch, m[1])));
            }
            if c.is_connected() && !client_sent {
                for &(rel, ch, tag) in &sent {
                    c.send(rel, ch, &[id::USER_PACKET, tag]);
                }
                client_sent = true;
            }
            c.poll(now, &mut |b| to_server.push(b.to_vec()), &mut |_| {});
            if at_server.len() >= sent.len() && at_client.len() >= sent.len() {
                break;
            }
        }
        // Unordered messages are reported on channel 0, whatever channel they were sent on.
        let want: Vec<_> = sent.iter().map(|&(r, ch, t)| (r, if r.is_ordered_or_sequenced() { ch } else { 0 }, t)).collect();
        let sorted = |mut v: Vec<(Reliability, u8, u8)>| { v.sort_by_key(|x| x.2); v };
        assert_eq!(sorted(at_server), want, "the server was told each message's class");
        assert_eq!(sorted(at_client), want, "the client was told each message's class");
        assert_eq!(plain, 0, "with a user callback, no message also came as a plain event");
    }
    /// The ACKs a client sends for `n` server datagrams, every `keep`-th of them delivered (the
    /// rest lost), one every `gap_ms` (0: all at once, in one drain), the client flushing every
    /// ms as a runner's tick would, for 50 ms past the last: (ACK datagrams, the numbers they
    /// acknowledge in order, the numbers delivered, ACK datagrams already out 1 ms after the
    /// first arrival, the session's largest datagram).
    fn acks_for(coalesce: bool, n: usize, keep: usize, gap_ms: u64) -> (usize, Vec<u32>, Vec<u32>, usize, usize) {
        let mut c = RakClient::new(42, addr(27421), addr(50000), b"");
        c.set_coalesce_acks(coalesce);
        let mut s = MockRakServer::new(addr(27421), 7);
        assert!(run(&mut c, &mut s, |c, s, _| c.is_connected() && s.peers.values().any(|p| p.connected)) < 1000);
        // Let the handshake's own ACKs and pings settle first.
        let ca = c.local;
        let (mut to_server, mut burst) = (Vec::new(), Vec::new());
        for k in 0..100u64 {
            s.poll(5_000 + k, &mut |_, b| burst.push(b.to_vec()));
            for d in std::mem::take(&mut burst) {
                c.on_udp(5_000 + k, &d, &mut |b| to_server.push(b.to_vec()), &mut |_| {});
            }
            c.flush(5_000 + k, &mut |b| to_server.push(b.to_vec()), &mut |_| {});
            for d in std::mem::take(&mut to_server) {
                s.on_udp(5_000 + k, ca, &d, &mut |_, _| {}, &mut |_| {});
            }
        }
        // One unreliable message a datagram (no send window to stall them).
        let p = s.peers.values_mut().next().unwrap();
        for k in 0..n {
            p.session.send(Reliability::Unreliable, 0, &[id::USER_PACKET, k as u8]);
            p.session.poll_transmit(6_000, &mut |b| burst.push(b.to_vec()));
        }
        assert_eq!(burst.len(), n, "one datagram a message");
        let (mut delivered, mut out, mut early) = (Vec::new(), Vec::new(), 0);
        let t0 = 6_000u64;
        let last = t0 + gap_ms * n as u64;
        let mut next = 0usize;
        for now in t0..=last + 50 {
            while next < n && (gap_ms == 0 || t0 + gap_ms * next as u64 <= now) {
                if next.is_multiple_of(keep) {
                    delivered.push(data_number(&burst[next]).expect("a data datagram"));
                    c.on_udp(now, &burst[next], &mut |b| out.push(b.to_vec()), &mut |_| {});
                }
                next += 1;
            }
            c.flush(now, &mut |b| out.push(b.to_vec()), &mut |_| {});
            if now == t0 + 1 {
                early = out.iter().filter(|d| d[0] & 0xC0 == 0xC0).count();
            }
        }
        let acks: Vec<&Vec<u8>> = out.iter().filter(|d| d[0] & 0xC0 == 0xC0).collect();
        let mut acked = Vec::new();
        for d in &acks {
            let mut r = crate::wire::Reader::new(&d[1..]);
            super::super::reliability::read_ranges(&mut r, |lo, hi| acked.extend(lo..=hi)).unwrap();
        }
        let max = c.session.as_ref().unwrap().max_datagram();
        (acks.len(), acked, delivered, early, max)
    }

    /// With ACKs coalesced, nothing at all goes out while a drain's datagrams are handed in:
    /// a server's ping is answered at the flush after the drain, as RakNet's update answers it
    /// (and the ACK 10 ms later). Control: r11's client answers inside `on_udp`.
    #[test]
    fn a_coalescing_client_answers_after_the_drain_not_inside_it() {
        for coalesce in [true, false] {
            let mut c = RakClient::new(42, addr(27421), addr(50000), b"");
            c.set_coalesce_acks(coalesce);
            let mut s = MockRakServer::new(addr(27421), 7);
            assert!(run(&mut c, &mut s, |c, s, _| c.is_connected() && s.peers.values().any(|p| p.connected)) < 1000);
            for k in 0..100u64 {
                c.flush(5_000 + k, &mut |_| {}, &mut |_| {});
            }
            let mut ping = Vec::new();
            super::super::control::write_ping(&mut ping, 6_000);
            let p = s.peers.values_mut().next().unwrap();
            p.session.send(Reliability::Unreliable, 0, &ping);
            let mut d = Vec::new();
            p.session.poll_transmit(6_000, &mut |b| d.push(b.to_vec()));
            assert_eq!(d.len(), 1);
            let (mut inside, mut after) = (Vec::new(), Vec::new());
            c.on_udp(6_000, &d[0], &mut |b| inside.push(b.to_vec()), &mut |_| {});
            c.flush(6_000, &mut |b| after.push(b.to_vec()), &mut |_| {});
            let data = |v: &Vec<Vec<u8>>| v.iter().filter(|b| data_number(b).is_some()).count();
            if coalesce {
                assert_eq!((inside.len(), data(&after)), (0, 1), "nothing inside the drain; the pong at the flush");
            } else {
                assert!(data(&inside) == 1 && after.is_empty(), "control: the pong and the ACK inside on_udp");
            }
        }
    }

    /// Request 11: ACKs held as the game's libRakNet holds them (10 ms after the first datagram
    /// they cover), then one run of ranges, split only past the MTU; against r11's one ACK a
    /// datagram (the control).
    #[test]
    fn acks_are_held_10_ms_then_sent_as_ranges_split_only_past_the_mtu() {
        // 300 at once: nothing at 1 ms, then one ACK for all 300. Control: 300, at once.
        let (k, acked, got, early, _) = acks_for(true, 300, 1, 0);
        assert_eq!((k, early, &acked), (1, 0, &got), "one ACK, held, carries all 300");
        let (k, acked, got, early, _) = acks_for(false, 300, 1, 0);
        assert_eq!((k, early, &acked), (300, 300, &got), "control: one ACK a datagram, at once");
        // 1,000 at once, every other lost: 500 single ranges of 4 bytes; one ACK holds
        // (largest datagram - 1 flag byte - 2 count bytes) / 4 of them.
        let (k, acked, got, _, max) = acks_for(true, 1000, 2, 0);
        let per = (max - 3) / 4;
        assert_eq!(got.len(), 500);
        assert_eq!(k, 500usize.div_ceil(per), "ceil(ranges / per ACK) = ceil(500 / {per})");
        assert!(k >= 2, "the MTU split is exercised");
        assert_eq!(acked, got, "every number acknowledged once, in order");
        let (k, acked, got, _, _) = acks_for(false, 1000, 2, 0);
        assert_eq!((k, &acked), (500, &got), "control: one ACK a delivered datagram");
        // 400 one ms apart (the native library drew 35): one ACK an 11 ms (10 held + 1 to the
        // next arrival), ceil(400 / 11) = 37. Control: 400.
        let (k, acked, got, _, _) = acks_for(true, 400, 1, 1);
        assert_eq!((k, &acked), (400usize.div_ceil(11), &got), "trickled: one ACK every 11 ms");
        let (k, _, _, _, _) = acks_for(false, 400, 1, 1);
        assert_eq!(k, 400, "control: trickled, one ACK each");
    }
}
