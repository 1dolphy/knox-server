//! What the front door costs with many clients, without a game server: test backends, many
//! client sockets at a fixed rate, measured straight to the backends and then through the front
//! door (run as its own process, so its CPU, memory and threads can be read with `ps`).
//!
//! ```text
//! cargo build --release -p knox-frontdoor --bins --examples
//! target/release/examples/swarm [--clients 1000] [--backends 2] [--pps 80] [--bytes 200] [--seconds 10]
//!                               [--mode both|up|down] [--paths both|direct|door] [--workers 6] [--spread 0|1]
//!                               [--backend-drain 0|1]
//! ```
//! - `--mode both` (the default): every client sends `pps` datagrams a second and the backend
//!   echoes each one; loss and round trip are counted at the client.
//! - `--mode up`: clients send, backends only count what arrives (client to server alone).
//! - `--mode down`: each client sends one hello; then every backend sends `pps` datagrams a
//!   second to every peer it has heard from, in one burst per period as a game server's tick
//!   does, and the clients count what arrives (server to client alone, with the one-way delay).
//!
//! On one machine every datagram crosses the loopback interface, and through the door twice.
//! macOS carries a bounded number of loopback packets a second (docs/FRONTDOOR.md, "C1"), so
//! `up` and `down` load the door's two directions at the full rate with half the loopback
//! traffic of `both`.
//!
//! 80 datagrams a second each way is what one load-client player exchanged with the real server
//! in the 500-player run (14.1 M in and 14.2 M out over 340 s).

#![forbid(unsafe_code)]

use std::collections::HashSet;
use std::io::ErrorKind;
use std::net::{SocketAddr, UdpSocket};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Mode {
    Both,
    Up,
    Down,
}

struct Opts {
    clients: usize,
    backends: usize,
    pps: u64,
    bytes: usize,
    seconds: u64,
    workers: usize,
    /// Each client sends at its own phase in the period instead of all of a worker's at once.
    spread: bool,
    /// Backends read without blocking (drain, then 100 us of sleep) instead of a blocking receive.
    backend_drain: bool,
    mode: Mode,
    direct: bool,
    door: bool,
}

fn opts() -> Opts {
    let mut o = Opts { clients: 1000, backends: 2, pps: 80, bytes: 200, seconds: 10, workers: 6, spread: false, backend_drain: false, mode: Mode::Both, direct: true, door: true };
    let mut a = std::env::args().skip(1);
    while let Some(k) = a.next() {
        let v = a.next().unwrap_or_else(|| panic!("{k} needs a value"));
        let num = || v.parse::<u64>().unwrap_or_else(|_| panic!("{k} needs a number"));
        match k.as_str() {
            "--clients" => o.clients = num() as usize,
            "--backends" => o.backends = num() as usize,
            "--pps" => o.pps = num(),
            "--bytes" => o.bytes = (num() as usize).max(16),
            "--seconds" => o.seconds = num(),
            "--workers" => o.workers = num() as usize,
            "--spread" => o.spread = num() != 0,
            "--backend-drain" => o.backend_drain = num() != 0,
            "--mode" => {
                o.mode = match v.as_str() {
                    "both" => Mode::Both,
                    "up" => Mode::Up,
                    "down" => Mode::Down,
                    _ => panic!("--mode both|up|down"),
                }
            }
            "--paths" => {
                (o.direct, o.door) = match v.as_str() {
                    "both" => (true, true),
                    "direct" => (true, false),
                    "door" => (false, true),
                    _ => panic!("--paths both|direct|door"),
                }
            }
            _ => panic!("unknown argument {k}"),
        }
    }
    o
}

/// One measured phase: timestamps in datagrams are nanoseconds since `base`; only those in
/// `[warm, end)` count.
#[derive(Clone, Copy)]
struct Phase {
    base: Instant,
    warm: Duration,
    end: Duration,
}

impl Phase {
    fn new(seconds: u64) -> Phase {
        let warm = Duration::from_secs(1);
        Phase { base: Instant::now(), warm, end: warm + Duration::from_secs(seconds) }
    }
    fn now(&self) -> Duration {
        self.base.elapsed()
    }
    fn counts(&self, ts_ns: u64) -> bool {
        ts_ns >= self.warm.as_nanos() as u64 && ts_ns < self.end.as_nanos() as u64
    }
}

fn stamp(pkt: &mut [u8], ph: &Phase) -> u64 {
    let ts = ph.now().as_nanos() as u64;
    pkt[..8].copy_from_slice(&ts.to_le_bytes());
    ts
}

fn ts_of(buf: &[u8]) -> u64 {
    u64::from_le_bytes(buf[..8].try_into().unwrap())
}

/// A test backend. `both`: echo. `up`: count what arrives in the window. `down`: remember every
/// peer, send `pps` a second to each, count what it sent in the window.
fn backend(mode: Mode, o: &Opts, ph: Phase, stop: Arc<AtomicBool>) -> (SocketAddr, Arc<AtomicU64>) {
    let s = UdpSocket::bind("127.0.0.1:0").unwrap();
    let addr = s.local_addr().unwrap();
    let count = Arc::new(AtomicU64::new(0));
    let count2 = count.clone();
    let (pps, bytes, drain) = (o.pps, o.bytes, o.backend_drain);
    thread::spawn(move || {
        let mut buf = vec![0u8; 65_536];
        match mode {
            Mode::Both | Mode::Up => {
                s.set_read_timeout(Some(Duration::from_millis(100))).unwrap();
                s.set_nonblocking(drain).unwrap();
                while !stop.load(Ordering::Relaxed) {
                    let got = s.recv_from(&mut buf);
                    if drain && matches!(&got, Err(e) if e.kind() == ErrorKind::WouldBlock) {
                        thread::sleep(Duration::from_micros(100));
                    }
                    if let Ok((n, from)) = got {
                        if mode == Mode::Both {
                            let _ = s.send_to(&buf[..n], from);
                        } else if n >= 8 && ph.counts(ts_of(&buf)) {
                            count2.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                }
            }
            Mode::Down => {
                s.set_nonblocking(true).unwrap();
                let mut peers: Vec<SocketAddr> = Vec::new();
                let mut known: HashSet<SocketAddr> = HashSet::new();
                let mut pkt = vec![0u8; bytes];
                let period = Duration::from_nanos(1_000_000_000 / pps);
                let mut next = Duration::ZERO;
                while !stop.load(Ordering::Relaxed) {
                    while let Ok((_, from)) = s.recv_from(&mut buf) {
                        if known.insert(from) {
                            peers.push(from);
                        }
                    }
                    let now = ph.now();
                    if now >= next && now < ph.end {
                        for p in &peers {
                            let ts = stamp(&mut pkt, &ph);
                            if s.send_to(&pkt, p).is_ok() && ph.counts(ts) {
                                count2.fetch_add(1, Ordering::Relaxed);
                            }
                        }
                        next += period;
                    } else {
                        thread::sleep(Duration::from_micros(200));
                    }
                }
            }
        }
    });
    (addr, count)
}

struct Result {
    sent: u64,
    got: u64,
    send_errors: u64,
    /// Round trip (both) or one-way delay (down), microseconds.
    us: Vec<u32>,
}

/// The clients. `both`: send `pps` a second, count echoes and their round trip. `up`: send only.
/// `down`: one hello each, then count what arrives and its one-way delay. Runs to `end` + 0.5 s.
fn drive(targets: &[SocketAddr], o: &Opts, ph: Phase) -> Result {
    let per = o.clients.div_ceil(o.workers);
    let mut hs = Vec::new();
    for w in 0..o.workers {
        let lo = w * per;
        let hi = ((w + 1) * per).min(o.clients);
        if lo >= hi {
            break;
        }
        let my: Vec<SocketAddr> = (lo..hi).map(|i| targets[i % targets.len()]).collect();
        let (pps, bytes, mode, spread, workers) = (o.pps, o.bytes, o.mode, o.spread, o.workers);
        hs.push(thread::spawn(move || {
            let socks: Vec<UdpSocket> = my
                .iter()
                .map(|_| {
                    let s = UdpSocket::bind("127.0.0.1:0").unwrap();
                    s.set_nonblocking(true).unwrap();
                    s
                })
                .collect();
            let period = Duration::from_nanos(1_000_000_000 / pps);
            let mut r = Result { sent: 0, got: 0, send_errors: 0, us: Vec::new() };
            let mut pkt = vec![0u8; bytes];
            let mut buf = vec![0u8; 65_536];
            if mode == Mode::Down {
                for (s, t) in socks.iter().zip(&my) {
                    pkt[..8].copy_from_slice(&0u64.to_le_bytes());
                    if s.send_to(&pkt, t).is_err() {
                        r.send_errors += 1;
                    }
                }
            }
            // Spread: one socket every period / n, this worker's slots offset by w / workers of one.
            let slot = period / socks.len() as u32;
            let mut next = if spread { slot * w as u32 / workers as u32 } else { Duration::ZERO };
            let mut turn = 0usize;
            loop {
                let now = ph.now();
                if now >= ph.end + Duration::from_millis(500) {
                    break;
                }
                if spread && mode != Mode::Down {
                    while ph.now() >= next && next < ph.end {
                        let ts = stamp(&mut pkt, &ph);
                        match socks[turn].send_to(&pkt, my[turn]) {
                            Ok(_) if ph.counts(ts) => r.sent += 1,
                            Ok(_) => {}
                            Err(_) => r.send_errors += 1,
                        }
                        turn = (turn + 1) % socks.len();
                        next += slot;
                    }
                } else if mode != Mode::Down && now >= next && now < ph.end {
                    for (s, t) in socks.iter().zip(&my) {
                        let ts = stamp(&mut pkt, &ph);
                        match s.send_to(&pkt, t) {
                            Ok(_) if ph.counts(ts) => r.sent += 1,
                            Ok(_) => {}
                            Err(_) => r.send_errors += 1,
                        }
                    }
                    next += period;
                }
                let mut any = false;
                for s in &socks {
                    loop {
                        match s.recv_from(&mut buf) {
                            Ok((n, _)) if n >= 8 => {
                                any = true;
                                let ts = ts_of(&buf);
                                if ph.counts(ts) {
                                    r.got += 1;
                                    let d = ph.now().as_nanos() as u64 - ts;
                                    r.us.push((d / 1000) as u32);
                                }
                            }
                            Ok(_) => {}
                            Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                            Err(_) => break,
                        }
                    }
                }
                if !any {
                    thread::sleep(Duration::from_micros(200));
                }
            }
            r
        }));
    }
    let mut all = Result { sent: 0, got: 0, send_errors: 0, us: Vec::new() };
    for h in hs {
        let r = h.join().unwrap();
        all.sent += r.sent;
        all.got += r.got;
        all.send_errors += r.send_errors;
        all.us.extend(r.us);
    }
    all.us.sort_unstable();
    all
}

/// Starts a door in front of the given backends and returns the door's address.
type StartDoor<'a> = &'a dyn Fn(&[SocketAddr]) -> SocketAddr;

/// Runs one phase against fresh backends (`via` = None: straight to them; Some: through a door
/// started on them by `via`). Returns the result with `sent`/`got` taken from wherever the mode
/// counts them.
fn phase(o: &Opts, via: Option<StartDoor>) -> Result {
    let stop = Arc::new(AtomicBool::new(false));
    let ph = Phase::new(o.seconds);
    let backs: Vec<(SocketAddr, Arc<AtomicU64>)> = (0..o.backends).map(|_| backend(o.mode, o, ph, stop.clone())).collect();
    let addrs: Vec<SocketAddr> = backs.iter().map(|b| b.0).collect();
    let targets = match via {
        None => addrs,
        Some(start) => vec![start(&addrs)],
    };
    // The phase clock starts when the backends exist; the door (if any) is up by now.
    let mut r = drive(&targets, o, ph);
    let at_backends: u64 = backs.iter().map(|b| b.1.load(Ordering::Relaxed)).sum();
    match o.mode {
        Mode::Both => {}
        Mode::Up => r.got = at_backends,
        Mode::Down => r.sent = at_backends,
    }
    stop.store(true, Ordering::Relaxed);
    r
}

fn pct(v: &[u32], p: f64) -> u32 {
    if v.is_empty() {
        return 0;
    }
    v[((v.len() - 1) as f64 * p).round() as usize]
}

fn report(name: &str, mode: Mode, r: &Result) {
    let (got, what) = match mode {
        Mode::Both => ("replies", "round trip"),
        Mode::Up => ("at backends", "-"),
        Mode::Down => ("at clients", "one-way delay"),
    };
    let mut line = format!(
        "SWARM | {name:<13} | sent={} {got}={} lost={} send_errors={}",
        r.sent,
        r.got,
        r.sent.saturating_sub(r.got),
        r.send_errors
    );
    if !r.us.is_empty() {
        line.push_str(&format!(
            " | {what} us p50={} p99={} p99.9={} max={}",
            pct(&r.us, 0.5),
            pct(&r.us, 0.99),
            pct(&r.us, 0.999),
            r.us.last().copied().unwrap_or(0)
        ));
    }
    println!("{line}");
}

/// (cpu seconds, rss KiB, threads) of a process, from `ps`.
fn ps(pid: u32) -> (f64, u64, usize) {
    let out = Command::new("ps").args(["-o", "time=,rss=", "-p", &pid.to_string()]).output().unwrap();
    let s = String::from_utf8_lossy(&out.stdout);
    let mut it = s.split_whitespace();
    let time = it.next().unwrap_or("0:0");
    let rss = it.next().and_then(|v| v.parse().ok()).unwrap_or(0);
    // [[hh:]mm:]ss.cc
    let cpu = time.split(':').fold(0.0, |acc, p| acc * 60.0 + p.parse::<f64>().unwrap_or(0.0));
    let m = Command::new("ps").args(["-M", "-p", &pid.to_string()]).output().unwrap();
    let threads = String::from_utf8_lossy(&m.stdout).lines().count().saturating_sub(1);
    (cpu, rss, threads)
}

/// CPU-seconds (system + user) of each thread of a process, in the order `ps -M` lists them
/// (creation order: main, then the door's receive threads, reaper, pollers).
fn thread_cpu(pid: u32) -> Vec<f64> {
    let m = Command::new("ps").args(["-M", "-p", &pid.to_string()]).output().unwrap();
    let secs = |t: &str| t.split(':').fold(0.0, |acc, p| acc * 60.0 + p.parse::<f64>().unwrap_or(0.0));
    String::from_utf8_lossy(&m.stdout)
        .lines()
        .skip(1)
        .map(|l| {
            let times: Vec<f64> = l
                .split_whitespace()
                .filter(|w| w.contains(':') && w.contains('.') && w.chars().all(|c| c.is_ascii_digit() || c == ':' || c == '.'))
                .take(2)
                .map(secs)
                .collect();
            times.iter().sum()
        })
        .collect()
}

fn main() {
    let o = opts();
    println!(
        "SWARM | mode {:?} | {} clients, {} backends, {} datagrams/s each of {} bytes, {} s measured (+1 s warm-up), {} driver threads, client sends {}",
        o.mode, o.clients, o.backends, o.pps, o.bytes, o.seconds, o.workers,
        if o.spread { "spread over the period" } else { "in one burst per worker per period" }
    );
    println!(
        "SWARM | backends read {}",
        if o.backend_drain { "without blocking (drained, then 100 us of sleep)" } else { "blocking" }
    );

    let direct = if o.direct {
        let r = phase(&o, None);
        report("direct", o.mode, &r);
        Some(r)
    } else {
        None
    };
    if !o.door {
        return;
    }

    let port = UdpSocket::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let bin = std::env::var("KNOX_FRONTDOOR_BIN")
        .unwrap_or_else(|_| concat!(env!("CARGO_MANIFEST_DIR"), "/../../target/release/knox-frontdoor").to_string());
    let log_path = std::env::temp_dir().join(format!("knox-frontdoor-swarm-{}.log", std::process::id()));
    let door: std::cell::RefCell<Option<Child>> = std::cell::RefCell::new(None);
    let start = |backs: &[SocketAddr]| -> SocketAddr {
        let mut cmd = Command::new(&bin);
        cmd.args(["--listen", &format!("127.0.0.1:{port}"), "--report-s", "1"]);
        if let Ok(k) = std::env::var("KNOX_FRONTDOOR_IN_THREADS") {
            cmd.args(["--in-threads", &k]);
        }
        if let Ok(extra) = std::env::var("KNOX_FRONTDOOR_ARGS") {
            cmd.args(extra.split(|c: char| c.is_whitespace() || c == ',').filter(|w| !w.is_empty()));
        }
        for b in backs {
            cmd.args(["--backend", &b.to_string()]);
        }
        let log = std::fs::File::create(&log_path).unwrap();
        let child = cmd.stdout(Stdio::from(log)).spawn().unwrap_or_else(|e| panic!("cannot start {bin}: {e}"));
        thread::sleep(Duration::from_millis(300));
        *door.borrow_mut() = Some(child);
        format!("127.0.0.1:{port}").parse().unwrap()
    };
    // CPU is read from just after the door starts to the end of the phase; memory and threads
    // halfway through the measured part, with every client mapped.
    let probe_at = Duration::from_millis(1300 + o.seconds * 500);
    let door_up: std::cell::Cell<Option<Instant>> = std::cell::Cell::new(None);
    let watcher = {
        let door_pid = std::sync::Arc::new(AtomicU64::new(0));
        let dp = door_pid.clone();
        let h = thread::spawn(move || {
            thread::sleep(probe_at);
            let pid = dp.load(Ordering::Relaxed) as u32;
            if pid == 0 {
                (0.0, 0, 0)
            } else {
                ps(pid)
            }
        });
        (door_pid, h)
    };
    let started = |backs: &[SocketAddr]| -> SocketAddr {
        let a = start(backs);
        door_up.set(Some(Instant::now()));
        watcher.0.store(door.borrow().as_ref().unwrap().id() as u64, Ordering::Relaxed);
        a
    };
    let through = phase(&o, Some(&started));
    let wall = door_up.get().expect("the door was started").elapsed().as_secs_f64();
    let mut child = door.borrow_mut().take().unwrap();
    let (cpu1, rss_end, _) = ps(child.id());
    let per_thread = thread_cpu(child.id());
    let (_, rss_mid, threads_mid) = watcher.1.join().unwrap();
    report("through door", o.mode, &through);
    println!(
        "SWARM | front door process: {:.2} CPU-seconds in {:.1} s = {:.0}% of one core | RSS {} KiB mid-run, {} KiB at the end | threads {} mid-run | {:.1} KiB RSS per client",
        cpu1,
        wall,
        100.0 * cpu1 / wall,
        rss_mid,
        rss_end,
        threads_mid,
        rss_mid as f64 / o.clients as f64
    );
    println!(
        "SWARM | door threads in creation order (main, receive x{}, reaper, pollers): CPU-seconds {:?}",
        std::env::var("KNOX_FRONTDOOR_IN_THREADS").unwrap_or_else(|_| "1".into()),
        per_thread.iter().map(|c| (c * 100.0).round() / 100.0).collect::<Vec<_>>()
    );
    if let Some(d) = direct {
        if !d.us.is_empty() {
            println!(
                "SWARM | added {}: p50 +{} us, p99 +{} us",
                if o.mode == Mode::Down { "one-way delay" } else { "round trip" },
                pct(&through.us, 0.5) as i64 - pct(&d.us, 0.5) as i64,
                pct(&through.us, 0.99) as i64 - pct(&d.us, 0.99) as i64
            );
        }
    }
    thread::sleep(Duration::from_millis(1100));
    let _ = child.kill();
    let _ = child.wait();
    let text = std::fs::read_to_string(&log_path).unwrap_or_default();
    if let Some(last) = text.lines().rev().find(|l| l.contains("| t=")) {
        println!("SWARM | the front door's own last report: {last}");
    }
    let _ = std::fs::remove_file(&log_path);
}
