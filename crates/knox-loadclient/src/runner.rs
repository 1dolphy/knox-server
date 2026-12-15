//! Many clients on a few threads. Each client ("agent") owns one connected UDP socket; each
//! worker thread owns a shard of agents and a kqueue that says which sockets are readable.
//! Agents never block and never touch a socket themselves: the worker hands them datagrams
//! and sends what they produce.

use crate::link::{Link, SharedLink};
use crate::sys::Poller;
use std::net::{SocketAddr, UdpSocket};
use std::os::fd::AsRawFd;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub trait Agent: Send {
    /// Called once, at the agent's start time.
    fn start(&mut self, now_ms: u64, out: &mut dyn FnMut(&[u8]));
    fn on_udp(&mut self, now_ms: u64, data: &[u8], out: &mut dyn FnMut(&[u8]));
    /// Called once after each drain of the agent's socket (every datagram that was waiting has
    /// gone to `on_udp`): where an agent that coalesces its answers sends them.
    fn after_drain(&mut self, _now_ms: u64, _out: &mut dyn FnMut(&[u8])) {}
    /// Timers. Called every tick (a few ms) once started.
    fn tick(&mut self, now_ms: u64, out: &mut dyn FnMut(&[u8]));
    /// Leave cleanly (disconnect notification) at the end of the run.
    fn stop(&mut self, now_ms: u64, out: &mut dyn FnMut(&[u8]));
    /// Give the agent its socket's local address once bound.
    fn set_local(&mut self, _local: SocketAddr) {}
    /// The agent's link counters so far (monotonic), summed into `Shared::link`.
    fn link(&self) -> Link {
        Link::default()
    }
}

/// Process-wide millisecond clock shared by every worker.
#[derive(Clone)]
pub struct Clock(Instant);

impl Clock {
    pub fn new() -> Self {
        Clock(Instant::now())
    }
    pub fn ms(&self) -> u64 {
        self.0.elapsed().as_millis() as u64
    }
}

impl Default for Clock {
    fn default() -> Self {
        Self::new()
    }
}

pub struct Shared {
    pub stop: AtomicBool,
    pub datagrams_in: AtomicU64,
    pub datagrams_out: AtomicU64,
    pub bytes_in: AtomicU64,
    pub bytes_out: AtomicU64,
    pub send_errors: AtomicU64,
    /// Longest gap between two passes over a worker's agents, microseconds (a stall detector).
    pub max_loop_us: AtomicU64,
    /// Every agent's link counters, summed: each worker adds its shard's gain about once a
    /// second (`LINK_PUBLISH_MS`) and once more when it ends.
    pub link: SharedLink,
}

/// How often a worker sums its agents' link counters into `Shared::link`.
pub const LINK_PUBLISH_MS: u64 = 1000;

impl Shared {
    pub fn new() -> Arc<Shared> {
        Arc::new(Shared {
            stop: AtomicBool::new(false),
            datagrams_in: AtomicU64::new(0),
            datagrams_out: AtomicU64::new(0),
            bytes_in: AtomicU64::new(0),
            bytes_out: AtomicU64::new(0),
            send_errors: AtomicU64::new(0),
            max_loop_us: AtomicU64::new(0),
            link: SharedLink::new(),
        })
    }
}

pub struct Slot<A> {
    pub agent: A,
    pub start_ms: u64,
    /// Where this agent's socket connects; `None` is the worker's `server`.
    pub server: Option<SocketAddr>,
    sock: Option<UdpSocket>,
    started: bool,
}

impl<A> Slot<A> {
    pub fn new(agent: A, start_ms: u64) -> Self {
        Slot { agent, start_ms, server: None, sock: None, started: false }
    }
    /// The same, connecting to `server` instead of the worker's.
    pub fn to(agent: A, start_ms: u64, server: SocketAddr) -> Self {
        Slot { agent, start_ms, server: Some(server), sock: None, started: false }
    }
}

/// Sums the agents' link counters and adds what they gained since `last` to `shared`.
fn publish_link<A: Agent>(slots: &[Slot<A>], last: &mut Link, shared: &Shared) {
    let mut now = Link::default();
    for s in slots.iter().filter(|s| s.started) {
        now.add(&s.agent.link());
    }
    shared.link.add(&now.since(last));
    *last = now;
}

pub struct WorkerConfig {
    pub server: SocketAddr,
    pub tick_ms: u64,
    pub stop_ms: u64,
    /// Time allowed after stop() for the last datagrams to go out.
    pub linger_ms: u64,
}

/// Runs a shard of agents until `stop_ms` or the shared stop flag, then returns them (so the
/// caller can read their final state and drop them).
pub fn run_worker<A: Agent>(
    mut slots: Vec<Slot<A>>,
    cfg: WorkerConfig,
    clock: Clock,
    shared: Arc<Shared>,
) -> std::io::Result<Vec<Slot<A>>> {
    // Servers on this machine only (`local`): refused before any socket is opened.
    crate::local::check(cfg.server)?;
    for s in &slots {
        if let Some(a) = s.server {
            crate::local::check(a)?;
        }
    }
    let mut poller = Poller::new(slots.len().max(64))?;
    let mut buf = vec![0u8; 65536];
    let mut ready: Vec<usize> = Vec::with_capacity(slots.len());
    let mut next_tick = 0u64;
    let mut last_pass = Instant::now();
    let mut link_last = Link::default();
    let mut next_publish = 0u64;
    let stats_out = |shared: &Shared, n: usize, ok: bool| {
        if ok {
            shared.datagrams_out.fetch_add(1, Ordering::Relaxed);
            shared.bytes_out.fetch_add(n as u64, Ordering::Relaxed);
        } else {
            shared.send_errors.fetch_add(1, Ordering::Relaxed);
        }
    };
    loop {
        let now = clock.ms();
        let stopping = now >= cfg.stop_ms || shared.stop.load(Ordering::Relaxed);
        if stopping {
            break;
        }
        // Start agents whose time has come.
        for (i, s) in slots.iter_mut().enumerate() {
            if !s.started && now >= s.start_ms {
                let server = s.server.unwrap_or(cfg.server);
                let sock = UdpSocket::bind(crate::local::bind_for(server))?;
                sock.connect(server)?;
                sock.set_nonblocking(true)?;
                poller.add(sock.as_raw_fd(), i)?;
                s.agent.set_local(sock.local_addr()?);
                let sk = &sock;
                s.agent.start(now, &mut |d| stats_out(&shared, d.len(), sk.send(d).is_ok()));
                s.sock = Some(sock);
                s.started = true;
            }
        }
        // Wait for datagrams, at most until the next tick.
        let wait_us = next_tick.saturating_sub(now).min(cfg.tick_ms) * 1000;
        ready.clear();
        poller.wait(wait_us.max(200), |t| ready.push(t))?;
        let now = clock.ms();
        for &i in &ready {
            let s = &mut slots[i];
            let Some(sock) = s.sock.as_ref() else { continue };
            loop {
                match sock.recv(&mut buf) {
                    Ok(n) => {
                        shared.datagrams_in.fetch_add(1, Ordering::Relaxed);
                        shared.bytes_in.fetch_add(n as u64, Ordering::Relaxed);
                        s.agent.on_udp(now, &buf[..n], &mut |d| stats_out(&shared, d.len(), sock.send(d).is_ok()));
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                    // ICMP port unreachable surfaces here on a connected socket: server gone.
                    Err(e) if e.kind() == std::io::ErrorKind::ConnectionRefused => break,
                    Err(_) => break,
                }
            }
            s.agent.after_drain(now, &mut |d| stats_out(&shared, d.len(), sock.send(d).is_ok()));
        }
        if now >= next_tick {
            next_tick = now + cfg.tick_ms;
            for s in slots.iter_mut().filter(|s| s.started) {
                let sock = s.sock.as_ref().unwrap();
                s.agent.tick(now, &mut |d| stats_out(&shared, d.len(), sock.send(d).is_ok()));
            }
            let gap = last_pass.elapsed().as_micros() as u64;
            shared.max_loop_us.fetch_max(gap, Ordering::Relaxed);
            last_pass = Instant::now();
        }
        if now >= next_publish {
            next_publish = now + LINK_PUBLISH_MS;
            publish_link(&slots, &mut link_last, &shared);
        }
    }
    // Leave: every agent says goodbye, then the sockets linger briefly for resends.
    let now = clock.ms();
    for s in slots.iter_mut().filter(|s| s.started) {
        let sock = s.sock.as_ref().unwrap();
        s.agent.stop(now, &mut |d| stats_out(&shared, d.len(), sock.send(d).is_ok()));
    }
    let until = clock.ms() + cfg.linger_ms;
    while clock.ms() < until {
        for s in slots.iter_mut().filter(|s| s.started) {
            let sock = s.sock.as_ref().unwrap();
            while let Ok(n) = sock.recv(&mut buf) {
                let now = clock.ms();
                s.agent.on_udp(now, &buf[..n], &mut |d| stats_out(&shared, d.len(), sock.send(d).is_ok()));
            }
            s.agent.after_drain(clock.ms(), &mut |d| stats_out(&shared, d.len(), sock.send(d).is_ok()));
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    publish_link(&slots, &mut link_last, &shared);
    for s in slots.iter_mut() {
        if let Some(sock) = s.sock.take() {
            let _ = poller.remove(sock.as_raw_fd());
        }
    }
    Ok(slots)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Counts what the worker asks of it; sends one datagram when started.
    struct Probe {
        started: bool,
        link: Link,
    }

    impl Probe {
        fn new() -> Self {
            Probe { started: false, link: Link::default() }
        }
    }

    impl Agent for Probe {
        fn link(&self) -> Link {
            self.link
        }
        fn start(&mut self, _now_ms: u64, out: &mut dyn FnMut(&[u8])) {
            self.started = true;
            out(b"probe");
        }
        fn on_udp(&mut self, _now_ms: u64, _data: &[u8], _out: &mut dyn FnMut(&[u8])) {}
        fn tick(&mut self, _now_ms: u64, _out: &mut dyn FnMut(&[u8])) {
            self.link.numbered_out += 1; // grows on every tick, as a real agent's counters do
        }
        fn stop(&mut self, _now_ms: u64, _out: &mut dyn FnMut(&[u8])) {}
    }

    fn one_probe(server: &str) -> (std::io::Result<Vec<Slot<Probe>>>, Arc<Shared>) {
        let shared = Shared::new();
        let cfg = WorkerConfig { server: server.parse().unwrap(), tick_ms: 1, stop_ms: 50, linger_ms: 0 };
        let r = run_worker(vec![Slot::new(Probe::new(), 0)], cfg, Clock::new(), shared.clone());
        (r, shared)
    }

    /// A server on another machine is refused before any agent starts or any datagram goes out.
    #[test]
    fn a_server_on_another_machine_is_refused_before_anything_is_sent() {
        let (r, shared) = one_probe("203.0.113.7:16261");
        let e = r.err().expect("refused");
        assert_eq!(e.kind(), std::io::ErrorKind::PermissionDenied, "{e}");
        assert_eq!(shared.datagrams_out.load(Ordering::Relaxed), 0);
        assert_eq!(shared.send_errors.load(Ordering::Relaxed), 0);
    }

    /// The control: the same worker, pointed at this machine (a port no one listens on), runs,
    /// starts its agent and sends its datagram, so the refusal above is the address check.
    #[test]
    fn control_a_server_on_this_machine_runs() {
        let (r, shared) = one_probe("127.0.0.1:9");
        let slots = r.expect("runs");
        assert!(slots[0].agent.started);
        assert!(shared.datagrams_out.load(Ordering::Relaxed) + shared.send_errors.load(Ordering::Relaxed) >= 1);
    }

    /// Two agents with servers of their own: each one's datagram reaches its own server (two
    /// loopback sockets this test owns), not the worker's.
    #[test]
    fn each_slot_connects_to_its_own_server() {
        let a = UdpSocket::bind("127.0.0.1:0").unwrap();
        let b = UdpSocket::bind("127.0.0.1:0").unwrap();
        for s in [&a, &b] {
            s.set_read_timeout(Some(Duration::from_millis(2000))).unwrap();
        }
        let slots = vec![
            Slot::to(Probe::new(), 0, a.local_addr().unwrap()),
            Slot::to(Probe::new(), 0, b.local_addr().unwrap()),
        ];
        let shared = Shared::new();
        // The worker's own server is a port no one listens on: nothing may go there.
        let cfg = WorkerConfig { server: "127.0.0.1:9".parse().unwrap(), tick_ms: 1, stop_ms: 50, linger_ms: 0 };
        let done = run_worker(slots, cfg, Clock::new(), shared.clone()).expect("runs");
        assert!(done.iter().all(|s| s.agent.started));
        let mut buf = [0u8; 16];
        for s in [&a, &b] {
            let n = s.recv(&mut buf).expect("this server got its agent's datagram");
            assert_eq!(&buf[..n], b"probe");
        }
        assert_eq!(shared.send_errors.load(Ordering::Relaxed), 0);
    }

    /// A slot whose own server is on another machine is refused before any agent starts.
    #[test]
    fn a_slot_server_on_another_machine_is_refused() {
        let shared = Shared::new();
        let slots = vec![Slot::new(Probe::new(), 0), Slot::to(Probe::new(), 0, "203.0.113.7:16261".parse().unwrap())];
        let cfg = WorkerConfig { server: "127.0.0.1:9".parse().unwrap(), tick_ms: 1, stop_ms: 50, linger_ms: 0 };
        let e = run_worker(slots, cfg, Clock::new(), shared.clone()).err().expect("refused");
        assert_eq!(e.kind(), std::io::ErrorKind::PermissionDenied, "{e}");
        assert_eq!(shared.datagrams_out.load(Ordering::Relaxed), 0);
    }

    /// The workers' link sums: three agents' counters reach `Shared::link` exactly once, the
    /// last second's gain included (each agent's `numbered_out` grows on every tick, so a
    /// missing final publish or a total published twice shows).
    #[test]
    fn link_counters_are_summed_once() {
        let mut slots = Vec::new();
        for k in 1..=3u64 {
            let mut p = Probe::new();
            p.link = Link { numbered_in: 100 * k, gaps_in: k, resends: 2, ..Default::default() };
            p.link.rtt[crate::link::rtt_bucket(k)] = 1;
            slots.push(Slot::new(p, 0));
        }
        let shared = Shared::new();
        // stop_ms past one publish period, so both the periodic and the final publish run.
        let cfg = WorkerConfig { server: "127.0.0.1:9".parse().unwrap(), tick_ms: 1, stop_ms: LINK_PUBLISH_MS + 30, linger_ms: 0 };
        let done = run_worker(slots, cfg, Clock::new(), shared.clone()).expect("runs");
        let l = shared.link.load();
        assert_eq!((l.numbered_in, l.gaps_in, l.resends), (600, 6, 6));
        assert_eq!(l.rtt.iter().sum::<u64>(), 3);
        let mut want = Link::default();
        for s in &done {
            want.add(&s.agent.link());
        }
        assert!(want.numbered_out > 3 * 100, "the agents ticked through the period");
        assert_eq!(l, want, "published exactly what the agents counted");
    }
}
