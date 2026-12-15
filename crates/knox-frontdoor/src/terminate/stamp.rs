//! The kernel's receive time of each server datagram, for measuring how long it waited in the
//! door's socket before the read. **Measurement only:** this module is in the build only with the
//! `socket-time` feature, which the shipped door does not use (the conductor's decision,
//! 2026-11-30 12:10Z: 6.C stays NOT PROVED until this wait is measured).
//!
//! `SO_TIMESTAMP` on a socket makes the kernel attach to each datagram, as ancillary data, the
//! wall-clock time it arrived. Only `recvmsg` returns it. Neither std nor rustix (already in the
//! tree through `polling`) offers that. nix does, but nix is not in this machine's crate cache, and
//! a download waits for the owner's word. So this module calls libc (=0.2.191, already in the lock
//! through `polling`'s tree) directly, with the discipline of `priority.rs`: each unsafe call alone
//! in one function, `allow` on that function only. The crate root's `deny` and `main.rs`'s `forbid`
//! stay. There are two calls: `setsockopt` once per socket, and `recvmsg` per read. The control
//! message is parsed in safe code from a copy of its bytes.
//!
//! The wait is `SystemTime::now()` taken just after `recvmsg`, minus the kernel's stamp. Both are
//! wall clock, and the stamp is to the microsecond.

use std::io;
use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::os::fd::AsRawFd;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Asks the kernel to stamp every datagram this socket receives with its arrival time.
#[allow(unsafe_code)] // measurement build only (feature socket-time): one setsockopt on a socket we own
pub(crate) fn enable(sock: &UdpSocket) -> io::Result<()> {
    let on: libc::c_int = 1;
    // SAFETY: `sock` is a live socket for the whole call (we hold a borrow of it). The option
    // value is a pointer to a c_int on this stack frame, valid for the call, and its size is
    // given exactly. setsockopt does not keep the pointer.
    let rc = unsafe {
        libc::setsockopt(
            sock.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_TIMESTAMP,
            (&on as *const libc::c_int).cast(),
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        )
    };
    if rc == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
}

/// Reads one datagram into `buf`. Returns its length, and how long it waited in the socket by
/// the kernel's stamp (None if the datagram came without one, or the clock went backwards).
pub(crate) fn recv(sock: &UdpSocket, buf: &mut [u8]) -> io::Result<(usize, Option<Duration>)> {
    let (n, stamp, after, _) = recv_stamp(sock, buf, false)?;
    Ok((n, stamp.and_then(|t| after.duration_since(t).ok())))
}

/// `recv`, with the sender's address, for the door's front socket (the up side's wait). The
/// address is None for anything but IPv4.
pub(crate) fn recv_from(sock: &UdpSocket, buf: &mut [u8]) -> io::Result<(usize, Option<SocketAddrV4>, Option<Duration>)> {
    let (n, stamp, after, from) = recv_stamp(sock, buf, true)?;
    Ok((n, from, stamp.and_then(|t| after.duration_since(t).ok())))
}

/// Reads one datagram into `buf`: its length, the kernel's stamp of its arrival (None without
/// one), the wall clock just after the read, and (if `want_from`) the sender's IPv4 address.
#[allow(unsafe_code)] // measurement build only (feature socket-time): one recvmsg into buffers we own
fn recv_stamp(sock: &UdpSocket, buf: &mut [u8], want_from: bool) -> io::Result<(usize, Option<SystemTime>, SystemTime, Option<SocketAddrV4>)> {
    // u64 words, so the control buffer is aligned for any cmsghdr; 64 bytes holds one timeval
    // message with room to spare. The name buffer holds any sockaddr (128 bytes, as
    // sockaddr_storage).
    let mut cbuf = [0u64; 8];
    let mut nbuf = [0u64; 16];
    let mut iov = libc::iovec { iov_base: buf.as_mut_ptr().cast(), iov_len: buf.len() };
    let mut msg = libc::msghdr {
        msg_name: if want_from { nbuf.as_mut_ptr().cast() } else { std::ptr::null_mut() },
        msg_namelen: if want_from { std::mem::size_of_val(&nbuf) as libc::socklen_t } else { 0 },
        msg_iov: &mut iov,
        msg_iovlen: 1,
        msg_control: cbuf.as_mut_ptr().cast(),
        msg_controllen: std::mem::size_of_val(&cbuf) as _,
        msg_flags: 0,
    };
    // SAFETY: `sock` is live for the call. `msg` points at one iovec over `buf` (its exact
    // length), at `cbuf` (its exact size) and, if `want_from`, at `nbuf` (its exact size); all
    // live on this frame or are borrowed mutably for the whole call, and recvmsg writes only
    // within the lengths given. No pointer outlives the call.
    let n = unsafe { libc::recvmsg(sock.as_raw_fd(), &mut msg, 0) };
    let after = SystemTime::now();
    if n < 0 {
        return Err(io::Error::last_os_error());
    }
    let clen = (msg.msg_controllen as usize).min(std::mem::size_of_val(&cbuf));
    let bytes: Vec<u8> = cbuf.iter().flat_map(|w| w.to_ne_bytes()).take(clen).collect();
    let from = if want_from {
        let nl = (msg.msg_namelen as usize).min(std::mem::size_of_val(&nbuf));
        v4_of(&nbuf.iter().flat_map(|w| w.to_ne_bytes()).take(nl).collect::<Vec<u8>>())
    } else {
        None
    };
    Ok((n as usize, stamp_of(&bytes), after, from))
}

/// An IPv4 `sockaddr_in` from its bytes. macOS: length u8, family u8; Linux: family u16. Then
/// the port and the address, both in network order.
fn v4_of(b: &[u8]) -> Option<SocketAddrV4> {
    if b.len() < 8 {
        return None;
    }
    let family = if cfg!(target_os = "macos") { b[1] as i32 } else { u16::from_ne_bytes([b[0], b[1]]) as i32 };
    if family != libc::AF_INET {
        return None;
    }
    let port = u16::from_be_bytes([b[2], b[3]]);
    Some(SocketAddrV4::new(Ipv4Addr::new(b[4], b[5], b[6], b[7]), port))
}

/// Header size of a control message and the alignment of its data, as the C macros give them.
#[cfg(target_os = "macos")]
const CMSG_ALIGN: usize = 4; // __DARWIN_ALIGN32
#[cfg(not(target_os = "macos"))]
const CMSG_ALIGN: usize = std::mem::size_of::<usize>();

fn align(n: usize) -> usize {
    (n + CMSG_ALIGN - 1) & !(CMSG_ALIGN - 1)
}

/// The `SCM_TIMESTAMP` time in a control buffer, parsed from its bytes.
fn stamp_of(c: &[u8]) -> Option<SystemTime> {
    let hdr = std::mem::size_of::<libc::cmsghdr>();
    let len_size = std::mem::size_of::<libc::socklen_t>().max(if cfg!(target_os = "macos") { 4 } else { std::mem::size_of::<usize>() });
    let mut at = 0usize;
    while at + hdr <= c.len() {
        let len = match len_size {
            4 => u32::from_ne_bytes(c[at..at + 4].try_into().ok()?) as usize,
            _ => u64::from_ne_bytes(c[at..at + 8].try_into().ok()?) as usize,
        };
        let level = i32::from_ne_bytes(c[at + len_size..at + len_size + 4].try_into().ok()?);
        let kind = i32::from_ne_bytes(c[at + len_size + 4..at + len_size + 8].try_into().ok()?);
        if len < hdr || at + len > c.len() {
            return None;
        }
        if level == libc::SOL_SOCKET && kind == libc::SCM_TIMESTAMP {
            let d = &c[at + align(hdr)..at + len];
            // timeval: tv_sec is an i64 on both; tv_usec an i32 on macOS, an i64 on Linux.
            let sec = i64::from_ne_bytes(d.get(0..8)?.try_into().ok()?);
            let usec = if cfg!(target_os = "macos") {
                i32::from_ne_bytes(d.get(8..12)?.try_into().ok()?) as i64
            } else {
                i64::from_ne_bytes(d.get(8..16)?.try_into().ok()?)
            };
            if sec < 0 || !(0..1_000_000).contains(&usec) {
                return None;
            }
            return Some(UNIX_EPOCH + Duration::from_secs(sec as u64) + Duration::from_micros(usec as u64));
        }
        at += align(len).max(1);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    fn pair() -> (UdpSocket, UdpSocket) {
        let a = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let b = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        a.connect(b.local_addr().unwrap()).unwrap();
        b.connect(a.local_addr().unwrap()).unwrap();
        enable(&a).unwrap();
        (a, b)
    }

    /// The control (a): a datagram left in the socket for a known time shows that time.
    #[test]
    fn a_datagram_left_5_ms_shows_a_wait_of_5_ms() {
        let (a, peer) = pair();
        peer.send(b"x").unwrap();
        let sent = Instant::now();
        std::thread::sleep(Duration::from_millis(5));
        let mut buf = [0u8; 16];
        let (n, w) = recv(&a, &mut buf).unwrap();
        let held = sent.elapsed();
        let w = w.expect("no kernel stamp on the datagram");
        println!("control (a), slept 5 ms: measured wait {w:?}, held for {held:?} by the test's own clock");
        assert_eq!(n, 1);
        assert!(held >= Duration::from_millis(5));
        let diff = (w.as_secs_f64() - held.as_secs_f64()).abs();
        assert!(diff <= 0.0002, "measured {w:?} against {held:?}: {:.3} ms apart", diff * 1e3);
    }

    /// The control (a), no sleep: a datagram read at once shows almost no wait.
    #[test]
    fn a_datagram_read_at_once_shows_under_0_2_ms() {
        let (a, peer) = pair();
        peer.send(b"y").unwrap();
        let mut buf = [0u8; 16];
        let (n, w) = recv(&a, &mut buf).unwrap(); // a blocking socket: returns once it is there
        let w = w.expect("no kernel stamp on the datagram");
        println!("control (a), no sleep: measured wait {w:?}");
        assert_eq!(n, 1);
        assert!(w < Duration::from_micros(200), "measured {w:?}");
    }

    /// The control (a), the conductor's added case: two datagrams sent 5 ms apart and read
    /// together. Their stamps must differ by the gap between the sends, so each stamp belongs to
    /// its own datagram and not to the read.
    #[test]
    fn two_datagrams_5_ms_apart_read_together_keep_their_own_stamps() {
        let (a, peer) = pair();
        peer.send(b"1").unwrap();
        let first = Instant::now();
        std::thread::sleep(Duration::from_millis(5));
        peer.send(b"2").unwrap();
        let gap = first.elapsed();
        std::thread::sleep(Duration::from_millis(5)); // both wait; then both are read at once
        let mut buf = [0u8; 16];
        let (n1, s1, _, _) = recv_stamp(&a, &mut buf, false).unwrap();
        assert_eq!((n1, buf[0]), (1, b'1'));
        let (n2, s2, _, _) = recv_stamp(&a, &mut buf, false).unwrap();
        assert_eq!((n2, buf[0]), (1, b'2'));
        let d = s2.expect("no stamp on the second").duration_since(s1.expect("no stamp on the first")).unwrap();
        println!("control (a), two datagrams: stamps {d:?} apart, sends {gap:?} apart by the test's own clock");
        assert!(gap >= Duration::from_millis(5));
        let diff = (d.as_secs_f64() - gap.as_secs_f64()).abs();
        assert!(diff <= 0.0002, "stamps {d:?} apart against sends {gap:?}: {:.3} ms off", diff * 1e3);
    }

    /// The front socket's read: the sender's address comes back with the stamp.
    #[test]
    fn recv_from_gives_the_sender_and_the_wait() {
        let a = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        enable(&a).unwrap();
        let b = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        b.send_to(b"w", a.local_addr().unwrap()).unwrap();
        let mut buf = [0u8; 16];
        let (n, from, w) = recv_from(&a, &mut buf).unwrap();
        assert_eq!(n, 1);
        assert_eq!(from.map(std::net::SocketAddr::V4), Some(b.local_addr().unwrap()));
        assert!(w.is_some());
    }

    #[test]
    fn no_stamp_without_the_option() {
        let a = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let b = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        a.connect(b.local_addr().unwrap()).unwrap();
        b.connect(a.local_addr().unwrap()).unwrap();
        b.send(b"z").unwrap();
        let mut buf = [0u8; 16];
        let (n, w) = recv(&a, &mut buf).unwrap();
        assert_eq!((n, w), (1, None));
    }
}
