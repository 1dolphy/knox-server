//! knox-udp-recorder: a logging UDP relay, and a decoder for what it logs.
//!
//! Relay (both addresses on this machine only): clients send to --listen; each client address gets its own upstream socket to
//! --forward, so the server still sees one address per client. Every datagram is written
//! as one line: `<ms> <c2s|s2c> <client#> <len> <hex>`.
//!
//!   knox-udp-recorder relay --listen 127.0.0.1:27500 --forward 127.0.0.1:27421 --out cap.log [--seconds 120] [--drop-every N]
//!
//! `--drop-every N` (a loss control for the load client's link counters): each way, every Nth
//! numbered RakNet datagram (valid bit set, not an ACK or NAK) is dropped instead of forwarded
//! and not logged. The counts are printed to stderr every 5 s and at the end.
//!   knox-udp-recorder decode cap.log            one line per datagram, frames listed
//!   knox-udp-recorder messages cap.log          whole messages per direction (reassembled, ordered)

use knox_loadclient::raknet::dump::{describe_datagram, describe_message};
use knox_loadclient::raknet::reliability::{Session, FLAG_ACK, FLAG_NAK, FLAG_VALID};
use knox_loadclient::wire::{hex, unhex};
use std::collections::HashMap;
use std::io::{BufRead, BufWriter, Write};
use std::net::{SocketAddr, UdpSocket};
use std::time::{Duration, Instant};

/// Heap limit (1 GiB): a runaway decode aborts instead of exhausting memory.
#[global_allocator]
static ALLOC: knox_loadclient::alloc::Counting = knox_loadclient::alloc::Counting;

fn arg(args: &[String], name: &str) -> Option<String> {
    args.iter().position(|a| a == name).and_then(|i| args.get(i + 1).cloned())
}

fn usage() -> ! {
    eprintln!(
        "usage:\n  knox-udp-recorder relay --listen HOST:PORT --forward HOST:PORT --out FILE [--seconds N] [--drop-every N]\n  knox-udp-recorder decode FILE [--max-hex N]\n  knox-udp-recorder messages FILE [--max-hex N]"
    );
    std::process::exit(2)
}

fn relay(args: &[String]) -> std::io::Result<()> {
    let listen: SocketAddr = arg(args, "--listen").unwrap_or_else(|| usage()).parse().expect("--listen");
    let forward: SocketAddr = arg(args, "--forward").unwrap_or_else(|| usage()).parse().expect("--forward");
    let out = arg(args, "--out").unwrap_or_else(|| usage());
    let seconds: u64 = arg(args, "--seconds").map(|s| s.parse().expect("--seconds")).unwrap_or(0);
    let drop_every: u64 = arg(args, "--drop-every").map(|s| s.parse().expect("--drop-every")).unwrap_or(0);
    // Counted and printed whenever the option is given, 0 included (the no-drop control).
    let count_drops = arg(args, "--drop-every").is_some();
    // [numbered datagrams seen, dropped, forwarding failures (any datagram)], c2s then s2c.
    let mut drops = [[0u64; 3]; 2];
    let drop_this = move |drops: &mut [[u64; 3]; 2], way: usize, d: &[u8]| -> bool {
        if !count_drops || d.len() < 4 || d[0] & FLAG_VALID == 0 || d[0] & (FLAG_ACK | FLAG_NAK) != 0 {
            return false;
        }
        drops[way][0] += 1;
        let drop = drop_every > 0 && drops[way][0].is_multiple_of(drop_every);
        drops[way][1] += drop as u64;
        drop
    };
    let mut last_drop_report = Instant::now();
    // Both ends on this machine only (knox_loadclient::local).
    knox_loadclient::local::check(listen)?;
    knox_loadclient::local::check(forward)?;
    let front = UdpSocket::bind(listen)?;
    front.set_nonblocking(true)?;
    let mut log = BufWriter::new(std::fs::File::create(&out)?);
    let mut clients: Vec<(SocketAddr, UdpSocket)> = Vec::new();
    let mut index: HashMap<SocketAddr, usize> = HashMap::new();
    let t0 = Instant::now();
    let mut buf = vec![0u8; 65536];
    let mut last_flush = Instant::now();
    // Capture time 0 in unix ms, so a capture's times line up with other logs (wall clocks).
    let t0_unix_ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
    eprintln!("[recorder] relaying {listen} -> {forward}, log {out}, t0_unix_ms={t0_unix_ms}");
    loop {
        let mut busy = false;
        loop {
            match front.recv_from(&mut buf) {
                Ok((n, src)) => {
                    busy = true;
                    let i = match index.get(&src) {
                        Some(&i) => i,
                        None => {
                            let up = UdpSocket::bind(knox_loadclient::local::bind_for(forward))?;
                            up.connect(forward)?;
                            up.set_nonblocking(true)?;
                            clients.push((src, up));
                            index.insert(src, clients.len() - 1);
                            eprintln!("[recorder] client {} = {src}", clients.len() - 1);
                            clients.len() - 1
                        }
                    };
                    if drop_this(&mut drops, 0, &buf[..n]) {
                        continue;
                    }
                    if clients[i].1.send(&buf[..n]).is_err() {
                        drops[0][2] += 1;
                    }
                    writeln!(log, "{} c2s {} {} {}", t0.elapsed().as_millis(), i, n, hex(&buf[..n]))?;
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => continue,
                Err(e) => return Err(e),
            }
        }
        for (i, (addr, up)) in clients.iter().enumerate() {
            loop {
                match up.recv(&mut buf) {
                    Ok(n) => {
                        busy = true;
                        if drop_this(&mut drops, 1, &buf[..n]) {
                            continue;
                        }
                        if front.send_to(&buf[..n], addr).is_err() {
                            drops[1][2] += 1;
                        }
                        writeln!(log, "{} s2c {} {} {}", t0.elapsed().as_millis(), i, n, hex(&buf[..n]))?;
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                    Err(e) if e.kind() == std::io::ErrorKind::ConnectionRefused => break,
                    Err(e) => return Err(e),
                }
            }
        }
        if last_flush.elapsed() > Duration::from_millis(500) {
            log.flush()?;
            last_flush = Instant::now();
        }
        let drop_line = |drops: &[[u64; 3]; 2]| {
            format!(
                "[recorder] drop-every {drop_every}: numbered c2s seen={} dropped={} | s2c seen={} dropped={} | forwarding failures c2s={} s2c={}",
                drops[0][0], drops[0][1], drops[1][0], drops[1][1], drops[0][2], drops[1][2]
            )
        };
        if count_drops && last_drop_report.elapsed() > Duration::from_secs(5) {
            eprintln!("{}", drop_line(&drops));
            last_drop_report = Instant::now();
        }
        if seconds > 0 && t0.elapsed().as_secs() >= seconds {
            log.flush()?;
            if count_drops {
                eprintln!("{}", drop_line(&drops));
            }
            eprintln!("[recorder] done after {seconds}s, {} clients", clients.len());
            return Ok(());
        }
        if !busy {
            std::thread::sleep(Duration::from_micros(300));
        }
    }
}

struct Line {
    ms: u64,
    dir: String,
    client: usize,
    data: Vec<u8>,
}

fn read_log(path: &str) -> Vec<Line> {
    let f = std::fs::File::open(path).expect("open capture");
    let mut v = Vec::new();
    for line in std::io::BufReader::new(f).lines() {
        let line = line.expect("read");
        let p: Vec<&str> = line.split_whitespace().collect();
        if p.len() < 5 {
            continue;
        }
        v.push(Line {
            ms: p[0].parse().unwrap_or(0),
            dir: p[1].to_string(),
            client: p[2].parse().unwrap_or(0),
            data: unhex(p[4]).unwrap_or_default(),
        });
    }
    v
}

fn main() -> std::io::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let max_hex: usize = arg(&args, "--max-hex").map(|s| s.parse().unwrap()).unwrap_or(64);
    match args.get(1).map(|s| s.as_str()) {
        Some("relay") => relay(&args),
        Some("decode") => {
            for l in read_log(args.get(2).unwrap_or_else(|| usage())) {
                println!("{:>7} {} c{} {}", l.ms, l.dir, l.client, describe_datagram(&l.data, max_hex));
            }
            Ok(())
        }
        Some("messages") => {
            // One receiving Session per (client, direction) reassembles and orders messages.
            let mut sessions: HashMap<(usize, String), Session> = HashMap::new();
            for l in read_log(args.get(2).unwrap_or_else(|| usage())) {
                if l.data.is_empty() {
                    continue;
                }
                if l.data[0] & FLAG_VALID == 0 {
                    println!("{:>7} {} c{} offline {}", l.ms, l.dir, l.client, describe_message(&l.data, max_hex));
                    continue;
                }
                let s = sessions.entry((l.client, l.dir.clone())).or_insert_with(|| Session::new(1492, l.ms));
                let (ms, dir, c) = (l.ms, l.dir.clone(), l.client);
                s.on_datagram(ms, &l.data, &mut |m| {
                    println!("{ms:>7} {dir} c{c} {}", describe_message(m, max_hex));
                });
                s.poll_transmit(ms, &mut |_| {}); // drain ACK bookkeeping
            }
            Ok(())
        }
        _ => usage(),
    }
}
