//! The forwarding logic, end to end on loopback: two tagged echo backends behind one front door.
//!
//! - Both ways, bytes intact (a 1,400-byte datagram, RakNet's size class).
//! - Least-live pick: four clients split two and two.
//! - Sticky: a client's later datagrams reach the same backend from the same upstream address.
//! - Re-route over the control socket: the client a backend knows as upstream port P moves to
//!   the other backend, from the same client address (as a reconnecting game client does).
//! - Idle timeout: silent clients are reaped, their upstream threads end, and a client that
//!   comes back gets a new upstream address.

use knox_frontdoor::{Config, Control, Door, Rule};
use std::collections::HashSet;
use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

/// Replies to every datagram with `tag`, the sender's port (2 bytes), then the datagram, and
/// records who sent it.
fn echo_backend(tag: u8, stop: Arc<AtomicBool>) -> (SocketAddr, Arc<Mutex<HashSet<SocketAddr>>>) {
    let s = UdpSocket::bind("127.0.0.1:0").unwrap();
    s.set_read_timeout(Some(Duration::from_millis(50))).unwrap();
    let addr = s.local_addr().unwrap();
    let seen = Arc::new(Mutex::new(HashSet::new()));
    let seen2 = seen.clone();
    thread::spawn(move || {
        let mut buf = vec![0u8; 65_536];
        while !stop.load(Ordering::Relaxed) {
            if let Ok((n, from)) = s.recv_from(&mut buf[3..]) {
                buf[0] = tag;
                buf[1..3].copy_from_slice(&from.port().to_be_bytes());
                seen2.lock().unwrap().insert(from);
                s.send_to(&buf[..n + 3], from).unwrap();
            }
        }
    });
    (addr, seen)
}

/// Sends `payload` through the door; returns the reply's backend tag and the upstream port the
/// backend saw.
fn ask(c: &UdpSocket, door: SocketAddr, payload: &[u8]) -> (u8, u16) {
    c.send_to(payload, door).unwrap();
    let mut buf = vec![0u8; 65_536];
    let (n, from) = c.recv_from(&mut buf).expect("no reply through the front door");
    assert_eq!(from, door, "the reply must come from the front door's port");
    assert_eq!(&buf[3..n], payload, "payload changed on the way");
    (buf[0], u16::from_be_bytes([buf[1], buf[2]]))
}

fn wait_until(what: &str, mut f: impl FnMut() -> bool) {
    let t = Instant::now();
    while !f() {
        assert!(t.elapsed() < Duration::from_secs(5), "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn forwards_both_ways_sticky_least_live_reroutes_and_reaps_idle() {
    // The same scenario in the first build's setup (a blocking receive on the door's port, a
    // thread per upstream socket) and in the default one (the port drained every 250 us, two
    // polling threads).
    scenario(0, None);
    scenario(2, Some(Duration::from_micros(250)));
}

fn scenario(poll_threads: usize, inbound_poll: Option<Duration>) {
    let stop = Arc::new(AtomicBool::new(false));
    let (a0, seen0) = echo_backend(b'A', stop.clone());
    let (a1, seen1) = echo_backend(b'B', stop.clone());
    let control_port = UdpSocket::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
    let mut cfg = Config::new("127.0.0.1:0".parse().unwrap(), vec![a0, a1]);
    cfg.rule = Rule::Least;
    cfg.idle = Duration::from_millis(300);
    cfg.control = Some(Control::Udp(control_port));
    cfg.poll_threads = poll_threads;
    cfg.inbound_poll = inbound_poll;
    let door = Door::start(cfg).unwrap();
    let dp = door.local_addr().unwrap();

    let clients: Vec<UdpSocket> = (0..4)
        .map(|_| {
            let c = UdpSocket::bind("127.0.0.1:0").unwrap();
            c.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            c
        })
        .collect();
    let big: Vec<u8> = (0..1400u32).map(|i| (i * 7 + 3) as u8).collect();

    // Least live: A (0 vs 0, lowest index), B, A, B.
    let first: Vec<(u8, u16)> = clients.iter().map(|c| ask(c, dp, &big)).collect();
    let tags: Vec<u8> = first.iter().map(|t| t.0).collect();
    assert_eq!(tags, b"ABAB".to_vec());
    let s = door.snapshot();
    assert_eq!((s.backends[0].live, s.backends[1].live), (2, 2));
    assert_eq!(seen0.lock().unwrap().len(), 2);
    assert_eq!(seen1.lock().unwrap().len(), 2);

    // Sticky: five more each, same backend, same upstream port.
    for _ in 0..5 {
        for (c, &(t, p)) in clients.iter().zip(&first) {
            assert_eq!(ask(c, dp, b"again"), (t, p));
        }
    }
    assert_eq!(seen0.lock().unwrap().len() + seen1.lock().unwrap().len(), 4);
    let s = door.snapshot();
    assert_eq!(s.live, 4);
    assert_eq!(s.backends[0].pkts_up + s.backends[1].pkts_up, 24);
    assert_eq!(s.backends[0].pkts_down + s.backends[1].pkts_down, 24);
    assert_eq!(s.upstream_threads, if poll_threads == 0 { 4 } else { poll_threads });
    assert_eq!(s.upstream_sockets, 4);

    // Re-route: backend A asks for the client it sees as upstream port first[0].1 to go to B.
    let ctl = UdpSocket::bind("127.0.0.1:0").unwrap();
    ctl.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    let mut buf = [0u8; 2048];
    ctl.send_to(format!("route {} 1", first[0].1).as_bytes(), control_port).unwrap();
    let n = ctl.recv(&mut buf).unwrap();
    let reply = String::from_utf8_lossy(&buf[..n]).to_string();
    assert_eq!(reply, format!("ok {} -> backend 1", clients[0].local_addr().unwrap()));
    ctl.send_to(b"route 1 1", control_port).unwrap();
    let n = ctl.recv(&mut buf).unwrap();
    assert!(String::from_utf8_lossy(&buf[..n]).starts_with("error no live client"), "an unknown port must be refused");
    let (t, p) = ask(&clients[0], dp, b"reconnect");
    assert_eq!(t, b'B', "the re-routed client must reach the other backend");
    assert_ne!(p, first[0].1, "through a new upstream socket");
    assert_eq!(ask(&clients[2], dp, b"still"), first[2], "the other clients stay put");
    let s = door.snapshot();
    assert_eq!((s.backends[0].live, s.backends[1].live, s.rerouted), (1, 3, 1));

    // Idle: everyone goes quiet; all four are reaped and their threads end.
    wait_until("all mappings reaped", || door.snapshot().live == 0);
    wait_until("upstream sockets closed", || door.snapshot().upstream_sockets == 0);
    if poll_threads == 0 {
        wait_until("upstream threads ended", || door.snapshot().upstream_threads == 0);
    }
    let s = door.snapshot();
    assert_eq!(s.reaped, 4);
    assert_eq!((s.backends[0].live, s.backends[1].live), (0, 0));

    // Back after the timeout: a new mapping (a new upstream address on the backend).
    assert_eq!(ask(&clients[1], dp, b"back").0, b'A');
    assert_eq!(seen0.lock().unwrap().len(), 3);
    assert_eq!(door.snapshot().backends[0].clients, 3);

    door.stop();
    stop.store(true, Ordering::Relaxed);
}
