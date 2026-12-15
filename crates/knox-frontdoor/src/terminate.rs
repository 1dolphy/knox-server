//! Ending RakNet at the door, so a player can move from one server to another with no
//! disconnect (C2, docs/FRONTDOOR.md "C2: a crossing with no disconnect").
//!
//! For each client the door runs the server side of a RakNet session toward the client
//! (`knox_loadclient::raknet::server::RakServer`), and a RakNet client session of its own toward
//! the player's server. Messages are copied between the two in the class and ordering channel
//! they came in (`on_udp_meta`), so player updates stay UnreliableSequenced and voice stays
//! Unreliable. Only the door's replayed login packets go ReliableOrdered on channel 0.
//!
//! To switch a player to another server, the door logs in there with the client's own login
//! packets. It keeps that server's login replies to itself, and from that server's
//! ConnectedPlayer reply on, sends the client's packets there; the old server's session is
//! closed. The client's session is never touched.
//!
//! The RakNet code is the load client's (`knox_loadclient::raknet`, and its PZ parsers), used
//! as a dependency, not copied.

use std::net::SocketAddrV4;
use std::sync::mpsc::Sender;

#[cfg(feature = "terminate")]
mod engine;
#[cfg(feature = "terminate")]
mod watch;

/// Lever B: the door's front socket, bound so the per-client sockets can share its port.
#[cfg(feature = "terminate")]
pub(crate) fn bind_shared(a: std::net::SocketAddr) -> std::io::Result<std::net::UdpSocket> {
    match a {
        std::net::SocketAddr::V4(v) => watch::shared_socket(v, None),
        std::net::SocketAddr::V6(_) => std::net::UdpSocket::bind(a),
    }
}
// Measurement only (6.C, the socket wait): never in the shipped build.
#[cfg(feature = "socket-time")]
pub(crate) mod stamp;
#[cfg(feature = "terminate")]
pub(crate) use engine::Terminator;

/// One datagram for the terminator from the front door's port.
// Read only by the terminator, which needs the `terminate` feature.
#[cfg_attr(not(feature = "terminate"), allow(dead_code))]
pub(crate) struct Inbound {
    pub from: SocketAddrV4,
    pub data: Vec<u8>,
    /// When the door's receive thread read it, for the door's own delay (`latency`).
    pub at: std::time::Instant,
    /// Measurement build only: how long it waited in the front socket before that read, by the
    /// kernel's receive time (None: no stamp).
    #[cfg(feature = "socket-time")]
    pub waited: Option<std::time::Duration>,
}

/// A control command, answered with one line (or several, for `players`).
// Read only by the terminator, which needs the `terminate` feature.
#[cfg_attr(not(feature = "terminate"), allow(dead_code))]
pub(crate) enum Cmd {
    Players(Sender<String>),
    /// `switch` (hold false), or `prepare` (hold true): log in on that server only up to the
    /// login queue, and send LoginQueueDone and LoadPlayerProfile on `go`. That server reads the
    /// player's row only after those, so the login can run while the old server saves the
    /// player and the row is copied over.
    Switch { who: String, to: usize, hold: bool, reply: Sender<String> },
    /// Releases a `prepare`d login (at once, or as soon as it reaches the hold).
    Go { who: String, reply: Sender<String> },
    /// `detach` (on_next false): close the player's server session now. `detach-next` (on_next
    /// true): right after that server's next message to the client has gone on, so the client's
    /// wait for a server update starts fresh (at most `DETACH_NEXT_WAIT_MS`, then at once).
    Detach { who: String, on_next: bool, reply: Sender<String> },
    /// Restarts every player's gap statistics (a measured window starts now).
    ResetGaps(Sender<String>),
    /// `border on|off`: the door starts crossings itself at the configured line (`--border`).
    Border { on: bool, reply: Sender<String> },
    /// `abort <player>` (from the hand-off helper): a crossing could not go on. Before the
    /// detach, the player simply stays; after it, the door logs the player back in on the
    /// server it left, which holds the newest row.
    Abort { who: String, reply: Sender<String> },
    /// `latency` / `latency reset`: the delay the door itself adds, since the last reset.
    Latency { reset: bool, reply: Sender<String> },
    /// `where <username>`: query which backend a returning player will log into.
    Where { who: String, reply: Sender<String> },
    /// `set-backend <username> <backend>`: pin a returning player's home backend.
    SetBackend { who: String, to: usize, reply: Sender<String> },
    /// `border-status`: report current region split/rects and dynamic balancer shift count.
    BorderStatus(Sender<String>),
    /// `set-border <x>`: move a 2-region vertical split line live without restarting servers.
    SetBorder { x: f32, reply: Sender<String> },
}

