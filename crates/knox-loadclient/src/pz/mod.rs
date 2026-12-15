//! Project Zomboid 42.22.2 packet bodies (the bytes after `0x86 | i16 packet id`).
//!
//! Layouts were read from the game's classes with javap; see notes/server-packets.md,
//! notes/client-packets.md and notes/server-login.md for the field tables and the class each
//! fact came from. All integers are big-endian (java.nio.ByteBuffer default). Strings ("UTF")
//! are an i16 byte count followed by UTF-8.

pub mod character;
pub mod mock;
pub mod recv;
pub mod send;

use crate::wire::{Put, Reader, WResult, WireError};

/// Packet IDs: `PacketTypes$PacketType` ordinals in 42.22.2.
pub mod id {
    pub const CHECKSUM: u16 = 0;
    pub const LOGIN: u16 = 1;
    pub const LOGIN_QUEUE_REQUEST: u16 = 2;
    pub const LOGIN_QUEUE_DONE: u16 = 3;
    pub const LOAD_PLAYER_PROFILE: u16 = 4;
    pub const CREATE_PLAYER: u16 = 5;
    pub const PLAYER_CONNECT: u16 = 6;
    pub const CONNECTED_PLAYER: u16 = 7;
    pub const PLAYER_UPDATE_RELIABLE: u16 = 13;
    pub const PLAYER_UPDATE_UNRELIABLE: u16 = 14;
    /// SyncClothing (17) and SyncVisuals (18): the server's word on a player's worn clothes and
    /// look, after a clothing action (the sitting); both start with the player's i16 online id.
    pub const SYNC_CLOTHING: u16 = 17;
    pub const SYNC_VISUALS: u16 = 18;
    pub const EQUIP: u16 = 19;
    /// State (87): a character's state machine entering or leaving a state (the sitting).
    pub const STATE: u16 = 87;
    /// ObjectModData (199 in the 42.22.2 enum, `sitting/packet-names.txt`); the mock's burst only.
    pub const OBJECT_MOD_DATA: u16 = 199;
    /// NetTimedAction (122): a timed action (equip, unequip, wear, sit) the server runs itself
    /// (the sitting; NOTE-loadclient-sitting-findings.md).
    pub const NET_TIMED_ACTION: u16 = 122;
    pub const SERVER_MAP: u16 = 39;
    pub const SENT_CHUNK: u16 = 40;
    pub const REQUEST_ZIP_LIST: u16 = 41;
    pub const NOT_REQUIRED_IN_ZIP: u16 = 42;
    pub const CHUNK_NOT_READY: u16 = 44;
    pub const ZOMBIE_LIST: u16 = 45;
    pub const ZOMBIE_SIMULATION_UNRELIABLE: u16 = 46;
    pub const ZOMBIE_SIMULATION_RELIABLE: u16 = 47;
    pub const ZOMBIE_SYNC_UNRELIABLE: u16 = 48;
    pub const ZOMBIE_SYNC_RELIABLE: u16 = 49;
    pub const ZOMBIE_DELETE_ON_CLIENT: u16 = 50;
    pub const ZOMBIE_REQUEST: u16 = 51;
    pub const TIME_SYNC: u16 = 100;
    pub const ACCESS_DENIED: u16 = 102;
    pub const PLAYER_TIMEOUT: u16 = 105;
    pub const SYNC_CLOCK: u16 = 106;
    pub const RECEIVE_COMMAND: u16 = 113;
    pub const KICKED: u16 = 115;
    pub const PING: u16 = 116;
    pub const ISO_REGION_CLIENT_REQUEST_FULL_UPDATE: u16 = 194;
    pub const CHUNK_OBJECT_STATE_REQUEST: u16 = 216;
    pub const ADD_ITEM_IN_INVENTORY: u16 = 220;
    pub const EXTRA_INFO: u16 = 222;
    pub const TELEPORT: u16 = 223;
    pub const SYNC_RADIO_DATA: u16 = 297;
    /// PlayerJoinChat (270): the server puts the player in a chat (`ChatManager.
    /// processJoinChatPacket`): i32 `ChatType.value`, i16 tab, then `ChatBase(ByteBufferReader)`:
    /// i32 chat id, bool custom settings, the settings. The sitting's server: server 5, shout 2,
    /// say 1, general 0, radio 3 (admin 4 for an admin).
    pub const PLAYER_JOIN_CHAT: u16 = 270;
    /// ChatMessageFromPlayer (272) and ChatMessageToPlayer (273): `ChatBase.packMessage` both
    /// ways, i32 chat id, UTF author, UTF text; `GeneralChat` adds bool from-Discord.
    pub const CHAT_MESSAGE_FROM_PLAYER: u16 = 272;
    pub const CHAT_MESSAGE_TO_PLAYER: u16 = 273;
}

/// Tiles per chunk side in 42.22.2 (`CHUNKS_PER_WIDTH`).
pub const CHUNK_TILES: i32 = 8;

pub fn put_utf(out: &mut Vec<u8>, s: &str) {
    let b = s.as_bytes();
    assert!(b.len() <= i16::MAX as usize, "UTF string too long");
    out.put_i16be(b.len() as i16);
    out.put_bytes(b);
}

pub fn read_utf<'a>(r: &mut Reader<'a>) -> WResult<&'a str> {
    let n = r.i16be()?;
    if n < 0 {
        return Err(WireError::Invalid("negative UTF length"));
    }
    std::str::from_utf8(r.take(n as usize)?).map_err(|_| WireError::Invalid("UTF-8"))
}

/// Starts a user packet: `0x86 | i16 id`.
pub fn begin(out: &mut Vec<u8>, packet: u16) {
    out.clear();
    out.put_u8(crate::raknet::id::USER_PACKET);
    out.put_u16be(packet);
}

/// Splits a delivered user message into (packet id, body).
pub fn split(m: &[u8]) -> Option<(u16, &[u8])> {
    if m.len() < 3 || m[0] != crate::raknet::id::USER_PACKET {
        return None;
    }
    Some((u16::from_be_bytes([m[1], m[2]]), &m[3..]))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::hex;

    #[test]
    fn utf_is_i16_count_then_utf8() {
        let mut v = Vec::new();
        put_utf(&mut v, "Fake1");
        put_utf(&mut v, "");
        put_utf(&mut v, "é");
        assert_eq!(hex(&v), "000546616b6531" .to_string() + "0000" + "0002c3a9");
        let mut r = Reader::new(&v);
        assert_eq!(read_utf(&mut r).unwrap(), "Fake1");
        assert_eq!(read_utf(&mut r).unwrap(), "");
        assert_eq!(read_utf(&mut r).unwrap(), "é");
    }

    #[test]
    fn user_packet_header() {
        let mut v = Vec::new();
        begin(&mut v, id::SYNC_RADIO_DATA);
        assert_eq!(hex(&v), "860129");
        assert_eq!(split(&[0x86, 0x00, 0x07, 9]), Some((7, &[9u8][..])));
        assert_eq!(split(&[0x85, 0x00, 0x07]), None);
    }
}
