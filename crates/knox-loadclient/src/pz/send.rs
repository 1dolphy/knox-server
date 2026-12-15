//! Client -> server packet bodies. Field tables and their sources: notes/client-packets.md.
//! Every function writes a complete user packet (`0x86 | i16 id | body`) into `out`.

use super::recv::Zombie;
use super::{begin, id, put_utf};
use crate::wire::Put;

/// Login (1): username, password, version string, then i32 1 (as FakeClientManager sends).
pub fn login(out: &mut Vec<u8>, username: &str, password: &str, version: &str) {
    begin(out, id::LOGIN);
    put_utf(out, username);
    put_utf(out, password);
    put_utf(out, version);
    out.put_i32be(1);
}

/// LoginQueueRequest (2): empty.
pub fn login_queue_request(out: &mut Vec<u8>) {
    begin(out, id::LOGIN_QUEUE_REQUEST);
}

/// LoginQueueDone (3): i64 load time in ms (the load tester sends 100).
pub fn login_queue_done(out: &mut Vec<u8>, ms: i64) {
    begin(out, id::LOGIN_QUEUE_DONE);
    out.put_i64be(ms);
}

/// LoadPlayerProfile (4): u8 player index.
pub fn load_player_profile(out: &mut Vec<u8>) {
    begin(out, id::LOAD_PLAYER_PROFILE);
    out.put_u8(0);
}

/// PlayerConnect (6): u8 player index, u8 chunk range (13), u8 extra-info flags (2 = ghost).
pub fn player_connect(out: &mut Vec<u8>, range: u8, ghost: bool) {
    begin(out, id::PLAYER_CONNECT);
    out.put_u8(0);
    out.put_u8(range);
    out.put_u8(if ghost { 2 } else { 0 });
}

/// IsoRegionClientRequestFullUpdate (194): empty; sent on entering the world.
pub fn iso_region_full_update(out: &mut Vec<u8>) {
    begin(out, id::ISO_REGION_CLIENT_REQUEST_FULL_UPDATE);
}

/// RequestZipList (41): i32 n, n x (i32 request, i32 wx, i32 wy), then n x i64 crc (0 = not cached).
/// RequestZipList: i32 n, then per chunk i32 request, i32 wx, i32 wy, i64 crc (0 = not
/// cached), interleaved (`RequestZipListPacket.parse` reads them in one loop; the game's load
/// tester sends exactly this in real-server capture 1).
pub fn request_zip_list(out: &mut Vec<u8>, reqs: &[(i32, i32, i32)]) {
    begin(out, id::REQUEST_ZIP_LIST);
    out.put_i32be(reqs.len() as i32);
    for &(r, x, y) in reqs {
        out.put_i32be(r);
        out.put_i32be(x);
        out.put_i32be(y);
        out.put_i64be(0); // crc: not cached
    }
}

/// NotRequiredInZip (42), client form: i32 n, n x i32 request (cancel).
pub fn not_required(out: &mut Vec<u8>, reqs: &[i32]) {
    begin(out, id::NOT_REQUIRED_IN_ZIP);
    out.put_i32be(reqs.len() as i32);
    for &r in reqs {
        out.put_i32be(r);
    }
}

/// ChunkObjectStateRequest (216): i32 (2 x n), then n x (i16 wx, i16 wy).
pub fn chunk_object_state_request(out: &mut Vec<u8>, chunks: &[(i32, i32)]) {
    begin(out, id::CHUNK_OBJECT_STATE_REQUEST);
    out.put_i32be(2 * chunks.len() as i32);
    for &(x, y) in chunks {
        out.put_i16be(x as i16);
        out.put_i16be(y as i16);
    }
}

/// TimeSync (100): i64 client nanoTime, i64 0.
pub fn time_sync(out: &mut Vec<u8>, nanos: i64) {
    begin(out, id::TIME_SYNC);
    out.put_i64be(nanos);
    out.put_i64be(0);
}

/// SyncRadioData (297): bool voip, i32 4, i32 0, i32 max voice distance, i32 x, i32 y.
pub fn sync_radio_data(out: &mut Vec<u8>, max_distance: i32, x: f32, y: f32) {
    sync_radio_data_with(out, max_distance, &[], x, y);
}

/// SyncRadioData (297) with radios: bool canHearAll, i32 n = 4 x entries, then per entry
/// i32 freq, i32 range, i32 x, i32 y (big-endian); the player's own entry (0, max voice
/// distance) first, then one (freq, range) entry per radio, each at the player's position
/// (knox-voip's NOTE-voip-wire.md section 2). With no radios, the bytes are `sync_radio_data`'s.
pub fn sync_radio_data_with(out: &mut Vec<u8>, max_distance: i32, radios: &[(i32, i32)], x: f32, y: f32) {
    begin(out, id::SYNC_RADIO_DATA);
    out.put_bool8(false);
    out.put_i32be(4 * (1 + radios.len() as i32));
    for (freq, range) in std::iter::once((0, max_distance)).chain(radios.iter().copied()) {
        out.put_i32be(freq);
        out.put_i32be(range);
        out.put_i32be(x as i32);
        out.put_i32be(y as i32);
    }
}

/// Equip (19), client to server (EquipPacket.write, client branch): i16 0 (the player index,
/// ConnectionPlayer), i32 primary hand item id, i32 secondary hand item id; -1 is none. The
/// server looks each id up in its own copy of the player's inventory (an id it does not find
/// equips nothing) and sends the other clients the whole item (`recv::equip`).
pub fn equip(out: &mut Vec<u8>, primary: i32, secondary: i32) {
    begin(out, id::EQUIP);
    out.put_i16be(0);
    out.put_i32be(primary);
    out.put_i32be(secondary);
}

/// The timed actions this client sends (the Lua class names the real client puts in them).
pub const EQUIP_WEAPON_ACTION: &str = "ISEquipWeaponAction";
pub const UNEQUIP_ACTION: &str = "ISUnequipAction";
pub const WEAR_CLOTHING_ACTION: &str = "ISWearClothing";
/// `Transaction$TransactionState` ordinals (javap: the enum's static initialiser order).
pub const ACTION_REJECT: u8 = 0;
pub const ACTION_REQUEST: u8 = 1;
pub const ACTION_ACCEPT: u8 = 2;
pub const ACTION_DONE: u8 = 3;

/// NetTimedAction (122), client to server, a Request: Action.write (u8 action id, u8 state,
/// ConnectionPlayer i16 0, the local player index), then UTF the action's Lua type, UTF its
/// name (empty in every capture), then its arguments as PZNetKahluaTableImpl saves them: i32
/// count, and per entry u8 1 and a UTF key, then a value type and the value. Sent
/// ReliableOrdered on ordering channel 1 (the capture's frames; Equip and State are on 0).
fn action_head(out: &mut Vec<u8>, action_id: u8, class: &str, nargs: i32) {
    begin(out, id::NET_TIMED_ACTION);
    out.put_u8(action_id);
    out.put_u8(ACTION_REQUEST);
    out.put_i16be(0);
    put_utf(out, class);
    put_utf(out, "");
    out.put_i32be(nargs);
}

fn arg_key(out: &mut Vec<u8>, k: &str) {
    out.put_u8(1);
    put_utf(out, k);
}

/// The argument kinds the captured equip and unequip actions carry. Values, as the bytes show
/// them: 8 a player (i16 online id, u8 local index), 6 an inventory item (ContainerID: u8 type,
/// 7 PlayerInventory, i16 0; then i32 item id), 2 a double, 5 a bool, 27 nil (no bytes: the
/// captured bodies end on it).
fn arg_character(out: &mut Vec<u8>, online_id: i16) {
    arg_key(out, "character");
    out.put_u8(8);
    out.put_i16be(online_id);
    out.put_u8(0);
}

fn arg_item(out: &mut Vec<u8>, item_id: i32) {
    arg_key(out, "item");
    out.put_u8(6);
    out.put_u8(7);
    out.put_i16be(0);
    out.put_i32be(item_id);
}

fn arg_max_time(out: &mut Vec<u8>) {
    arg_key(out, "maxTimeInit");
    out.put_u8(2);
    out.put_f64be(50.0);
}

fn arg_bool(out: &mut Vec<u8>, k: &str, v: bool) {
    arg_key(out, k);
    out.put_u8(5);
    out.put_u8(v as u8);
}

fn arg_nil(out: &mut Vec<u8>, k: &str) {
    arg_key(out, k);
    out.put_u8(27);
}

/// ISEquipWeaponAction on an item the player's inventory holds, into the primary hand, one
/// hand, as the real client sent it for a bat (the sitting): character, item, maxTimeInit 50,
/// primary true, twoHands false, alwaysTurnOn nil.
pub fn equip_weapon_action(out: &mut Vec<u8>, action_id: u8, online_id: i16, item_id: i32) {
    action_head(out, action_id, EQUIP_WEAPON_ACTION, 6);
    arg_character(out, online_id);
    arg_item(out, item_id);
    arg_max_time(out);
    arg_bool(out, "primary", true);
    arg_bool(out, "twoHands", false);
    arg_nil(out, "alwaysTurnOn");
}

/// ISUnequipAction: character, item, maxTimeInit 50, reason nil (the sitting).
pub fn unequip_action(out: &mut Vec<u8>, action_id: u8, online_id: i16, item_id: i32) {
    action_head(out, action_id, UNEQUIP_ACTION, 4);
    arg_character(out, online_id);
    arg_item(out, item_id);
    arg_max_time(out);
    arg_nil(out, "reason");
}

/// ISWearClothing: character, item (the sitting's, 57 bytes, putting the belt back on). Taking a
/// worn item off is `unequip_action` on it, as the real client did.
pub fn wear_clothing_action(out: &mut Vec<u8>, action_id: u8, online_id: i16, item_id: i32) {
    action_head(out, action_id, WEAR_CLOTHING_ACTION, 2);
    arg_character(out, online_id);
    arg_item(out, item_id);
}

/// The two states a walk goes through, as the real 42.22.2 client names them (the sitting).
pub const MOVEMENT_STATE: &str = "zombie.ai.states.player.PlayerMovementState";
pub const IDLE_STATE: &str = "zombie.ai.states.IdleState";
/// `State$Stage` as the sitting's States carry it: 0 entering the state, 2 leaving it.
pub const STAGE_ENTER: i32 = 0;
pub const STAGE_EXIT: i32 = 2;

/// State (87), ReliableOrdered on channel 0 (the sitting: NOTE-loadclient-sitting-findings.md),
/// in StatePacket's write order (javap, signatures and control flow only): Position (f32 x, y,
/// z), CharacterID (i16 online id, u8 character type: 1 for a player in the capture), StateID
/// (UTF class name), bool isSubState, the params table (i32 n; per entry u8 1 and a UTF key,
/// u8 5 and a bool value: the only kinds a walk's States carry), Variables (i32 n = 0 here),
/// i32 stage. The client's own online id goes in, and the server passes it on unchanged.
#[allow(clippy::too_many_arguments)]
pub fn state(out: &mut Vec<u8>, x: f32, y: f32, z: f32, online_id: i16, class: &str, params: &[(&str, bool)], stage: i32) {
    begin(out, id::STATE);
    out.put_f32be(x);
    out.put_f32be(y);
    out.put_f32be(z);
    out.put_i16be(online_id);
    out.put_u8(1);
    put_utf(out, class);
    out.put_u8(0);
    out.put_i32be(params.len() as i32);
    for &(k, v) in params {
        out.put_u8(1);
        put_utf(out, k);
        out.put_u8(5);
        out.put_u8(v as u8);
    }
    out.put_i32be(0);
    out.put_i32be(stage);
}

/// ZombieRequest (51): i16 n, n x i16 zombie id (owned zombies we have not seen yet).
pub fn zombie_request(out: &mut Vec<u8>, ids: &[i16]) {
    begin(out, id::ZOMBIE_REQUEST);
    out.put_i16be(ids.len() as i16);
    for &z in ids {
        out.put_i16be(z);
    }
}

/// One ZombiePacket with no optional fields (flag byte 0, or 0x40 when z != 0): a zombie we
/// own, standing where the server last put it. The server fills the defaults (no target,
/// speedMod 1000, no prediction, real position = position, state Idle).
/// One owned zombie, standing where the server last put it: flags as the game's load tester
/// rebuilds them for an idle zombie (0x08 if it has boolean variables, 0x40 if z != 0).
pub fn put_idle_zombie(out: &mut Vec<u8>, z: &Zombie) {
    out.put_i16be(z.id);
    out.put_u8(if z.bool_vars != 0 { 0x08 } else { 0 } | if z.z != 0 { 0x40 } else { 0 });
    out.put_f32be(z.x);
    out.put_f32be(z.y);
    out.put_i32be(z.outfit);
    out.put_i16be(z.health);
    out.put_u8(z.walk_type);
    if z.bool_vars != 0 {
        out.put_i16be(z.bool_vars);
    }
    if z.z != 0 {
        out.put_u8(z.z);
    }
    out.put_f32be(z.dir);
    out.put_i32be(z.skin);
}

/// ZombieSimulationUnreliable (46): i16 n, n ZombiePackets.
pub fn zombie_simulation(out: &mut Vec<u8>, zombies: &mut dyn Iterator<Item = Zombie>) -> usize {
    begin(out, id::ZOMBIE_SIMULATION_UNRELIABLE);
    let at = out.len();
    out.put_i16be(0);
    let mut n = 0usize;
    for z in zombies {
        put_idle_zombie(out, &z);
        n += 1;
    }
    out[at..at + 2].copy_from_slice(&(n as i16).to_be_bytes());
    n
}

/// `ChatType.value` of the two chats a player talks in (`zombie.network.chat.ChatType`: general
/// 0, whisper 1, say 2, shout 3, faction 4, safehouse 5, radio 6, admin 7, server 8).
pub const CHAT_GENERAL: i32 = 0;
pub const CHAT_SAY: i32 = 2;

/// The name a `ChatType.value` goes by in the logs (`say`, `general`, ... ; `type<n>` otherwise).
pub fn chat_type_name(value: i32) -> String {
    match value {
        0 => "general".into(),
        1 => "whisper".into(),
        2 => "say".into(),
        3 => "shout".into(),
        4 => "faction".into(),
        5 => "safehouse".into(),
        6 => "radio".into(),
        7 => "admin".into(),
        8 => "server".into(),
        v => format!("type{v}"),
    }
}

/// ChatMessageFromPlayer (272), as the real client's `ChatBase.sendToServer`: `packMessage`,
/// i32 chat id (from the server's PlayerJoinChat), UTF author (the account's username: the
/// server drops a message whose author is not a player of the sending connection), UTF text;
/// `GeneralChat.packMessage` adds bool from-Discord (false). The packet goes Reliable
/// (`PacketTypes`: ChatMessageFromPlayer, priority 1, reliability 2).
pub fn chat_message(out: &mut Vec<u8>, chat_id: i32, author: &str, text: &str, general: bool) {
    begin(out, id::CHAT_MESSAGE_FROM_PLAYER);
    out.put_i32be(chat_id);
    put_utf(out, author);
    put_utf(out, text);
    if general {
        out.put_bool8(false);
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn sync_radio_data_with_radios_adds_one_entry_each_after_the_players_own() {
        let mut plain = Vec::new();
        super::sync_radio_data(&mut plain, 100, 10720.7, 10631.2);
        let mut none = Vec::new();
        super::sync_radio_data_with(&mut none, 100, &[], 10720.7, 10631.2);
        assert_eq!(plain, none, "no radios: the same bytes as before");
        let mut b = Vec::new();
        super::sync_radio_data_with(&mut b, 100, &[(1000, 5000), (2000, 7)], 10720.7, 10631.2);
        let mut want = vec![0x86, 0x01, 0x29, 0];
        for v in [12i32, 0, 100, 10720, 10631, 1000, 5000, 10720, 10631, 2000, 7, 10720, 10631] {
            want.extend_from_slice(&v.to_be_bytes());
        }
        assert_eq!(b, want);
    }

    use super::*;

    /// The real 42.22.2 client's own States, from the sitting's capture (relay client 2, online
    /// id 8 at 10721.5, 10630.5): a walk's start (PlayerMovementState, stage 0) and the
    /// IdleState after it. `state` writes them byte for byte; `recv::state` reads them back.
    #[test]
    fn walk_states_are_the_real_clients_bytes() {
        let hex = |h: &str| (0..h.len()).step_by(2).map(|i| u8::from_str_radix(&h[i..i + 2], 16).unwrap()).collect::<Vec<u8>>();
        let movement = hex("4627860046261a0000000000000801002b7a6f6d6269652e61692e7374617465732e706c617965722e506c617965724d6f76656d656e7453746174650000000002010006737072696e74050001000372756e05000000000000000000");
        let idle = hex("4627860046261a0000000000000801001a7a6f6d6269652e61692e7374617465732e49646c65537461746500000000000000000000000000");
        let mut out = Vec::new();
        state(&mut out, 10721.5, 10630.5, 0.0, 8, MOVEMENT_STATE, &[("sprint", false), ("run", false)], STAGE_ENTER);
        assert_eq!(&out[..3], &[0x86, 0x00, 0x57], "PZ type 87");
        assert_eq!(&out[3..], &movement[..], "the walk's start, byte for byte");
        state(&mut out, 10721.5, 10630.5, 0.0, 8, IDLE_STATE, &[], STAGE_ENTER);
        assert_eq!(&out[3..], &idle[..], "the IdleState, byte for byte");
        let (who, class, params, stage) = crate::pz::recv::state(&movement).unwrap();
        assert_eq!((who, class, params, stage), (8, MOVEMENT_STATE, vec![("sprint", false), ("run", false)], 0));
        let mut long = idle.clone();
        long.push(0);
        assert!(crate::pz::recv::state(&long).is_err(), "a trailing byte is refused");
    }

    /// The sitting's NetTimedAction bodies (tests/fixtures/sitting-actions-c2s.hex: capture
    /// time, body): 1 ISEquipWeaponAction of the bat, 2 ISUnequipAction of the bat, 3 of the
    /// belt, 4 ISWearClothing, 5 ISSitOnGround. The real client's online id was 8.
    fn sitting_actions() -> Vec<Vec<u8>> {
        include_str!("../../tests/fixtures/sitting-actions-c2s.hex")
            .lines()
            .map(|l| crate::wire::unhex(l.split_whitespace().nth(1).unwrap()).unwrap())
            .collect()
    }

    #[test]
    fn equip_and_unequip_actions_are_the_real_clients_bytes() {
        let a = sitting_actions();
        let (bat, belt) = (943_299_721, 47_547_101);
        let mut out = Vec::new();
        equip_weapon_action(&mut out, 1, 8, bat);
        assert_eq!(&out[..3], &[0x86, 0x00, 122], "PZ type 122");
        assert_eq!(hex(&out[3..]), hex(&a[0]), "ISEquipWeaponAction of the bat, byte for byte (126 bytes)");
        unequip_action(&mut out, 2, 8, bat);
        assert_eq!(hex(&out[3..]), hex(&a[1]), "ISUnequipAction of the bat");
        unequip_action(&mut out, 3, 8, belt);
        assert_eq!(hex(&out[3..]), hex(&a[2]), "ISUnequipAction of the belt");
        wear_clothing_action(&mut out, 4, 8, belt);
        assert_eq!(hex(&out[3..]), hex(&a[3]), "ISWearClothing of the belt (57 bytes)");
        // The mock's strict reader takes all three back, and refuses what it must.
        assert_eq!(recv::action_request(&a[0]).unwrap(), (1, EQUIP_WEAPON_ACTION, 8, bat));
        assert_eq!(recv::action_request(&a[2]).unwrap(), (3, UNEQUIP_ACTION, 8, belt));
        assert_eq!(recv::action_request(&a[3]).unwrap(), (4, "ISWearClothing", 8, belt));
        assert!(recv::action_request(&a[4]).is_err(), "ISSitOnGround has no item");
        let mut long = a[0].clone();
        long.push(0);
        assert!(recv::action_request(&long).is_err(), "a trailing byte");
        let mut other_container = a[0].clone();
        let at = other_container.windows(4).position(|w| w == bat.to_be_bytes()).unwrap() - 3;
        assert_eq!(other_container[at], 7);
        other_container[at] = 9; // Floor
        assert!(recv::action_request(&other_container).is_err(), "an item not in the player's inventory");
    }
    use crate::pz::recv;
    use crate::wire::{hex, Reader};

    #[test]
    fn login_layout() {
        let mut v = Vec::new();
        login(&mut v, "K1", "K1", "42.22.2");
        assert_eq!(
            hex(&v),
            "860001".to_string() + "00024b31" + "00024b31" + "000734322e32322e32" + "00000001"
        );
    }

    #[test]
    fn small_packets() {
        let mut v = Vec::new();
        login_queue_done(&mut v, 100);
        assert_eq!(hex(&v), "8600030000000000000064");
        load_player_profile(&mut v);
        assert_eq!(hex(&v), "86000400");
        player_connect(&mut v, 13, false);
        assert_eq!(hex(&v), "860006000d00");
        time_sync(&mut v, 5);
        assert_eq!(hex(&v), "860064" .to_string() + "0000000000000005" + "0000000000000000");
    }

    #[test]
    fn request_zip_list_interleaves_the_crc_with_each_request() {
        let mut v = Vec::new();
        request_zip_list(&mut v, &[(0, 1328, 1223), (1, 1329, 1223)]);
        assert_eq!(
            hex(&v),
            "860029".to_string()
                + "00000002"
                + "00000000" + "00000530" + "000004c7" + "0000000000000000"
                + "00000001" + "00000531" + "000004c7" + "0000000000000000"
        );
    }

    #[test]
    fn idle_zombie_round_trips_through_the_parser() {
        let z = Zombie { id: 9, x: 10.5, y: 20.25, z: 1, outfit: 77, health: 1000, walk_type: 3, bool_vars: 0x0102, dir: 1.5, skin: 2 };
        let mut v = Vec::new();
        let n = zombie_simulation(&mut v, &mut [z].into_iter());
        assert_eq!(n, 1);
        let mut r = Reader::new(&v[3..]);
        assert_eq!(r.i16be().unwrap(), 1);
        assert_eq!(recv::zombie(&mut r).unwrap(), z);
        assert!(r.is_empty());
    }
    #[test]
    fn a_chat_message_is_the_chats_id_author_and_text_and_general_adds_a_bool() {
        // The base layout against the real server's own ChatMessageToPlayer from the sitting
        // (`ChatBase.packMessage` both ways): the admin chat, id 4, "Server".
        let mut v = Vec::new();
        chat_message(&mut v, 4, "Server", "Safety: \"KnoxSitter\" restore true", false);
        assert_eq!(hex(&v[3..]), "00000004000653657276657200215361666574793a20224b6e6f785369747465722220726573746f72652074727565");
        assert_eq!(&v[..3], &[0x86, 0x01, 0x10]);
        chat_message(&mut v, 0, "K1", "K1 7", true);
        assert_eq!(hex(&v), "860110".to_string() + "00000000" + "00024b31" + "00044b312037" + "00");
        let (id, author, text) = recv::chat_message(&v[3..]).unwrap();
        assert_eq!((id, author, text), (0, "K1", "K1 7"));
        assert_eq!(chat_type_name(CHAT_SAY), "say");
        assert_eq!(chat_type_name(CHAT_GENERAL), "general");
        assert_eq!(chat_type_name(42), "type42");
    }
}
