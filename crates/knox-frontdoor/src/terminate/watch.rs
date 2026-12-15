//! Readiness for the door's server sockets (6.C step 2, the conductor's decision 2026-11-30
//! 08:30Z): each pass reads only the sockets the kernel reports readable, in place of a `recv` on
//! every socket that mostly finds it empty (the profile: `recvfrom` was 23% of the loop thread in
//! a burst, and 2.5 times that with four loops).
//!
//! `polling` 3.11 (smol project; Apache-2.0 OR MIT): kqueue on macOS and the BSDs, epoll on
//! Linux. Its `Poller::add` is an `unsafe fn`: a registered socket must be deleted from the poller
//! before it is closed, or (on epoll) a new socket that gets the same fd number can receive the
//! old one's events. This module holds that one call, and makes the rule structural instead of a
//! promise:
//! - a [`Watched`] owns its `UdpSocket` outright and hands out only `send` and `recv`, so nothing
//!   can clone or close the fd behind it;
//! - its `Drop` deletes it from the poller, and `Drop::drop` runs before the fields are dropped,
//!   so before the socket closes.
//!
//! **Level-triggered, on purpose** (`PollMode::Level`): a socket with data left in it is reported
//! again on the next wait, so a pass that stops reading early cannot strand a datagram. Edge mode
//! would report it once; oneshot (polling's default for `add`) once, until re-armed. Either would
//! stall silently if the door stopped short of `WouldBlock`.

use std::io;
use std::net::{SocketAddrV4, UdpSocket};
use std::sync::Arc;
use std::time::Duration;

use polling::{Event, Events, PollMode, Poller};

/// One server socket, registered with the door's poller under `key` for as long as it lives.
pub(crate) struct Watched {
    sock: UdpSocket,
    poller: Arc<Poller>,
    key: usize,
}

impl Watched {
    /// Registers `sock` (already connected and non-blocking) for readable events under `key`.
    #[allow(unsafe_code)] // the crate's second unsafe call (see the module note); the first is priority.rs
    pub(crate) fn new(sock: UdpSocket, poller: &Arc<Poller>, key: usize) -> io::Result<Watched> {
        // Measurement build only: the kernel stamps each datagram with its arrival time. Before
        // the registration, so a failure here drops a socket the poller never had.
        #[cfg(feature = "socket-time")]
        super::stamp::enable(&sock)?;
        // SAFETY: `add_with_mode` requires that `sock` is deleted from `poller` before it is
        // closed. `sock` moves into the `Watched` returned here, which owns it outright: it is
        // never cloned (`try_clone`), and no fd or reference to it leaves this module, so the
        // only close is when the `Watched` drops. `Watched`'s `Drop::drop` deletes it from the
        // poller, and runs before its fields (the socket among them) are dropped, so the delete
        // comes first. If this call fails, `sock` is dropped unregistered, which is fine.
        unsafe { poller.add_with_mode(&sock, Event::readable(key), PollMode::Level)? };
        Ok(Watched { sock, poller: poller.clone(), key })
    }

    /// Lever C: a second handle on the same socket, for a send thread.
    pub(crate) fn try_clone_sock(&self) -> io::Result<UdpSocket> {
        self.sock.try_clone()
    }

    pub(crate) fn send(&self, d: &[u8]) -> io::Result<usize> {
        self.sock.send(d)
    }

    // The socket-time build reads with `recv_timed` instead; this module's tests still use it.
    #[cfg_attr(feature = "socket-time", allow(dead_code))]
    pub(crate) fn recv(&self, buf: &mut [u8]) -> io::Result<usize> {
        self.sock.recv(buf)
    }

    /// Measurement build only: `recv`, and how long the datagram waited in the socket by the
    /// kernel's receive time (`stamp.rs`).
    #[cfg(feature = "socket-time")]
    pub(crate) fn recv_timed(&self, buf: &mut [u8]) -> io::Result<(usize, Option<Duration>)> {
        super::stamp::recv(&self.sock, buf)
    }

    pub(crate) fn key(&self) -> usize {
        self.key
    }
}

impl Drop for Watched {
    fn drop(&mut self) {
        if let Err(e) = self.poller.delete(&self.sock) {
            println!("KNOX FRONTDOOR | watch: removing server socket {} from the poller failed: {e}", self.key);
        }
    }
}

/// Lever B: a UDP socket bound to `local` that other sockets may share (SO_REUSEADDR and
/// SO_REUSEPORT, through rustix's safe calls), connected to `peer` if one is given. Blocking, as
/// `UdpSocket::bind` leaves it; the caller sets what it needs. On macOS (tested,
/// docs/FRONTDOOR.md, the design note) a datagram from `peer` then comes to this socket, one
/// from anyone else to the unconnected socket, and what this socket sends leaves from `local`.
pub(crate) fn shared_socket(local: SocketAddrV4, peer: Option<SocketAddrV4>) -> io::Result<UdpSocket> {
    use rustix::net::{self, sockopt, AddressFamily, SocketType};
    let fd = net::socket(AddressFamily::INET, SocketType::DGRAM, None)?;
    sockopt::set_socket_reuseaddr(&fd, true)?;
    sockopt::set_socket_reuseport(&fd, true)?;
    net::bind(&fd, &local)?;
    if let Some(p) = peer {
        net::connect(&fd, &p)?;
    }
    Ok(UdpSocket::from(fd))
}

/// The keys of the sockets readable now (a wait of zero: it never blocks the pass).
pub(crate) fn ready(poller: &Poller, events: &mut Events, out: &mut Vec<usize>) -> io::Result<()> {
    events.clear();
    out.clear();
    poller.wait(events, Some(Duration::ZERO))?;
    out.extend(events.iter().map(|e| e.key));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;
    use std::os::fd::AsRawFd;

    fn pair() -> (UdpSocket, UdpSocket) {
        let a = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let b = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        a.connect(b.local_addr().unwrap()).unwrap();
        b.connect(a.local_addr().unwrap()).unwrap();
        a.set_nonblocking(true).unwrap();
        (a, b)
    }

    fn keys(p: &Poller, wait_ms: u64) -> Vec<usize> {
        let mut ev = Events::new();
        p.wait(&mut ev, Some(Duration::from_millis(wait_ms))).unwrap();
        ev.iter().map(|e| e.key).collect()
    }

    /// The control: a socket closed without being deleted, and a new one on the same fd number.
    /// Returns None when the kernel did not give the new socket the old number (no comparison).
    #[allow(unsafe_code)] // the control does on purpose what `Watched` prevents
    fn stale_keys_after_close_without_delete() -> Option<Vec<usize>> {
        let p = Poller::new().unwrap();
        let (a, _peer_a) = pair();
        let fd = a.as_raw_fd();
        // SAFETY: none; this breaks the rule on purpose, in a test, to show what it guards
        // against. The poller and every socket here are dropped at the end of the test.
        unsafe { p.add_with_mode(&a, Event::readable(1), PollMode::Level).unwrap() };
        drop(a);
        let (b, peer_b) = pair();
        if b.as_raw_fd() != fd {
            return None;
        }
        peer_b.send(b"x").unwrap();
        Some(keys(&p, 200))
    }

    #[test]
    fn the_control_shows_whether_this_kernel_has_the_hazard() {
        match stale_keys_after_close_without_delete() {
            None => println!("control: the new socket did not get the old fd number; no comparison"),
            Some(k) if k.contains(&1) => println!("control: the HAZARD is real here: the closed socket's key 1 fired for a new socket"),
            Some(k) => println!("control: this kernel dropped the registration on close (kqueue does); keys seen {k:?}"),
        }
    }

    #[test]
    fn a_dropped_watched_socket_never_fires_for_the_next_socket_on_its_fd() {
        let p = Arc::new(Poller::new().unwrap());
        let (a, _peer_a) = pair();
        let fd = a.as_raw_fd();
        let w = Watched::new(a, &p, 1).unwrap();
        drop(w);
        let (b, peer_b) = pair();
        let same_fd = b.as_raw_fd() == fd;
        let w2 = Watched::new(b, &p, 2).unwrap();
        peer_b.send(b"x").unwrap();
        let k = keys(&p, 200);
        assert!(!k.contains(&1), "the dropped socket's key fired: {k:?}");
        assert!(k.contains(&2), "the new socket's own key did not fire: {k:?} (same fd number: {same_fd})");
        let mut buf = [0u8; 8];
        assert_eq!(w2.recv(&mut buf).unwrap(), 1);
    }

    /// Lever B: a socket connected to one peer on the door's shared port gets that peer's
    /// datagrams; anyone else's still come to the unconnected socket; replies leave from the
    /// door's port.
    #[test]
    fn a_connected_socket_on_the_shared_port_takes_its_peer_and_only_its_peer() {
        let front = shared_socket(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0), None).unwrap();
        let port = front.local_addr().unwrap().port();
        let local = SocketAddrV4::new(Ipv4Addr::LOCALHOST, port);
        let peer = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let other = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let std::net::SocketAddr::V4(pa) = peer.local_addr().unwrap() else { panic!() };
        let own = shared_socket(local, Some(pa)).unwrap();
        for s in [&front, &own] {
            s.set_read_timeout(Some(Duration::from_millis(500))).unwrap();
        }
        peer.send_to(b"p", local).unwrap();
        other.send_to(b"o", local).unwrap();
        let mut buf = [0u8; 8];
        let n = own.recv(&mut buf).unwrap();
        assert_eq!(&buf[..n], b"p", "the peer's datagram came to his socket");
        let (n, from) = front.recv_from(&mut buf).unwrap();
        assert_eq!((&buf[..n], from), (&b"o"[..], other.local_addr().unwrap()), "anyone else's came to the front socket");
        own.send(b"r").unwrap();
        peer.set_read_timeout(Some(Duration::from_millis(500))).unwrap();
        let (_, from) = peer.recv_from(&mut buf).unwrap();
        assert_eq!(from.port(), port, "the reply left from the door's port");
    }

    #[test]
    fn level_triggered_reports_a_socket_again_while_data_is_left() {
        let p = Arc::new(Poller::new().unwrap());
        let (a, peer) = pair();
        let w = Watched::new(a, &p, 7).unwrap();
        peer.send(b"one").unwrap();
        peer.send(b"two").unwrap();
        let (mut ev, mut out) = (Events::new(), Vec::new());
        std::thread::sleep(Duration::from_millis(20));
        ready(&p, &mut ev, &mut out).unwrap();
        assert_eq!(out, vec![7]);
        let mut buf = [0u8; 8];
        w.recv(&mut buf).unwrap(); // one of two read: data is left
        ready(&p, &mut ev, &mut out).unwrap();
        assert_eq!(out, vec![7], "level mode reports it again");
        w.recv(&mut buf).unwrap();
        ready(&p, &mut ev, &mut out).unwrap();
        assert!(out.is_empty(), "nothing left, nothing reported: {out:?}");
    }
}
