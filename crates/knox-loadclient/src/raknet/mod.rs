//! A clean-room client for the RakNet 4 wire protocol, as spoken by the native
//! `libRakNet.dylib` that Project Zomboid 42.22.2 ships (a stock RakNet 4.x build without
//! libcat security; see notes/PROTOCOL.md for what was checked and how).
//!
//! * [`offline`]: the unconnected handshake (open-connection request/reply 1 and 2).
//! * [`reliability`]: datagrams, frames, ACK/NAK ranges, resends, ordering, split packets.
//! * [`control`]: the connected-mode control messages (connection request/accepted,
//!   new incoming connection, ping/pong, disconnect).
//! * [`server`]: a server side for production use (the front door), hardened and bounded;
//!   [`mock`] stays the tests' stand-in.

pub mod client;
pub mod control;
pub mod dump;
pub mod mock;
pub mod offline;
pub mod reliability;
pub mod server;

use crate::wire::{Put, Reader, WResult, WireError};
use std::net::{Ipv4Addr, SocketAddrV4};

/// The 16-byte magic that marks RakNet offline (unconnected) messages.
pub const OFFLINE_MAGIC: [u8; 16] = [
    0x00, 0xFF, 0xFF, 0x00, 0xFE, 0xFE, 0xFE, 0xFE, 0xFD, 0xFD, 0xFD, 0xFD, 0x12, 0x34, 0x56, 0x78,
];

/// RakNet 4's `RAKNET_PROTOCOL_VERSION`. Checked against the game's library by the
/// reference-peer test (a mismatch is answered with ID_INCOMPATIBLE_PROTOCOL_VERSION).
pub const DEFAULT_PROTOCOL_VERSION: u8 = 6;

/// RakNet adds this to a UDP payload length to get the "MTU" it negotiates (IPv4 + UDP headers).
pub const UDP_HEADER_SIZE: u16 = 28;

/// The MTUs RakNet 4 tries, largest first (`mtuSizes` in RakPeer).
pub const MTU_SIZES: [u16; 3] = [1492, 1200, 576];

/// `MAXIMUM_NUMBER_OF_INTERNAL_IDS`: addresses listed in connection-accepted / new-incoming.
pub const INTERNAL_IDS: usize = 10;

/// Message identifiers (first byte of every RakNet message). Values checked against the
/// constants in `zombie.core.raknet.RakNetPeerInterface` where the game names them.
pub mod id {
    pub const CONNECTED_PING: u8 = 0x00;
    pub const UNCONNECTED_PING: u8 = 0x01;
    pub const CONNECTED_PONG: u8 = 0x03;
    pub const DETECT_LOST_CONNECTIONS: u8 = 0x04;
    pub const OPEN_CONNECTION_REQUEST_1: u8 = 0x05;
    pub const OPEN_CONNECTION_REPLY_1: u8 = 0x06;
    pub const OPEN_CONNECTION_REQUEST_2: u8 = 0x07;
    pub const OPEN_CONNECTION_REPLY_2: u8 = 0x08;
    pub const CONNECTION_REQUEST: u8 = 0x09;
    pub const CONNECTION_REQUEST_ACCEPTED: u8 = 0x10; // 16 in RakNetPeerInterface
    pub const CONNECTION_ATTEMPT_FAILED: u8 = 0x11; // 17
    pub const ALREADY_CONNECTED: u8 = 0x12; // 18
    pub const NEW_INCOMING_CONNECTION: u8 = 0x13; // 19
    pub const NO_FREE_INCOMING_CONNECTIONS: u8 = 0x14; // 20
    pub const DISCONNECTION_NOTIFICATION: u8 = 0x15; // 21
    pub const CONNECTION_LOST: u8 = 0x16; // 22
    pub const CONNECTION_BANNED: u8 = 0x17; // 23
    pub const INVALID_PASSWORD: u8 = 0x18; // 24
    pub const INCOMPATIBLE_PROTOCOL_VERSION: u8 = 0x19; // 25
    pub const IP_RECENTLY_CONNECTED: u8 = 0x1A;
    pub const UNCONNECTED_PONG: u8 = 0x1C; // 28, "ID_PING" in RakNetPeerInterface
    /// `ID_USER_PACKET_ENUM` = 134 in this build; every Project Zomboid packet starts with it.
    pub const USER_PACKET: u8 = 0x86;
    /// RakVoice, the plugin compiled into the game's libRakNet (knox-voip's NOTE-voip-wire.md
    /// section 2, read from `RakVoice::OnReceive`): open channel request (client to server,
    /// i32 sample rate), its 33-byte reply, close channel, and voice data (UNRELIABLE).
    pub const VOICE_OPEN_REQUEST: u8 = 0x2c; // 44
    pub const VOICE_OPEN_REPLY: u8 = 0x2d; // 45
    pub const VOICE_CLOSE: u8 = 0x2e; // 46
    pub const VOICE_DATA: u8 = 0x2f; // 47

    /// A message for the application rather than for the connection: a Project Zomboid packet
    /// or a RakVoice message. Once connected, these are delivered as user messages; everything
    /// else is RakNet's own business.
    pub fn is_user(id: u8) -> bool {
        id == USER_PACKET || (VOICE_OPEN_REQUEST..=VOICE_DATA).contains(&id)
    }

    pub fn name(id: u8) -> &'static str {
        match id {
            CONNECTED_PING => "connected ping",
            UNCONNECTED_PING => "unconnected ping",
            CONNECTED_PONG => "connected pong",
            DETECT_LOST_CONNECTIONS => "detect lost connections",
            OPEN_CONNECTION_REQUEST_1 => "open connection request 1",
            OPEN_CONNECTION_REPLY_1 => "open connection reply 1",
            OPEN_CONNECTION_REQUEST_2 => "open connection request 2",
            OPEN_CONNECTION_REPLY_2 => "open connection reply 2",
            CONNECTION_REQUEST => "connection request",
            CONNECTION_REQUEST_ACCEPTED => "connection request accepted",
            CONNECTION_ATTEMPT_FAILED => "connection attempt failed",
            ALREADY_CONNECTED => "already connected",
            NEW_INCOMING_CONNECTION => "new incoming connection",
            NO_FREE_INCOMING_CONNECTIONS => "no free incoming connections",
            DISCONNECTION_NOTIFICATION => "disconnection notification",
            CONNECTION_LOST => "connection lost",
            CONNECTION_BANNED => "connection banned",
            INVALID_PASSWORD => "invalid password",
            INCOMPATIBLE_PROTOCOL_VERSION => "incompatible protocol version",
            IP_RECENTLY_CONNECTED => "ip recently connected",
            UNCONNECTED_PONG => "unconnected pong",
            USER_PACKET => "user packet",
            VOICE_OPEN_REQUEST => "voice open channel request",
            VOICE_OPEN_REPLY => "voice open channel reply",
            VOICE_CLOSE => "voice close channel",
            VOICE_DATA => "voice data",
            _ => "other",
        }
    }
}

/// PacketReliability, numbered as in RakNet (and `RakNetPeerInterface.PacketReliability_*`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Reliability {
    Unreliable = 0,
    UnreliableSequenced = 1,
    Reliable = 2,
    ReliableOrdered = 3,
    ReliableSequenced = 4,
}

impl Reliability {
    /// Wire value (3 bits). RakNet maps the *_WITH_ACK_RECEIPT variants (5..7) onto 0, 2, 3
    /// before writing, so only 0..4 appear on the wire.
    pub fn from_wire(v: u8) -> WResult<Self> {
        Ok(match v {
            0 | 5 => Reliability::Unreliable,
            1 => Reliability::UnreliableSequenced,
            2 | 6 => Reliability::Reliable,
            3 | 7 => Reliability::ReliableOrdered,
            4 => Reliability::ReliableSequenced,
            _ => return Err(WireError::Invalid("reliability")),
        })
    }
    pub fn is_reliable(self) -> bool {
        matches!(
            self,
            Reliability::Reliable | Reliability::ReliableOrdered | Reliability::ReliableSequenced
        )
    }
    pub fn is_sequenced(self) -> bool {
        matches!(self, Reliability::UnreliableSequenced | Reliability::ReliableSequenced)
    }
    /// Carries an ordering index and channel (ordered or sequenced).
    pub fn is_ordered_or_sequenced(self) -> bool {
        matches!(
            self,
            Reliability::UnreliableSequenced
                | Reliability::ReliableOrdered
                | Reliability::ReliableSequenced
        )
    }
}

/// A RakNet `SystemAddress` as it is serialised by BitStream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Address {
    V4(SocketAddrV4),
    /// IPv6 addresses are kept raw (RakNet writes the whole `sockaddr_in6`, 28 bytes).
    V6([u8; 28]),
}

impl Address {
    /// Unused address slots as the native library writes them: 0.0.0.0:0 (04 ffffffff 0000).
    pub const UNASSIGNED: Address = Address::V4(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0));

    /// Byte 4, then the IPv4 address with every byte inverted ("so routers don't modify it"),
    /// then the port, both in network order.
    pub fn write(&self, out: &mut Vec<u8>) {
        match self {
            Address::V4(a) => {
                out.put_u8(4);
                for o in a.ip().octets() {
                    out.put_u8(!o);
                }
                out.put_u16be(a.port());
            }
            Address::V6(raw) => {
                out.put_u8(6);
                out.put_bytes(raw);
            }
        }
    }

    pub fn read(r: &mut Reader<'_>) -> WResult<Address> {
        match r.u8()? {
            4 => {
                let b = r.take(4)?;
                let ip = Ipv4Addr::new(!b[0], !b[1], !b[2], !b[3]);
                let port = r.u16be()?;
                Ok(Address::V4(SocketAddrV4::new(ip, port)))
            }
            6 => {
                let mut raw = [0u8; 28];
                raw.copy_from_slice(r.take(28)?);
                Ok(Address::V6(raw))
            }
            _ => Err(WireError::Invalid("address family")),
        }
    }
}

/// Wrapping comparisons for RakNet's 24-bit counters.
pub mod seq24 {
    pub const MASK: u32 = 0x00FF_FFFF;
    pub const HALF: u32 = 0x0080_0000;

    #[inline]
    pub fn add(a: u32, n: u32) -> u32 {
        a.wrapping_add(n) & MASK
    }
    /// Signed distance b - a in the 24-bit ring.
    #[inline]
    pub fn diff(a: u32, b: u32) -> i32 {
        let d = b.wrapping_sub(a) & MASK;
        if d >= HALF { d as i32 - (MASK as i32 + 1) } else { d as i32 }
    }
    /// a is strictly before b.
    #[inline]
    pub fn lt(a: u32, b: u32) -> bool {
        diff(a, b) > 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::hex;

    #[test]
    fn ipv4_address_is_inverted_with_network_order_port() {
        let a = Address::V4(SocketAddrV4::new(Ipv4Addr::new(127, 0, 0, 1), 16261));
        let mut v = Vec::new();
        a.write(&mut v);
        // 4, ~127 ~0 ~0 ~1, port 16261 = 0x3f85
        assert_eq!(hex(&v), "04" .to_string() + "80fffffe" + "3f85");
        let mut r = Reader::new(&v);
        assert_eq!(Address::read(&mut r).unwrap(), a);
    }

    #[test]
    fn seq24_wraps() {
        assert_eq!(seq24::add(seq24::MASK, 1), 0);
        assert!(seq24::lt(seq24::MASK, 0));
        assert!(seq24::lt(5, 6));
        assert!(!seq24::lt(6, 5));
        assert_eq!(seq24::diff(seq24::MASK - 1, 2), 4);
    }

    #[test]
    fn reliability_wire_values() {
        assert_eq!(Reliability::from_wire(3).unwrap(), Reliability::ReliableOrdered);
        assert_eq!(Reliability::from_wire(7).unwrap(), Reliability::ReliableOrdered);
        assert!(Reliability::from_wire(1).unwrap().is_sequenced());
        assert!(!Reliability::Unreliable.is_reliable());
    }
}
