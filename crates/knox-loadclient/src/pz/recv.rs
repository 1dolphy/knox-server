//! Server -> client packet bodies this client reads. Field tables: notes/server-packets.md.
//! Parsers read only what the client needs and never allocate.

use super::read_utf;
use crate::wire::{Reader, WResult, WireError};

/// LoginQueueRequest (2): `QueuePacket$MessageType` enum byte.
pub const QUEUE_NONE: u8 = 0;
pub const QUEUE_CONNECTION_IMMEDIATE: u8 = 1;
pub const QUEUE_PLACE_IN_QUEUE: u8 = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Queue {
    pub kind: u8,
    /// 1-based place, when kind is PlaceInQueue.
    pub place: Option<u8>,
}

pub fn login_queue(b: &[u8]) -> WResult<Queue> {
    let mut r = Reader::new(b);
    let kind = r.u8()?;
    let place = if kind == QUEUE_PLACE_IN_QUEUE { Some(r.u8()?) } else { None };
    Ok(Queue { kind, place })
}

/// LoadPlayerProfile (4) reply.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Profile {
    pub exists: bool,
    pub index: u8,
    pub x: f32,
    pub y: f32,
    pub z: f32,
    pub world_version: i32,
    pub dead: bool,
}

pub fn load_player_profile(b: &[u8]) -> WResult<Profile> {
    let mut r = Reader::new(b);
    let exists = r.bool8()?;
    let index = r.u8()?;
    if !exists {
        return Ok(Profile { exists, index, x: 0.0, y: 0.0, z: 0.0, world_version: 0, dead: false });
    }
    let (x, y, z) = (r.f32be()?, r.f32be()?, r.f32be()?);
    let world_version = r.i32be()?;
    let dead = r.bool8()?;
    let _username = read_utf(&mut r)?;
    Ok(Profile { exists, index, x, y, z, world_version, dead })
}

/// Skips a Kahlua table as `KahluaTableImpl.save` writes it: i32 count, then (key, value)
/// pairs, each a tag byte (0 string, 1 double, 2 table, 3 boolean) and its payload.
pub fn skip_table(r: &mut Reader<'_>, depth: u32) -> WResult<()> {
    if depth > 256 {
        return Err(WireError::Invalid("table nesting"));
    }
    let n = r.i32be()?;
    if n < 0 {
        return Err(WireError::Invalid("table count"));
    }
    for _ in 0..n {
        skip_value(r, depth, true)?;
        skip_value(r, depth, false)?;
    }
    Ok(())
}

fn skip_value(r: &mut Reader<'_>, depth: u32, key: bool) -> WResult<()> {
    match r.u8()? {
        0 => {
            read_utf(r)?;
        }
        1 => r.skip(8)?,
        2 if !key => skip_table(r, depth + 1)?,
        3 if !key => r.skip(1)?,
        _ => return Err(WireError::Invalid("table tag")),
    }
    Ok(())
}

/// Game-time block of ConnectedPlayer: 44 fixed bytes, a has-table byte, maybe a table.
pub fn skip_game_time(r: &mut Reader<'_>) -> WResult<()> {
    r.skip(44)?;
    if r.bool8()? {
        skip_table(r, 0)?;
    }
    Ok(())
}

/// ConnectedPlayer (7), the reply form (starts with -1): this connection's own player.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Connected {
    pub index: u8,
    pub online_id: i16,
    pub bare_hands_id: i32,
    pub x: f32,
    pub y: f32,
    pub z: f32,
}

/// Returns None for the other form (another player joined).
pub fn connected_player(b: &[u8]) -> WResult<Option<Connected>> {
    let mut r = Reader::new(b);
    if r.i16be()? != -1 {
        return Ok(None);
    }
    let index = r.u8()?;
    let online_id = r.i16be()?;
    skip_game_time(&mut r)?;
    let bare_hands_id = r.i32be()?;
    let (x, y, z) = (r.f32be()?, r.f32be()?, r.f32be()?);
    Ok(Some(Connected { index, online_id, bare_hands_id, x, y, z }))
}

pub fn access_denied(b: &[u8]) -> WResult<&str> {
    read_utf(&mut Reader::new(b))
}

/// Kicked (115): description key, reason.
pub fn kicked(b: &[u8]) -> WResult<(&str, &str)> {
    let mut r = Reader::new(b);
    let d = read_utf(&mut r)?;
    let why = read_utf(&mut r).unwrap_or("");
    Ok((d, why))
}

/// TimeSync (100): (client time echoed, server nanoTime).
pub fn time_sync(b: &[u8]) -> WResult<(i64, i64)> {
    let mut r = Reader::new(b);
    Ok((r.i64be()?, r.i64be()?))
}

/// Teleport (223): online id, x, y, z.
pub fn teleport(b: &[u8]) -> WResult<(i16, f32, f32, f32)> {
    let mut r = Reader::new(b);
    Ok((r.i16be()?, r.f32be()?, r.f32be()?, r.f32be()?))
}

/// SentChunk (40): one slice (<= 1000 bytes) of a zlib-compressed chunk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChunkPart {
    pub request: i32,
    pub parts: i32,
    pub index: i32,
    pub size: i32,
    pub offset: i32,
    pub len: i32,
}

pub fn sent_chunk(b: &[u8]) -> WResult<ChunkPart> {
    let mut r = Reader::new(b);
    let p = ChunkPart {
        request: r.i32be()?,
        parts: r.i32be()?,
        index: r.i32be()?,
        size: r.i32be()?,
        offset: r.i32be()?,
        len: r.i32be()?,
    };
    if p.parts <= 0 || p.index < 0 || p.index >= p.parts || p.len < 0 {
        return Err(WireError::Invalid("chunk part"));
    }
    Ok(p)
}

/// NotRequiredInZip (42), server form: i32 count, then (i32 request, bool) per entry.
pub fn not_required(b: &[u8], mut f: impl FnMut(i32)) -> WResult<()> {
    let mut r = Reader::new(b);
    let n = r.i32be()?;
    for _ in 0..n.max(0) {
        let req = r.i32be()?;
        let _flag = r.bool8()?;
        f(req);
    }
    Ok(())
}

/// ChunkNotReady (44): i32 count, i32 request per entry.
pub fn chunk_not_ready(b: &[u8], mut f: impl FnMut(i32)) -> WResult<()> {
    let mut r = Reader::new(b);
    let n = r.i32be()?;
    for _ in 0..n.max(0) {
        f(r.i32be()?);
    }
    Ok(())
}

/// ZombieList (45) and ZombieDeleteOnClient (50): i16 count, i16 zombie id per entry.
pub fn id_list(b: &[u8], mut f: impl FnMut(i16)) -> WResult<i16> {
    let mut r = Reader::new(b);
    let n = r.i16be()?;
    for _ in 0..n.max(0) {
        f(r.i16be()?);
    }
    Ok(n)
}

/// The fields of a ZombiePacket this client keeps, to send the zombie back when it owns it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Zombie {
    pub id: i16,
    pub x: f32,
    pub y: f32,
    pub z: u8,
    pub outfit: i32,
    pub health: i16,
    pub walk_type: u8,
    /// `booleanVariables` (flag 0x08), echoed back as the game's load tester does.
    pub bool_vars: i16,
    pub dir: f32,
    pub skin: i32,
}

/// One ZombiePacket (`character.ZombiePacket` layout; optional fields keyed by the flag byte).
pub fn zombie(r: &mut Reader<'_>) -> WResult<Zombie> {
    let id = r.i16be()?;
    let flags = r.u8()?;
    let (x, y) = (r.f32be()?, r.f32be()?);
    let outfit = r.i32be()?;
    let health = r.i16be()?;
    let walk_type = r.u8()?;
    let bool_vars = if flags & 0x08 != 0 { r.i16be()? } else { 0 };
    let z = if flags & 0x40 != 0 { r.u8()? } else { 0 };
    if flags & 0x02 != 0 {
        r.skip(6)?; // target, timeSinceSeenFlesh, smParamTargetAngle
    }
    let dir = r.f32be()?;
    if flags & 0x04 != 0 {
        r.skip(2 + 1 + 4 + 4 + 1)?; // speedMod, predictionType, realX, realY, realZ
    }
    if flags & 0x01 != 0 {
        r.skip(1)?; // realState
    }
    if flags & 0x20 != 0 {
        r.skip(3)?; // reanimated body id + type
    }
    if flags & 0x10 != 0 {
        match r.u8()? {
            1 => r.skip(2)?,
            2 | 3 => r.skip(12)?,
            _ => {}
        }
    }
    if flags & 0x80 != 0 {
        r.skip(2)?;
        read_utf(r)?;
    }
    let skin = r.i32be()?;
    Ok(Zombie { id, x, y, z, outfit, health, walk_type, bool_vars, dir, skin })
}

/// ZombieSynchronization (48/49): bool, i16 count, ZombiePacket x count.
pub fn zombie_sync(b: &[u8], mut f: impl FnMut(&Zombie)) -> WResult<()> {
    let mut r = Reader::new(b);
    let _neighbour = r.bool8()?;
    let n = r.i16be()?;
    for _ in 0..n.max(0) {
        f(&zombie(&mut r)?);
    }
    Ok(())
}

/// Equip (19), server to client, about another player (EquipPacket.write, server branch): i16
/// the player, then the primary hand's status (u8: 0 Nothing, 1 ItemExist, 2 SameItemAsPrimary),
/// with the whole item after ItemExist, then the secondary hand's. Only the start is read here:
/// (the player, the primary hand's status).
pub fn equip(b: &[u8]) -> WResult<(i16, u8)> {
    let mut r = Reader::new(b);
    let who = r.i16be()?;
    let status = r.u8()?;
    if status > 2 {
        return Err(crate::wire::WireError::Invalid("Equip hand status"));
    }
    Ok((who, status))
}

/// A State's (online id, class name, bool params, stage).
pub type StateMsg<'a> = (i16, &'a str, Vec<(&'a str, bool)>, i32);

/// State (87) in the form a walk's States take (`send::state`): (online id, class name, the
/// bool params, stage). Strict: any other kind of param, a Variables entry or a trailing byte is
/// refused, so the mock can tell a malformed State from a good one. A real client's other States
/// (actions, sitting: nested tables) are refused here too; a client counts those by type.
pub fn state(b: &[u8]) -> WResult<StateMsg<'_>> {
    use crate::wire::WireError::Invalid;
    let mut r = Reader::new(b);
    for _ in 0..3 {
        if !r.f32be()?.is_finite() {
            return Err(Invalid("State position"));
        }
    }
    let who = r.i16be()?;
    if r.u8()? != 1 {
        return Err(Invalid("State character type"));
    }
    let class = super::read_utf(&mut r)?;
    if r.u8()? > 1 {
        return Err(Invalid("State isSubState"));
    }
    let n = r.i32be()?;
    if !(0..=16).contains(&n) {
        return Err(Invalid("State params count"));
    }
    let mut params = Vec::with_capacity(n as usize);
    for _ in 0..n {
        if r.u8()? != 1 {
            return Err(Invalid("State param key kind"));
        }
        let k = super::read_utf(&mut r)?;
        if r.u8()? != 5 {
            return Err(Invalid("State param value kind"));
        }
        let v = r.u8()?;
        if v > 1 {
            return Err(Invalid("State param bool"));
        }
        params.push((k, v == 1));
    }
    if r.i32be()? != 0 {
        return Err(Invalid("State variables"));
    }
    let stage = r.i32be()?;
    if !r.is_empty() {
        return Err(Invalid("trailing bytes after State"));
    }
    Ok((who, class, params, stage))
}

/// The player's own inventory item ids from the server's CreatePlayer (5) reply, in order.
///
/// The reply is u8 player index and IsoPlayer.save; this does not walk the save. It looks for
/// the inventory list the captures show (sitting-r10: the real client's 7 items and two load
/// clients' 2 each): an i16 count k, then k records chained end to end, each i32 1, i32 the
/// bytes that follow, i16 the item's registry id (> 0), u8 0xff, i32 the item id, then the
/// rest of the item. The first offset where k (1 to 500) such records chain inside the body
/// wins. Empty if none does (a reply this does not recognise gives no items, not wrong ones).
pub fn player_items(b: &[u8]) -> Vec<i32> {
    let be16 = |p: usize| i16::from_be_bytes([b[p], b[p + 1]]);
    let be32 = |p: usize| i32::from_be_bytes([b[p], b[p + 1], b[p + 2], b[p + 3]]);
    'start: for p in 0..b.len().saturating_sub(2) {
        let k = be16(p);
        if !(1..=500).contains(&k) {
            continue;
        }
        let mut q = p + 2;
        let mut ids = Vec::with_capacity(k as usize);
        for _ in 0..k {
            if q + 15 > b.len() || be32(q) != 1 || b[q + 10] != 0xff || be16(q + 8) <= 0 {
                continue 'start;
            }
            let size = be32(q + 4);
            if !(7..=65_536).contains(&size) || q + 8 + size as usize > b.len() {
                continue 'start;
            }
            ids.push(be32(q + 11));
            q += 8 + size as usize;
        }
        return ids;
    }
    Vec::new()
}

/// NetTimedAction (122), server to client, about one of this client's actions: (action id,
/// state, the player, the duration in ms for Accept). The sitting: Accept is 12 bytes (u8 id, u8
/// 2, i16 the online id, i64 1000), Done 4 (u8 id, u8 3, i16); Reject, by Action.write, is 4.
pub fn action_reply(b: &[u8]) -> WResult<(u8, u8, i16, Option<i64>)> {
    use crate::wire::WireError::Invalid;
    let mut r = Reader::new(b);
    let (aid, state, who) = (r.u8()?, r.u8()?, r.i16be()?);
    let duration = match state {
        2 => Some(r.i64be()?),
        0 | 3 => None,
        _ => return Err(Invalid("NetTimedAction state")),
    };
    if !r.is_empty() {
        return Err(Invalid("trailing bytes after NetTimedAction"));
    }
    Ok((aid, state, who, duration))
}

/// A client's NetTimedAction Request as `send::equip_weapon_action` and `send::unequip_action`
/// write it: (action id, Lua type, the character's online id, the item id).
pub type ActionRequest<'a> = (u8, &'a str, i16, i32);

/// NetTimedAction (122), client to server, read strictly (for the mock): state Request, player
/// index 0, an empty name, then arguments whose values are of the kinds the captured equip and
/// unequip carry (player, item in the player's inventory, double, bool, nil); a `character` and
/// an `item` are required. Any other value kind or a trailing byte is refused.
pub fn action_request(b: &[u8]) -> WResult<ActionRequest<'_>> {
    use crate::wire::WireError::Invalid;
    let mut r = Reader::new(b);
    let aid = r.u8()?;
    if r.u8()? != 1 || r.i16be()? != 0 {
        return Err(Invalid("NetTimedAction not a Request from player index 0"));
    }
    let class = super::read_utf(&mut r)?;
    if !super::read_utf(&mut r)?.is_empty() {
        return Err(Invalid("NetTimedAction name"));
    }
    let n = r.i32be()?;
    if !(0..=16).contains(&n) {
        return Err(Invalid("NetTimedAction argument count"));
    }
    let (mut who, mut item) = (None, None);
    for _ in 0..n {
        if r.u8()? != 1 {
            return Err(Invalid("NetTimedAction key kind"));
        }
        let k = super::read_utf(&mut r)?;
        match r.u8()? {
            8 => {
                let id = r.i16be()?;
                r.u8()?;
                if k == "character" {
                    who = Some(id);
                }
            }
            6 => {
                if r.u8()? != 7 || r.i16be()? != 0 {
                    return Err(Invalid("NetTimedAction item not in the player's inventory"));
                }
                let id = r.i32be()?;
                if k == "item" {
                    item = Some(id);
                }
            }
            2 => {
                r.f64be()?;
            }
            5 => {
                if r.u8()? > 1 {
                    return Err(Invalid("NetTimedAction bool"));
                }
            }
            27 => {}
            _ => return Err(Invalid("NetTimedAction value kind")),
        }
    }
    if !r.is_empty() {
        return Err(Invalid("trailing bytes after NetTimedAction"));
    }
    match (who, item) {
        (Some(w), Some(i)) => Ok((aid, class, w, i)),
        _ => Err(Invalid("NetTimedAction without character and item")),
    }
}

/// PlayerUpdate (13/14) from another player: online id and predicted position.
pub fn player_update(b: &[u8]) -> WResult<(i16, f32, f32, f32)> {
    let mut r = Reader::new(b);
    let id = r.i16be()?;
    let _type = r.u8()?;
    Ok((id, r.f32be()?, r.f32be()?, r.f32be()?))
}

pub fn player_timeout(b: &[u8]) -> WResult<i16> {
    Reader::new(b).i16be()
}

/// PlayerJoinChat (270): (`ChatType.value`, chat id). `ChatManager.processJoinChatPacket`: i32
/// type value, i16 tab id, then `ChatBase(ByteBufferReader)`: i32 id, bool custom settings, the
/// settings (not read).
pub fn join_chat(b: &[u8]) -> WResult<(i32, i32)> {
    let mut r = Reader::new(b);
    let ty = r.i32be()?;
    let _tab = r.i16be()?;
    let id = r.i32be()?;
    r.bool8()?;
    if !(-1..=8).contains(&ty) {
        return Err(crate::wire::WireError::Invalid("PlayerJoinChat chat type"));
    }
    Ok((ty, id))
}

/// ChatMessageToPlayer (273): (chat id, author, text), `ChatBase.packMessage`; what a chat type
/// adds after (general: bool from-Discord; the server chat: two bytes) is not read.
pub fn chat_message(b: &[u8]) -> WResult<(i32, &str, &str)> {
    let mut r = Reader::new(b);
    let id = r.i32be()?;
    let author = super::read_utf(&mut r)?;
    let text = super::read_utf(&mut r)?;
    Ok((id, author, text))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pz::put_utf;
    use crate::wire::Put;

    #[test]
    fn a_players_own_items_are_read_from_the_create_player_reply() {
        // tests/fixtures/sitting-create-player-s2c.hex: the server's CreatePlayer replies in the
        // sitting (relay client, body). c0 and c1 are load clients (an ID card and a key ring),
        // c2 the real client: the 5 worn items SyncClothing lists, then its ID card and keys.
        let r: Vec<(String, Vec<u8>)> = include_str!("../../tests/fixtures/sitting-create-player-s2c.hex")
            .lines()
            .map(|l| {
                let mut f = l.split_whitespace();
                (f.next().unwrap().to_string(), crate::wire::unhex(f.next().unwrap()).unwrap())
            })
            .collect();
        assert_eq!(r.iter().map(|x| (x.0.as_str(), x.1.len())).collect::<Vec<_>>(), [("c0", 3196), ("c1", 3120), ("c2", 3559)]);
        assert_eq!(player_items(&r[0].1), [582_979_754, 1_920_034_627]);
        assert_eq!(player_items(&r[1].1), [1_446_144_122, 1_065_931_884]);
        assert_eq!(
            player_items(&r[2].1),
            [47_547_101, 1_776_422_504, 133_573_826, 400_491_172, 603_614_135, 161_716_187, 1_078_508_965]
        );
        // A reply cut inside the list, or one with no list, gives nothing rather than a guess.
        assert!(player_items(&r[0].1[..300]).is_empty());
        // Cut inside the second record's body (its header whole): still nothing, not the first id.
        assert!(player_items(&r[0].1[..330]).is_empty());
        // A record whose size is too small to hold its own header: the list is not taken.
        let mut tiny = r[0].1.clone();
        tiny[244 + 4..244 + 8].copy_from_slice(&3i32.to_be_bytes());
        assert!(!player_items(&tiny).contains(&582_979_754));
        assert!(player_items(&[0u8; 200]).is_empty());
    }

    #[test]
    fn action_replies_as_the_server_sent_them() {
        // The sitting: Accept of action 1 (online id 8, 1,000 ms), then Done.
        assert_eq!(action_reply(&crate::wire::unhex("0102000800000000000003e8").unwrap()).unwrap(), (1, 2, 8, Some(1000)));
        assert_eq!(action_reply(&[1, 3, 0, 8]).unwrap(), (1, 3, 8, None));
        assert_eq!(action_reply(&[1, 0, 0, 8]).unwrap(), (1, 0, 8, None));
        assert!(action_reply(&[1, 3, 0, 8, 0]).is_err(), "a trailing byte");
        assert!(action_reply(&[1, 1, 0, 8]).is_err(), "a Request does not come back");
        assert!(action_reply(&[1, 2, 0, 8]).is_err(), "Accept without its duration");
    }

    #[test]
    fn queue_kinds() {
        assert_eq!(login_queue(&[1]).unwrap(), Queue { kind: 1, place: None });
        assert_eq!(login_queue(&[2, 5, 0, 0]).unwrap(), Queue { kind: 2, place: Some(5) });
    }

    #[test]
    fn profile_absent_and_present() {
        assert!(!load_player_profile(&[0, 0]).unwrap().exists);
        let mut v = vec![1, 0];
        v.put_f32be(10630.5);
        v.put_f32be(9790.0);
        v.put_f32be(0.0);
        v.put_i32be(244);
        v.put_bool8(false);
        put_utf(&mut v, "Fake1");
        v.put_i32be(0);
        let p = load_player_profile(&v).unwrap();
        assert_eq!((p.exists, p.x, p.y, p.world_version, p.dead), (true, 10630.5, 9790.0, 244, false));
    }

    #[test]
    fn connected_player_skips_game_time_and_nested_table() {
        let mut v = Vec::new();
        v.put_i16be(-1);
        v.put_u8(0);
        v.put_i16be(17);
        v.extend_from_slice(&[0u8; 44]);
        v.put_u8(1); // has table
        v.put_i32be(2);
        v.put_u8(0); put_utf(&mut v, "k"); v.put_u8(1); v.put_f64be(1.5);
        v.put_u8(1); v.put_f64be(2.0); v.put_u8(2); // nested table value
        v.put_i32be(1); v.put_u8(0); put_utf(&mut v, "b"); v.put_u8(3); v.put_u8(1);
        v.put_i32be(4242);
        v.put_f32be(1.0); v.put_f32be(2.0); v.put_f32be(0.0);
        let c = connected_player(&v).unwrap().unwrap();
        assert_eq!((c.online_id, c.bare_hands_id, c.x, c.y), (17, 4242, 1.0, 2.0));
        let mut other = Vec::new();
        other.put_i16be(3);
        assert_eq!(connected_player(&other).unwrap(), None);
    }

    #[test]
    fn zombie_packet_optional_fields() {
        let mut v = Vec::new();
        v.put_i16be(77);
        v.put_u8(0x40 | 0x04 | 0x10 | 0x01);
        v.put_f32be(5.0); v.put_f32be(6.0);
        v.put_i32be(123); v.put_i16be(100); v.put_u8(2);
        v.put_u8(1); // z
        v.put_f32be(0.5); // dir
        v.put_i16be(1000); v.put_u8(1); v.put_f32be(5.0); v.put_f32be(6.0); v.put_u8(1);
        v.put_u8(3); // realState
        v.put_u8(2); v.put_f32be(1.0); v.put_f32be(2.0); v.put_f32be(0.0); // pfb location
        v.put_i32be(9); // skin
        let z = zombie(&mut Reader::new(&v)).unwrap();
        assert_eq!((z.id, z.z, z.outfit, z.dir, z.skin), (77, 1, 123, 0.5, 9));
    }

    #[test]
    fn chunk_part_rejects_nonsense() {
        let mut v = Vec::new();
        for x in [5, 2, 1, 1500, 1000, 500] {
            v.put_i32be(x);
        }
        assert_eq!(sent_chunk(&v).unwrap().index, 1);
        v[8..12].copy_from_slice(&2i32.to_be_bytes());
        assert!(sent_chunk(&v).is_err());
    }
    #[test]
    fn the_sittings_join_chat_and_chat_messages_read() {
        let u = |s: &str| crate::wire::unhex(s).unwrap();
        // The sitting's PlayerJoinChat bodies, in the order the server sent them: server, shout,
        // say, general, radio (the first 12 bytes of each are enough).
        for (body, want) in [
            ("000000080000000000050101000000003f0080813f800000", (8, 5)),
            ("0000000300000000000201013f8000003e4ccccd3e4ccccd", (3, 2)),
            ("0000000200000000000101013f8000003f8000003f800000", (2, 1)),
            ("0000000000000000000001013f8000003f25a5a600000000", (0, 0)),
            ("0000000600000000000301013f3333333f3333333f333333", (6, 3)),
        ] {
            assert_eq!(join_chat(&u(body)).unwrap(), want);
        }
        assert!(join_chat(&u("00000009000000000001")).is_err(), "cut short");
        assert!(join_chat(&u("0000002a00000000000101")).is_err(), "no such chat type");
        // The server chat's message: two bytes after the text, not read.
        let m = u("00000005000653657276657200364974656d20426173652e4261736562616c6c42617420416464656420696e204b6e6f78536974746572277320696e76656e746f72792e0001");
        assert_eq!(chat_message(&m).unwrap(), (5, "Server", "Item Base.BaseballBat Added in KnoxSitter's inventory."));
        assert!(chat_message(&m[..20]).is_err());
    }
}
