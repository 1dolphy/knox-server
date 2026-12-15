//! Connected-mode RakNet control messages (sent inside reliability-layer frames).
//!
//! ```text
//! CONNECTION_REQUEST           09 | client guid u64 | time u64 | security u8 (0) | password bytes
//! CONNECTION_REQUEST_ACCEPTED  10 | client address | system index u16 | 10 x address
//!                                 | request time u64 | server time u64
//! NEW_INCOMING_CONNECTION      13 | server address | 10 x address | server time u64 | time u64
//! CONNECTED_PING               00 | time u64
//! CONNECTED_PONG               03 | ping time u64 | pong time u64
//! DISCONNECTION_NOTIFICATION   15
//! ```
//! The password runs to the end of the message; its length is implied.

use super::{id, Address, INTERNAL_IDS};
use crate::wire::{Put, Reader, WResult, WireError};

pub fn write_connection_request(out: &mut Vec<u8>, client_guid: u64, time: u64, password: &[u8]) {
    out.clear();
    out.put_u8(id::CONNECTION_REQUEST);
    out.put_u64be(client_guid);
    out.put_u64be(time);
    out.put_u8(0);
    out.put_bytes(password);
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectionRequest<'a> {
    pub client_guid: u64,
    pub time: u64,
    pub password: &'a [u8],
}

pub fn read_connection_request(b: &[u8]) -> WResult<ConnectionRequest<'_>> {
    let mut r = Reader::new(b);
    if r.u8()? != id::CONNECTION_REQUEST {
        return Err(WireError::Invalid("message id"));
    }
    let client_guid = r.u64be()?;
    let time = r.u64be()?;
    let _security = r.u8()?;
    Ok(ConnectionRequest { client_guid, time, password: r.rest() })
}

/// Our own address list: the given address first, the rest unassigned (0.0.0.0:0, which is
/// what the native library writes for unused slots).
pub fn internal_list(first: Address) -> [Address; INTERNAL_IDS] {
    let mut l = [Address::UNASSIGNED; INTERNAL_IDS];
    l[0] = first;
    l
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Accepted {
    pub client_addr: Address,
    pub system_index: u16,
    pub internal: [Address; INTERNAL_IDS],
    pub request_time: u64,
    pub server_time: u64,
}

pub fn read_accepted(b: &[u8]) -> WResult<Accepted> {
    let mut r = Reader::new(b);
    if r.u8()? != id::CONNECTION_REQUEST_ACCEPTED {
        return Err(WireError::Invalid("message id"));
    }
    let client_addr = Address::read(&mut r)?;
    let system_index = r.u16be()?;
    let mut internal = [Address::UNASSIGNED; INTERNAL_IDS];
    for a in internal.iter_mut() {
        *a = Address::read(&mut r)?;
    }
    let request_time = r.u64be()?;
    let server_time = r.u64be()?;
    Ok(Accepted { client_addr, system_index, internal, request_time, server_time })
}

pub fn write_accepted(out: &mut Vec<u8>, a: &Accepted) {
    out.clear();
    out.put_u8(id::CONNECTION_REQUEST_ACCEPTED);
    a.client_addr.write(out);
    out.put_u16be(a.system_index);
    for x in &a.internal {
        x.write(out);
    }
    out.put_u64be(a.request_time);
    out.put_u64be(a.server_time);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NewIncoming {
    pub server: Address,
    pub internal: [Address; INTERNAL_IDS],
    pub server_time: u64,
    pub time: u64,
}

pub fn write_new_incoming(out: &mut Vec<u8>, n: &NewIncoming) {
    out.clear();
    out.put_u8(id::NEW_INCOMING_CONNECTION);
    n.server.write(out);
    for x in &n.internal {
        x.write(out);
    }
    out.put_u64be(n.server_time);
    out.put_u64be(n.time);
}

pub fn read_new_incoming(b: &[u8]) -> WResult<NewIncoming> {
    let mut r = Reader::new(b);
    if r.u8()? != id::NEW_INCOMING_CONNECTION {
        return Err(WireError::Invalid("message id"));
    }
    let server = Address::read(&mut r)?;
    let mut internal = [Address::UNASSIGNED; INTERNAL_IDS];
    for a in internal.iter_mut() {
        *a = Address::read(&mut r)?;
    }
    Ok(NewIncoming { server, internal, server_time: r.u64be()?, time: r.u64be()? })
}

pub fn write_ping(out: &mut Vec<u8>, time: u64) {
    out.clear();
    out.put_u8(id::CONNECTED_PING);
    out.put_u64be(time);
}

pub fn write_pong(out: &mut Vec<u8>, ping_time: u64, pong_time: u64) {
    out.clear();
    out.put_u8(id::CONNECTED_PONG);
    out.put_u64be(ping_time);
    out.put_u64be(pong_time);
}

/// Time carried by a connected ping.
pub fn read_ping(b: &[u8]) -> WResult<u64> {
    let mut r = Reader::new(b);
    r.u8()?;
    r.u64be()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::hex;
    use std::net::{Ipv4Addr, SocketAddrV4};

    #[test]
    fn connection_request_layout() {
        let mut v = Vec::new();
        write_connection_request(&mut v, 0x0102030405060708, 0x10, b"pw");
        assert_eq!(hex(&v), "09010203040506070800000000000000100070 77".replace(' ', ""));
        let r = read_connection_request(&v).unwrap();
        assert_eq!(r.client_guid, 0x0102030405060708);
        assert_eq!(r.password, b"pw");
    }

    #[test]
    fn accepted_round_trip() {
        let a = Accepted {
            client_addr: Address::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 50001)),
            system_index: 3,
            internal: internal_list(Address::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 27421))),
            request_time: 99,
            server_time: 12345,
        };
        let mut v = Vec::new();
        write_accepted(&mut v, &a);
        // id + addr(7) + idx(2) + 10*7 + 16
        assert_eq!(v.len(), 1 + 7 + 2 + 70 + 16);
        assert_eq!(read_accepted(&v).unwrap(), a);
    }

    #[test]
    fn new_incoming_round_trip() {
        let n = NewIncoming {
            server: Address::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 27421)),
            internal: internal_list(Address::UNASSIGNED),
            server_time: 5,
            time: 6,
        };
        let mut v = Vec::new();
        write_new_incoming(&mut v, &n);
        assert_eq!(read_new_incoming(&v).unwrap(), n);
        // Unused slots are 0.0.0.0:0, written inverted: 04 ffffffff 0000.
        assert_eq!(hex(&v[8..15]), "04ffffffff0000");
    }

    #[test]
    fn ping_pong_layout() {
        let mut v = Vec::new();
        write_ping(&mut v, 0x0a);
        assert_eq!(hex(&v), "00000000000000000a");
        assert_eq!(read_ping(&v).unwrap(), 0x0a);
        write_pong(&mut v, 1, 2);
        assert_eq!(hex(&v), "0300000000000000010000000000000002");
    }
}
