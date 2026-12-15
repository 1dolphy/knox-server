//! The load client talks only to servers on this machine.
//!
//! It is a test rig for the owner's own servers (the stock server and Knox Server, run in their
//! sandboxes on this machine). The owner decided on 2026-11-28 that it may not be pointed at
//! anyone else's: every address it sends to, forwards to or listens on must be a loopback
//! address (127.0.0.0/8 or ::1). [`check`] is called wherever such an address enters: the
//! runner before it opens a socket, the `knox-loadclient` command line, and the recorder's
//! relay.

use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

/// `Ok` for an address on this machine; otherwise an error naming it, and nothing is opened.
pub fn check(addr: SocketAddr) -> io::Result<()> {
    if addr.ip().is_loopback() {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("knox-loadclient only talks to servers on this machine (127.0.0.1 or ::1); refusing {addr}"),
        ))
    }
}

/// The local address to bind a socket that talks to `peer`: loopback, of the same family.
pub fn bind_for(peer: SocketAddr) -> SocketAddr {
    match peer.ip() {
        IpAddr::V4(_) => SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        IpAddr::V6(_) => SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), 0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn this_machine_is_accepted() {
        for a in ["127.0.0.1:16261", "127.0.0.2:27421", "[::1]:16261"] {
            assert!(check(a.parse().unwrap()).is_ok(), "{a}");
        }
    }

    /// The control for the test above: the same check refuses every address that is not on
    /// this machine, the unspecified ones included (they would send to the network).
    #[test]
    fn other_machines_are_refused() {
        for a in ["192.168.1.10:16261", "10.0.0.1:16261", "203.0.113.7:16261", "0.0.0.0:16261", "[::]:16261", "[2001:db8::1]:16261"] {
            let e = check(a.parse().unwrap()).expect_err(a);
            assert_eq!(e.kind(), io::ErrorKind::PermissionDenied, "{a}");
            let shown = a.parse::<SocketAddr>().unwrap().to_string();
            assert!(e.to_string().contains(&shown), "the refusal names the address: {e}");
        }
    }

    #[test]
    fn sockets_bind_to_loopback_of_the_peers_family() {
        assert_eq!(bind_for("127.0.0.1:1".parse().unwrap()), "127.0.0.1:0".parse().unwrap());
        assert_eq!(bind_for("[::1]:1".parse().unwrap()), "[::1]:0".parse().unwrap());
    }
}
