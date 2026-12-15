//! RakNet 4 unconnected handshake. Layouts (RakPeer, RakNet 4.08x, no libcat security):
//!
//! ```text
//! OPEN_CONNECTION_REQUEST_1  05 | magic[16] | protocol u8 | zero padding to (mtu - 28) bytes
//! OPEN_CONNECTION_REPLY_1    06 | magic[16] | server guid u64 | has security u8 (0) | mtu u16
//! OPEN_CONNECTION_REQUEST_2  07 | magic[16] | server address | mtu u16 | client guid u64
//! OPEN_CONNECTION_REPLY_2    08 | magic[16] | server guid u64 | client address | mtu u16 | security bit
//! INCOMPATIBLE_PROTOCOL      19 | protocol u8 | magic[16] | server guid u64
//! ```
//! All integers big-endian. The security flag in reply 2 is a single BitStream bit (0x80 when set).

use super::{id, Address, OFFLINE_MAGIC, UDP_HEADER_SIZE};
use crate::wire::{Put, Reader, WResult, WireError};

fn magic(r: &mut Reader<'_>) -> WResult<()> {
    if r.take(16)? != OFFLINE_MAGIC {
        return Err(WireError::Invalid("offline magic"));
    }
    Ok(())
}

fn expect_id(r: &mut Reader<'_>, want: u8) -> WResult<()> {
    if r.u8()? != want {
        return Err(WireError::Invalid("message id"));
    }
    Ok(())
}

/// Request 1 is padded so that the UDP payload is `mtu - 28` bytes: the server measures the
/// path MTU from its length.
pub fn write_request_1(out: &mut Vec<u8>, protocol: u8, mtu: u16) {
    out.clear();
    out.put_u8(id::OPEN_CONNECTION_REQUEST_1);
    out.put_bytes(&OFFLINE_MAGIC);
    out.put_u8(protocol);
    let total = (mtu - UDP_HEADER_SIZE) as usize;
    if out.len() < total {
        out.resize(total, 0);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Reply1 {
    pub server_guid: u64,
    pub security: bool,
    pub mtu: u16,
}

pub fn read_reply_1(b: &[u8]) -> WResult<Reply1> {
    let mut r = Reader::new(b);
    expect_id(&mut r, id::OPEN_CONNECTION_REPLY_1)?;
    magic(&mut r)?;
    let server_guid = r.u64be()?;
    let security = r.u8()? != 0;
    if security {
        // A secure server would put a cookie and a public key here; this client cannot answer.
        return Ok(Reply1 { server_guid, security, mtu: 0 });
    }
    let mtu = r.u16be()?;
    Ok(Reply1 { server_guid, security, mtu })
}

pub fn write_request_2(out: &mut Vec<u8>, server: Address, mtu: u16, client_guid: u64) {
    out.clear();
    out.put_u8(id::OPEN_CONNECTION_REQUEST_2);
    out.put_bytes(&OFFLINE_MAGIC);
    server.write(out);
    out.put_u16be(mtu);
    out.put_u64be(client_guid);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Reply2 {
    pub server_guid: u64,
    pub client_addr: Address,
    pub mtu: u16,
    pub security: bool,
}

pub fn read_reply_2(b: &[u8]) -> WResult<Reply2> {
    let mut r = Reader::new(b);
    expect_id(&mut r, id::OPEN_CONNECTION_REPLY_2)?;
    magic(&mut r)?;
    let server_guid = r.u64be()?;
    let client_addr = Address::read(&mut r)?;
    let mtu = r.u16be()?;
    // One BitStream bit, MSB first; absent counts as false.
    let security = r.u8().map(|v| v & 0x80 != 0).unwrap_or(false);
    Ok(Reply2 { server_guid, client_addr, mtu, security })
}

/// The server's answer to a request 1 with the wrong protocol byte: tells us its version.
pub fn read_incompatible(b: &[u8]) -> WResult<(u8, u64)> {
    let mut r = Reader::new(b);
    expect_id(&mut r, id::INCOMPATIBLE_PROTOCOL_VERSION)?;
    let v = r.u8()?;
    magic(&mut r)?;
    let guid = r.u64be()?;
    Ok((v, guid))
}

// --- Server side, for the in-process mock server used by tests -------------------------

/// Parses request 1 as a server: returns (protocol, mtu implied by the datagram length).
pub fn read_request_1(b: &[u8]) -> WResult<(u8, u16)> {
    let mut r = Reader::new(b);
    expect_id(&mut r, id::OPEN_CONNECTION_REQUEST_1)?;
    magic(&mut r)?;
    let proto = r.u8()?;
    Ok((proto, b.len() as u16 + UDP_HEADER_SIZE))
}

pub fn write_reply_1(out: &mut Vec<u8>, server_guid: u64, mtu: u16) {
    out.clear();
    out.put_u8(id::OPEN_CONNECTION_REPLY_1);
    out.put_bytes(&OFFLINE_MAGIC);
    out.put_u64be(server_guid);
    out.put_u8(0);
    out.put_u16be(mtu);
}

/// Parses request 2 as a server: (address the client dialled, mtu, client guid).
pub fn read_request_2(b: &[u8]) -> WResult<(Address, u16, u64)> {
    let mut r = Reader::new(b);
    expect_id(&mut r, id::OPEN_CONNECTION_REQUEST_2)?;
    magic(&mut r)?;
    let a = Address::read(&mut r)?;
    let mtu = r.u16be()?;
    let guid = r.u64be()?;
    Ok((a, mtu, guid))
}

pub fn write_reply_2(out: &mut Vec<u8>, server_guid: u64, client: Address, mtu: u16) {
    out.clear();
    out.put_u8(id::OPEN_CONNECTION_REPLY_2);
    out.put_bytes(&OFFLINE_MAGIC);
    out.put_u64be(server_guid);
    client.write(out);
    out.put_u16be(mtu);
    out.put_u8(0); // security bit clear
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::hex;
    use std::net::{Ipv4Addr, SocketAddrV4};

    const MAGIC_HEX: &str = "00ffff00fefefefefdfdfdfd12345678";

    #[test]
    fn request_1_is_padded_to_mtu_minus_udp_header() {
        let mut v = Vec::new();
        write_request_1(&mut v, 6, 1492);
        assert_eq!(v.len(), 1464);
        assert_eq!(hex(&v[..18]), format!("05{MAGIC_HEX}06"));
        assert!(v[18..].iter().all(|&b| b == 0));
        assert_eq!(read_request_1(&v).unwrap(), (6, 1492));
    }

    #[test]
    fn reply_1_layout() {
        let mut v = Vec::new();
        write_reply_1(&mut v, 0x1122334455667788, 1492);
        assert_eq!(hex(&v), format!("06{MAGIC_HEX}1122334455667788" ) + "00" + "05d4");
        let r = read_reply_1(&v).unwrap();
        assert_eq!(r, Reply1 { server_guid: 0x1122334455667788, security: false, mtu: 1492 });
    }

    #[test]
    fn request_2_layout() {
        let server = Address::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 27421));
        let mut v = Vec::new();
        write_request_2(&mut v, server, 1492, 0xa1a2a3a4a5a6a7a8);
        // 27421 = 0x6b1d
        assert_eq!(hex(&v), format!("07{MAGIC_HEX}0480fffffe6b1d05d4a1a2a3a4a5a6a7a8"));
        assert_eq!(read_request_2(&v).unwrap(), (server, 1492, 0xa1a2a3a4a5a6a7a8));
    }

    #[test]
    fn reply_2_round_trip_and_security_bit() {
        let client = Address::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 50000));
        let mut v = Vec::new();
        write_reply_2(&mut v, 7, client, 1200);
        let r = read_reply_2(&v).unwrap();
        assert_eq!(r, Reply2 { server_guid: 7, client_addr: client, mtu: 1200, security: false });
        *v.last_mut().unwrap() = 0x80;
        assert!(read_reply_2(&v).unwrap().security);
    }

    #[test]
    fn wrong_magic_is_rejected() {
        let mut v = Vec::new();
        write_reply_1(&mut v, 1, 1492);
        v[5] ^= 1;
        assert_eq!(read_reply_1(&v), Err(WireError::Invalid("offline magic")));
    }
}
