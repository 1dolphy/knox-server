//! End-to-end tests for returning-player region routing (`--state-file`) and per-IP handshake
//! flood limiting in `knox-frontdoor --terminate`.
#![cfg(feature = "terminate")]

use knox_frontdoor::{Config, Door, Rule};
use knox_loadclient::pz::send;
use knox_loadclient::raknet::Reliability;
use knox_loadclient::raknet::client::{Event, RakClient};
use knox_loadclient::raknet::server::{RakServer, ServerConfig};
use std::net::{SocketAddr, SocketAddrV4, UdpSocket};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::thread;
use std::time::{Duration, Instant};

fn v4(a: SocketAddr) -> SocketAddrV4 {
    match a {
        SocketAddr::V4(v) => v,
        SocketAddr::V6(_) => panic!("IPv4 only"),
    }
}

fn mock_backend(stop: Arc<AtomicBool>, logins: Arc<AtomicU64>) -> SocketAddr {
    let sock = UdpSocket::bind("127.0.0.1:0").expect("bind backend");
    sock.set_read_timeout(Some(Duration::from_millis(2))).expect("timeout");
    let addr = sock.local_addr().expect("addr");
    thread::spawn(move || {
        let t0 = Instant::now();
        let mut srv = RakServer::new(ServerConfig::new(v4(addr), 0x7777_0001 ^ addr.port() as u64));
        let mut buf = vec![0u8; 2048];
        while !stop.load(Relaxed) {
            let now = t0.elapsed().as_millis() as u64;
            if let Ok((n, from)) = sock.recv_from(&mut buf) {
                srv.on_udp(
                    now,
                    v4(from),
                    &buf[..n],
                    &mut |to, b| {
                        let _ = sock.send_to(b, to);
                    },
                    &mut |ev| {
                        if let knox_loadclient::raknet::server::Event::User { .. } = ev {
                            logins.fetch_add(1, Relaxed);
                        }
                    },
                );
            }
            srv.poll(
                now,
                &mut |to, b| {
                    let _ = sock.send_to(b, to);
                },
                &mut |_| {},
            );
        }
    });
    addr
}

fn connect_and_login(door: SocketAddr, user: &str, guid: u64) -> bool {
    let sock = UdpSocket::bind("127.0.0.1:0").expect("client bind");
    sock.set_read_timeout(Some(Duration::from_millis(5))).expect("timeout");
    let local = v4(sock.local_addr().expect("local addr"));
    let t0 = Instant::now();
    let mut cli = RakClient::new(guid, v4(door), local, b"");
    cli.start(0, &mut |b| {
        let _ = sock.send_to(b, door);
    });
    let mut buf = vec![0u8; 2048];
    let mut connected = false;
    while t0.elapsed() < Duration::from_secs(3) {
        let now = t0.elapsed().as_millis() as u64;
        cli.poll(
            now,
            &mut |b| {
                let _ = sock.send_to(b, door);
            },
            &mut |e| {
                if matches!(e, Event::Connected { .. }) {
                    connected = true;
                }
            },
        );
        if connected {
            break;
        }
        if let Ok((n, _)) = sock.recv_from(&mut buf) {
            cli.on_udp(
                now,
                &buf[..n],
                &mut |b| {
                    let _ = sock.send_to(b, door);
                },
                &mut |e| {
                    if matches!(e, Event::Connected { .. }) {
                        connected = true;
                    }
                },
            );
        }
    }
    if !connected {
        return false;
    }
    let mut login = Vec::new();
    send::login(&mut login, user, "pw", "42.22.2");
    cli.send(Reliability::ReliableOrdered, 0, &login);
    let sent = Instant::now();
    while sent.elapsed() < Duration::from_millis(350) {
        let now = t0.elapsed().as_millis() as u64;
        cli.poll(
            now,
            &mut |b| {
                let _ = sock.send_to(b, door);
            },
            &mut |_| {},
        );
        if let Ok((n, _)) = sock.recv_from(&mut buf) {
            cli.on_udp(
                now,
                &buf[..n],
                &mut |b| {
                    let _ = sock.send_to(b, door);
                },
                &mut |_| {},
            );
        }
    }
    true
}

#[test]
fn returning_player_reconnects_to_saved_backend_before_login_reaches_default_backend() {
    let stop = Arc::new(AtomicBool::new(false));
    let b0_msgs = Arc::new(AtomicU64::new(0));
    let b1_msgs = Arc::new(AtomicU64::new(0));
    let a0 = mock_backend(Arc::clone(&stop), Arc::clone(&b0_msgs));
    let a1 = mock_backend(Arc::clone(&stop), Arc::clone(&b1_msgs));

    let dir = std::env::temp_dir().join(format!("knox-fd-home-e2e-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let state_file = dir.join("homes.tsv");
    // Simulate a player ("alice") who previously crossed to backend 1 before a restart.
    std::fs::write(&state_file, "alice\t1\n").unwrap();

    let mut cfg = Config::new("127.0.0.1:0".parse().unwrap(), vec![a0, a1]);
    cfg.terminate = true;
    // Default rule points every new player to backend 0!
    cfg.rule = Rule::Fixed(0);
    cfg.state_file = Some(state_file.clone());
    cfg.client_sockets = false;
    cfg.send_threads = 0;

    let door = Door::start(cfg).expect("start door");
    let addr = door.local_addr().expect("listen addr");

    // Returning player "alice" MUST land on backend 1, and backend 0 must receive 0 user messages.
    assert!(connect_and_login(addr, "alice", 0xAAAA_0001));
    assert_eq!(b0_msgs.load(Relaxed), 0, "default backend 0 must NOT receive returning player's Login");
    assert!(b1_msgs.load(Relaxed) >= 1, "saved backend 1 must receive returning player's Login");

    // Control: a brand-new player ("bob") follows the default rule and lands on backend 0.
    assert!(connect_and_login(addr, "bob", 0xBBBB_0002));
    assert!(b0_msgs.load(Relaxed) >= 1, "control: new player bob must land on default backend 0");

    door.stop();
    stop.store(true, Relaxed);
    let saved = std::fs::read_to_string(&state_file).unwrap();
    assert!(saved.contains("alice\t1"), "state file kept alice->1: {saved}");
    assert!(saved.contains("bob\t0"), "state file persisted bob->0: {saved}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn handshake_rate_limiter_drops_flood_in_live_door() {
    let stop = Arc::new(AtomicBool::new(false));
    let b0_msgs = Arc::new(AtomicU64::new(0));
    let a0 = mock_backend(Arc::clone(&stop), Arc::clone(&b0_msgs));

    let mut cfg = Config::new("127.0.0.1:0".parse().unwrap(), vec![a0]);
    cfg.terminate = true;
    cfg.client_sockets = false;
    cfg.send_threads = 0;
    cfg.max_handshakes_per_ip = 5;
    cfg.handshake_window_ms = 5_000;
    cfg.rate_limit_loopback = true;

    let door = Door::start(cfg).expect("start door");
    let addr = door.local_addr().expect("listen addr");
    let flood = UdpSocket::bind("127.0.0.1:0").unwrap();
    for _ in 0..25 {
        let _ = flood.send_to(&[0x05; 32], addr);
    }
    thread::sleep(Duration::from_millis(80));
    let snap = door.snapshot();
    assert!(snap.refused >= 15, "expected flood packets refused by rate limiter, got {}", snap.refused);

    door.stop();
    stop.store(true, Relaxed);
}
