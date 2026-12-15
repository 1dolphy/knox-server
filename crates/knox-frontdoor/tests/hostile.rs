//! Hostile input to the door's RakNet and game-message paths (the gate note's unmeasured item 16,
//! "hostile input to the door's RakNet": knox-frontdoor, 2026-12-01).
//!
//! A live door in terminate mode stands in front of two RakNet backends, which stand in for the
//! PZ servers. It is fed, in turn:
//! 1. **garbage**: random datagrams from many source ports. Some are offline-looking, some carry
//!    the "valid" bit, and some are mutated copies of a real client's own handshake and session
//!    datagrams;
//! 2. **half-open handshakes**: open-connection requests 1 and 2 from many ports, never finished;
//! 3. **connected clients sending hostile frames**: raw mutations of their own session datagrams,
//!    and game messages of every PZ type with random, truncated and oversized bodies. These
//!    include Login with a UTF length past the end, and movement with NaN and infinite positions.
//!
//! After each stage a fresh, genuine client must connect through the door, log in, and still be
//! connected 1 s later. That is the check that the door's thread is alive and serving. A panic
//! anywhere in the door's loop stops that thread, so the next genuine client cannot connect and
//! the test fails at that stage.
//!
//! The generator is a fixed-seed xorshift, so every run feeds the same bytes. Set
//! `KNOX_HOSTILE_SEED` for a different stream and `KNOX_HOSTILE_SCALE` for more of it.
#![cfg(feature = "terminate")]

use knox_frontdoor::{Config, Door};
use knox_loadclient::pz::send;
use knox_loadclient::raknet::client::{Event, RakClient};
use knox_loadclient::raknet::server::{RakServer, ServerConfig};
use knox_loadclient::raknet::{Reliability, id};
use std::net::{SocketAddr, SocketAddrV4, UdpSocket};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::thread;
use std::time::{Duration, Instant};

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }
    fn bytes(&mut self, n: usize) -> Vec<u8> {
        (0..n).map(|_| self.next() as u8).collect()
    }
    /// A copy of `d` with a few bytes changed, cut, or grown.
    fn mutate(&mut self, d: &[u8]) -> Vec<u8> {
        let mut m = d.to_vec();
        match self.below(4) {
            0 => m.truncate(self.below(m.len() + 1)),
            1 => {
                let extra = self.below(64);
                let more = self.bytes(extra);
                m.extend(more);
            }
            _ => {}
        }
        for _ in 0..1 + self.below(4) {
            if !m.is_empty() {
                let i = self.below(m.len());
                m[i] = self.next() as u8;
            }
        }
        m
    }
}

fn v4(a: SocketAddr) -> SocketAddrV4 {
    match a {
        SocketAddr::V4(v) => v,
        SocketAddr::V6(_) => panic!("IPv4 only"),
    }
}

/// A stand-in PZ server: a RakNet server that accepts the door's connections and counts the
/// user messages it gets.
fn backend(stop: Arc<AtomicBool>, got: Arc<AtomicU64>) -> SocketAddr {
    let sock = UdpSocket::bind("127.0.0.1:0").expect("bind backend");
    sock.set_read_timeout(Some(Duration::from_millis(2))).expect("timeout");
    let addr = sock.local_addr().expect("addr");
    thread::spawn(move || {
        let t0 = Instant::now();
        let mut srv = RakServer::new(ServerConfig::new(v4(addr), 0x5eed_0001 ^ addr.port() as u64));
        let mut buf = vec![0u8; 2048];
        while !stop.load(Relaxed) {
            let now = t0.elapsed().as_millis() as u64;
            let mut out = |to: SocketAddrV4, d: &[u8]| {
                let _ = sock.send_to(d, to);
            };
            let mut ev = |e: knox_loadclient::raknet::server::Event<'_>| {
                if matches!(e, knox_loadclient::raknet::server::Event::User { .. }) {
                    got.fetch_add(1, Relaxed);
                }
            };
            if let Ok((n, SocketAddr::V4(from))) = sock.recv_from(&mut buf) {
                srv.on_udp(now, from, &buf[..n], &mut out, &mut ev);
            }
            srv.poll(now, &mut out, &mut ev);
        }
    });
    addr
}

/// A client on its own UDP socket, driven by hand.
struct Cli {
    sock: UdpSocket,
    rak: RakClient,
    door: SocketAddr,
    t0: Instant,
    connected: bool,
    closed: bool,
    why: String,
    /// Every datagram it sent, for mutation.
    sent: Vec<Vec<u8>>,
}

impl Cli {
    fn new(door: SocketAddr, guid: u64) -> Cli {
        let sock = UdpSocket::bind("127.0.0.1:0").expect("bind client");
        sock.set_read_timeout(Some(Duration::from_millis(2))).expect("timeout");
        let local = v4(sock.local_addr().expect("addr"));
        let mut c = Cli { rak: RakClient::new(guid, v4(door), local, b""), sock, door, t0: Instant::now(), connected: false, closed: false, why: String::new(), sent: Vec::new() };
        let (sock, door, sent) = (&c.sock, c.door, &mut c.sent);
        c.rak.start(0, &mut |d| {
            sent.push(d.to_vec());
            let _ = sock.send_to(d, door);
        });
        c
    }

    /// Runs the client for `ms`, or until `until` holds.
    fn pump(&mut self, ms: u64, until: impl Fn(&Cli) -> bool) {
        let end = Instant::now() + Duration::from_millis(ms);
        let mut buf = vec![0u8; 2048];
        while Instant::now() < end && !until(self) {
            let now = self.t0.elapsed().as_millis() as u64;
            let (sock, door, sent) = (&self.sock, self.door, &mut self.sent);
            let (mut connected, mut closed) = (self.connected, self.closed);
            let mut why = String::new();
            let mut out = |d: &[u8]| {
                sent.push(d.to_vec());
                let _ = sock.send_to(d, door);
            };
            let mut ev = |e: Event<'_>| match e {
                Event::Connected { .. } => connected = true,
                Event::Closed(r) => {
                    closed = true;
                    why = r.describe();
                }
                Event::User(_) => {}
            };
            if let Ok(n) = sock.recv(&mut buf) {
                self.rak.on_udp(now, &buf[..n], &mut out, &mut ev);
            }
            self.rak.poll(now, &mut out, &mut ev);
            self.connected = connected && !closed;
            self.closed = closed;
            if !why.is_empty() {
                self.why = why;
            }
        }
    }

    fn send_raw(&self, d: &[u8]) {
        let _ = self.sock.send_to(d, self.door);
    }
}

/// The liveness check after each stage: a genuine client connects, logs in, and is still
/// connected a second later.
/// The client is returned so its socket stays bound: a port the OS gave out again while the door
/// still holds the old address's slot is refused as "already connected", as RakNet does.
fn genuine_client_is_served(door: SocketAddr, stage: &str, guid: u64) -> Cli {
    let mut c = Cli::new(door, guid);
    c.pump(5000, |c| c.connected || c.closed);
    assert!(c.connected, "{stage}: a genuine client could not connect through the door afterwards ({})", c.why);
    let mut m = Vec::new();
    send::login(&mut m, &format!("genuine{guid}"), "", "42.22.2");
    assert!(c.rak.send(Reliability::ReliableOrdered, 0, &m), "{stage}: the login was refused");
    c.pump(1000, |_| false);
    assert!(c.connected && !c.closed, "{stage}: the genuine client was dropped within 1 s of its login");
    c
}

fn env_u64(k: &str, d: u64) -> u64 {
    std::env::var(k).ok().and_then(|v| v.parse().ok()).unwrap_or(d)
}

#[test]
fn the_door_stays_up_and_serves_through_hostile_input() {
    let seed = env_u64("KNOX_HOSTILE_SEED", 0x9e37_79b9_7f4a_7c15).max(1);
    let scale = env_u64("KNOX_HOSTILE_SCALE", 1).max(1) as usize;
    let mut rng = Rng(seed);
    let stop = Arc::new(AtomicBool::new(false));
    let got = Arc::new(AtomicU64::new(0));
    let backends = vec![backend(stop.clone(), got.clone()), backend(stop.clone(), got.clone())];
    let mut cfg = Config::new("127.0.0.1:0".parse().expect("addr"), backends);
    cfg.terminate = true;
    cfg.raise_priority = false;
    let door = Door::start(cfg).expect("door starts");
    let at = door.local_addr().expect("door addr");
    // Random guids, as real clients have: sequential ones would be hit by the mutated copies of
    // the model's own request 2 (one byte of its guid changed), and RakNet refuses a guid in use.
    let mut guids = Rng(seed ^ 0x6a09_e667_f3bc_c908);
    let mut next_guid = || guids.next();

    let mut keep = Vec::new();
    keep.push(genuine_client_is_served(at, "before any hostile input", next_guid()));

    // A real client's handshake and session datagrams, the seeds for mutation.
    let mut model = Cli::new(at, next_guid());
    model.pump(5000, |c| c.connected);
    assert!(model.connected, "the model client connects");
    let mut m = Vec::new();
    send::login(&mut m, "model", "", "42.22.2");
    model.rak.send(Reliability::ReliableOrdered, 0, &m);
    model.pump(300, |_| false);
    let seeds = model.sent.clone();
    assert!(seeds.len() >= 4, "the model client sent its handshake ({} datagrams)", seeds.len());

    // 1. Garbage from many ports.
    let socks: Vec<UdpSocket> = (0..32).map(|_| UdpSocket::bind("127.0.0.1:0").expect("bind")).collect();
    let mut sent1 = 0;
    for _ in 0..1500 * scale {
        for s in &socks {
            let d = match rng.below(3) {
                0 => {
                    let n = rng.below(1500);
                    rng.bytes(n)
                }
                1 => {
                    let n = 1 + rng.below(1500);
                    let mut d = rng.bytes(n);
                    d[0] |= 0x80; // the "valid" bit: read as a session datagram
                    d
                }
                _ => {
                    let k = rng.below(seeds.len());
                    rng.mutate(&seeds[k])
                }
            };
            let _ = s.send_to(&d, at);
            sent1 += 1;
        }
        if sent1 % 4096 == 0 {
            thread::sleep(Duration::from_millis(1)); // let the door read; its socket buffer is finite
        }
    }
    keep.push(genuine_client_is_served(at, &format!("after {sent1} garbage datagrams"), next_guid()));

    // 2. Half-open handshakes: each port sends its first two handshake datagrams and stops.
    let mut half = Vec::new();
    for _ in 0..200 {
        let mut c = Cli::new(at, next_guid());
        c.pump(40, |c| c.sent.len() >= 2);
        half.push(c);
    }
    keep.push(genuine_client_is_served(at, "with 200 handshakes left half open", next_guid()));

    // 3. Connected clients sending hostile frames and game messages.
    let mut bad: Vec<Cli> = Vec::new();
    for k in 0..8 {
        // One at a time: a client is pumped from the moment it starts its handshake.
        let mut c = Cli::new(at, next_guid());
        c.pump(5000, |c| c.connected || c.closed);
        assert!(c.connected, "hostile client {k} connects first (closed: {} {})", c.closed, c.why);
        let mut m = Vec::new();
        send::login(&mut m, "hostile", "", "42.22.2");
        c.rak.send(Reliability::ReliableOrdered, 0, &m);
        bad.push(c);
    }
    let mut msgs = 0;
    for round in 0..200 * scale {
        for c in bad.iter_mut() {
            // A game message of any type with a body that is random, cut, or too long.
            let t = rng.below(400) as u16;
            let mut m = vec![id::USER_PACKET, (t >> 8) as u8, t as u8];
            let blen = match rng.below(4) {
                0 => 0,
                1 => rng.below(4),
                2 => rng.below(64),
                _ => rng.below(3000), // more than one datagram: split by RakNet
            };
            let body = rng.bytes(blen);
            m.extend(body);
            // Some with the fields the door reads made extreme.
            match rng.below(6) {
                0 => {
                    // Login (1) whose username's UTF length runs past the end.
                    m = vec![id::USER_PACKET, 0, 1, 0xff, 0xff, b'x'];
                }
                1 if m.len() >= 3 + 15 => {
                    // PlayerUpdate (13/14) with a NaN or infinite position.
                    m[1] = 0;
                    m[2] = if rng.below(2) == 0 { 13 } else { 14 };
                    let f = [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, f32::MAX, -0.0][rng.below(5)];
                    m[3 + 3..3 + 7].copy_from_slice(&f.to_be_bytes());
                    m[3 + 7..3 + 11].copy_from_slice(&f.to_be_bytes());
                }
                2 => m.truncate(1 + rng.below(3)), // the PZ header itself cut
                _ => {}
            }
            let rel = [Reliability::Unreliable, Reliability::Reliable, Reliability::ReliableOrdered, Reliability::UnreliableSequenced][rng.below(4)];
            if !m.is_empty() {
                c.rak.send(rel, (rng.below(4)) as u8, &m);
                msgs += 1;
            }
            // And some of its own session datagrams, mutated, raw.
            if !c.sent.is_empty() && rng.below(2) == 0 {
                let k = rng.below(c.sent.len());
                let d = rng.mutate(&c.sent[k]);
                c.send_raw(&d);
            }
            c.pump(1, |_| false);
            if c.sent.len() > 4096 {
                c.sent.drain(..2048);
            }
        }
        if round % 50 == 49 {
            keep.push(genuine_client_is_served(at, &format!("during the hostile clients' round {round}"), next_guid()));
        }
    }
    keep.push(genuine_client_is_served(at, &format!("after {msgs} hostile game messages and mutated frames from 8 connected clients"), next_guid()));

    let snap = door.snapshot();
    eprintln!(
        "hostile: seed {seed:#x} scale {scale}: {sent1} garbage datagrams, 200 half-open handshakes, {msgs} hostile messages; backends got {} user messages; door: {}",
        got.load(Relaxed),
        snap.line()
    );
    stop.store(true, Relaxed);
    door.stop();
    drop((keep, half, bad, socks, model));
}
