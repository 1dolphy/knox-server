//! The two character packets: CreatePlayer (5), with the descriptor blocks the server loads
//! for world version 251, and PlayerUpdateReliable (13). Layouts: notes/client-packets.md
//! sections 7 and 10 (SurvivorDesc.save, WornItems.save, HumanVisual.save, PlayerPacket.write).

use super::{begin, id, put_utf};
use crate::wire::Put;

/// `BloodBodyPartType.MAX`: entries in HumanVisual's blood, dirt and holes arrays.
const BODY_PARTS: u8 = 18;

/// One worn item as WornItems.save writes it (notes/client-packets.md 7.4): body location, item
/// type, texture name, Color (4 x f32), i32 base texture, i32 texture choice, tint (4 x f32).
/// Colours as their f32 bits, so the bytes are the capture's exactly.
#[derive(Clone, Copy, Debug)]
pub struct Worn {
    pub location: &'static str,
    pub item: &'static str,
    pub texture: &'static str,
    pub color: [u32; 4],
    pub base_texture: i32,
    pub texture_choice: i32,
    pub tint: [u32; 4],
}

const WHITE: [u32; 4] = [0x3f80_0000; 4];

/// The outfit the real 42.22.2 client created its character in (the sitting's CreatePlayer,
/// 595 bytes; `--dressed`): belt, polo shirt, long socks, shoes, denim trousers. The server
/// gives each an item id in its reply, first in the inventory list (`recv::player_items`).
pub const SITTING_OUTFIT: [Worn; 5] = [
    Worn { location: "base:belt", item: "Belt2", texture: "Item_Belt", color: WHITE, base_texture: 0, texture_choice: -1, tint: WHITE },
    Worn {
        location: "base:tshirt",
        item: "Tshirt_PoloTINT",
        texture: "Item_TshirtGeneric",
        color: [0x3f03_8384, 0x3ef8_f8f9, 0x3f03_8384, 0x3f80_0000],
        base_texture: 0,
        texture_choice: -1,
        tint: [0x3f03_8384, 0x3ef8_f8f9, 0x3f03_8384, 0x3f80_0000],
    },
    Worn {
        location: "base:socks",
        item: "Socks_Long",
        texture: "Item_SocksWhite",
        color: [0x3f5a_dadb, 0x3f5e_dedf, 0x3f5a_dadb, 0x3f80_0000],
        base_texture: 0,
        texture_choice: -1,
        tint: [0x3f5a_dadb, 0x3f5e_dedf, 0x3f5a_dadb, 0x3f80_0000],
    },
    Worn { location: "base:shoes", item: "Shoes_Random", texture: "Item_Shoes", color: WHITE, base_texture: 0, texture_choice: -1, tint: WHITE },
    Worn {
        location: "base:pants",
        item: "Trousers_Denim",
        texture: "Item_TrousersDenimBlack",
        color: WHITE,
        base_texture: -1,
        texture_choice: 1,
        tint: WHITE,
    },
];

/// WornItems.save: i16 count, then each item.
pub fn put_worn(out: &mut Vec<u8>, worn: &[Worn]) {
    out.put_i16be(worn.len() as i16);
    for w in worn {
        put_utf(out, w.location);
        put_utf(out, w.item);
        put_utf(out, w.texture);
        for c in w.color {
            out.put_u32be(c);
        }
        out.put_i32be(w.base_texture);
        out.put_i32be(w.texture_choice);
        for c in w.tint {
            out.put_u32be(c);
        }
    }
}

/// CreatePlayer for an unemployed, trait-less "<name> Fake", like the game's load tester:
/// female for odd client numbers, male for even; wearing `worn` (none, as the load tester, or
/// `SITTING_OUTFIT`).
pub fn create_player_named(out: &mut Vec<u8>, descriptor_id: i32, forename: &str, female: bool, worn: &[Worn]) {
    begin(out, id::CREATE_PLAYER);
    out.put_u8(0); // player index
    put_utf(out, ""); // spawn region: let the server choose
    // SurvivorDesc
    out.put_i32be(descriptor_id);
    put_utf(out, forename);
    put_utf(out, "Fake");
    put_utf(out, if female { "Kate" } else { "Male" });
    out.put_i32be(female as i32);
    put_utf(out, "base:unemployed");
    out.put_i32be(0); // no extras
    out.put_i32be(0); // no XP boosts
    put_utf(out, if female { "VoiceFemale" } else { "VoiceMale" });
    out.put_f32be(0.0); // voice pitch
    out.put_i32be(0); // voice type
    put_worn(out, worn);
    // HumanVisual: no colours or models, no body hair, texture 0, rot stage 0.
    out.put_u8(0);
    out.put_u8(0);
    out.put_u8(0);
    out.put_u8(0);
    for _ in 0..3 {
        out.put_u8(BODY_PARTS); // blood, dirt, holes
        out.put_bytes(&[0u8; BODY_PARTS as usize]);
    }
    out.put_u8(0); // body visuals
    put_utf(out, ""); // non-attached hair
    out.put_u8(0); // natural colour flags
    // Traits
    out.put_i16be(0);
}

pub fn create_player(out: &mut Vec<u8>, index: u32, username: &str, worn: &[Worn]) {
    create_player_named(out, index as i32, username, index % 2 == 1, worn);
}

/// `NetworkPlayerVariables$Flags` bits.
pub const FLAG_RUNNING: i16 = 0x0008;
pub const FLAG_SPRINTING: i16 = 0x0010;
pub const FLAG_DEFERRED_MOVEMENT: i16 = 0x0100;

/// PlayerUpdateReliable body for the player's local index 0: a type-1 prediction (moving)
/// or type 0 (standing), the walk/run/sprint flags, no variables, not disconnected, no
/// vehicle (-1).
pub fn player_update(out: &mut Vec<u8>, p: &Pose, predict_ms: u64) {
    begin(out, id::PLAYER_UPDATE_RELIABLE);
    out.put_i16be(0);
    out.put_u8(p.moving as u8);
    out.put_f32be(p.x);
    out.put_f32be(p.y);
    out.put_f32be(p.z.floor());
    let dir = wrap_pi(p.dir);
    out.put_f32be(dir);
    if p.moving {
        out.put_f32be(dir);
        out.put_f32be(p.speed);
        let d = (p.speed * predict_ms as f32 * 0.001 * 1.2 * 8.0).min(127.0);
        out.put_i8(d as i32 as i8);
    } else {
        out.put_f32be(0.0);
        out.put_f32be(0.0);
        out.put_i8(0);
    }
    let flags = if !p.moving {
        0
    } else if p.speed > 13.0 / 3.6 {
        FLAG_DEFERRED_MOVEMENT | FLAG_SPRINTING
    } else if p.speed > 7.0 / 3.6 {
        FLAG_DEFERRED_MOVEMENT | FLAG_RUNNING
    } else {
        FLAG_DEFERRED_MOVEMENT
    };
    out.put_i16be(flags);
    out.put_u8(0); // variables
    out.put_bool8(false); // disconnected
    out.put_i16be(-1); // hit vehicle: none
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Pose {
    pub x: f32,
    pub y: f32,
    pub z: f32,
    /// atan2(y, x) of the facing vector, radians.
    pub dir: f32,
    pub moving: bool,
    /// Tiles per second.
    pub speed: f32,
}

/// Into [-pi, pi], as `Vector2.getDirection` reports angles.
pub fn wrap_pi(a: f32) -> f32 {
    let tau = std::f32::consts::TAU;
    let mut a = a % tau;
    if a > std::f32::consts::PI {
        a -= tau;
    } else if a < -std::f32::consts::PI {
        a += tau;
    }
    a
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::{hex, Reader};

    #[test]
    fn create_player_sizes_match_the_notes() {
        let mut v = Vec::new();
        create_player_named(&mut v, 0, "Client1", true, &[]);
        assert_eq!(v.len(), 150, "female Client1: 150 bytes with the 3-byte frame");
        create_player_named(&mut v, 0, "Client1", false, &[]);
        assert_eq!(v.len(), 148, "male is two bytes shorter");
    }

    #[test]
    fn the_sitting_outfit_is_the_real_clients_worn_items_byte_for_byte() {
        // tests/fixtures/sitting-create-player-c2s.hex: the real client's CreatePlayer body (595
        // bytes). Its WornItems block starts after "VoiceMale", the f32 pitch and the i32 voice type.
        let real = crate::wire::unhex(include_str!("../../tests/fixtures/sitting-create-player-c2s.hex").trim()).unwrap();
        assert_eq!(real.len(), 595);
        let at = real.windows(9).position(|w| w == b"VoiceMale").unwrap() + 9 + 8;
        let mut v = Vec::new();
        put_worn(&mut v, &SITTING_OUTFIT);
        assert_eq!(hex(&real[at..at + v.len()]), hex(&v), "5 worn items, as the real client sent them");
        // The whole dressed CreatePlayer is the plain one with that block in place of an empty one.
        let (mut plain, mut dressed) = (Vec::new(), Vec::new());
        create_player_named(&mut plain, 3, "K3", false, &[]);
        create_player_named(&mut dressed, 3, "K3", false, &SITTING_OUTFIT);
        assert_eq!(dressed.len(), plain.len() - 2 + v.len());
        crate::pz::mock::parse_create_player(&dressed[3..]).unwrap();
    }

    #[test]
    fn create_player_layout() {
        let mut v = Vec::new();
        create_player_named(&mut v, 7, "K1", true, &[]);
        let mut r = Reader::new(&v);
        assert_eq!(hex(r.take(3).unwrap()), "860005");
        assert_eq!(r.u8().unwrap(), 0);
        assert_eq!(r.i16be().unwrap(), 0);
        assert_eq!(r.i32be().unwrap(), 7);
        assert_eq!(crate::pz::read_utf(&mut r).unwrap(), "K1");
        assert_eq!(crate::pz::read_utf(&mut r).unwrap(), "Fake");
        assert_eq!(crate::pz::read_utf(&mut r).unwrap(), "Kate");
        assert_eq!(r.i32be().unwrap(), 1);
        assert_eq!(crate::pz::read_utf(&mut r).unwrap(), "base:unemployed");
        assert_eq!((r.i32be().unwrap(), r.i32be().unwrap()), (0, 0));
        assert_eq!(crate::pz::read_utf(&mut r).unwrap(), "VoiceFemale");
        assert_eq!((r.f32be().unwrap(), r.i32be().unwrap()), (0.0, 0));
        assert_eq!(r.i16be().unwrap(), 0, "no worn items");
        assert_eq!(r.take(4).unwrap(), &[0, 0, 0, 0]);
        for _ in 0..3 {
            assert_eq!(r.u8().unwrap(), 18);
            assert!(r.take(18).unwrap().iter().all(|&b| b == 0));
        }
        assert_eq!(r.u8().unwrap(), 0);
        assert_eq!(r.i16be().unwrap(), 0);
        assert_eq!(r.u8().unwrap(), 0);
        assert_eq!(r.i16be().unwrap(), 0, "no traits");
        assert!(r.is_empty());
    }

    #[test]
    fn player_update_is_34_bytes_and_ordered_as_playerpacket() {
        let mut v = Vec::new();
        let p = Pose { x: 10630.5, y: 9790.25, z: 0.0, dir: 0.5, moving: true, speed: 7.0 / 3.6 };
        player_update(&mut v, &p, 1000);
        assert_eq!(v.len(), 3 + 34);
        let mut r = Reader::new(&v[3..]);
        assert_eq!(r.i16be().unwrap(), 0, "local player index");
        assert_eq!(r.u8().unwrap(), 1, "prediction type: moving");
        assert_eq!((r.f32be().unwrap(), r.f32be().unwrap(), r.f32be().unwrap()), (10630.5, 9790.25, 0.0));
        assert_eq!((r.f32be().unwrap(), r.f32be().unwrap()), (0.5, 0.5));
        assert!((r.f32be().unwrap() - 1.9444).abs() < 1e-3);
        assert_eq!(r.i8().unwrap(), 18, "1.944 tiles/s x 1 s x 1.2 x 8 = 18.7 -> 18");
        assert_eq!(r.i16be().unwrap(), 0x0100, "walking: deferred movement only");
        assert_eq!((r.u8().unwrap(), r.u8().unwrap()), (0, 0));
        assert_eq!(r.i16be().unwrap(), -1);
        assert!(r.is_empty());
        // Power anticheat: never the cheat (0x0400) or debug (0x0800) bits.
        for speed in [0.5, 3.0, 6.0] {
            player_update(&mut v, &Pose { speed, ..p }, 1000);
            let flags = i16::from_be_bytes([v[3 + 26], v[3 + 27]]);
            assert_eq!(flags & 0x0c00, 0);
        }
    }

    #[test]
    fn wrap_pi_range() {
        for a in [-10.0f32, -3.2, 0.0, 3.2, 7.0, 100.0] {
            let w = wrap_pi(a);
            assert!((-std::f32::consts::PI..=std::f32::consts::PI).contains(&w), "{a} -> {w}");
            assert!(((w - a) / std::f32::consts::TAU).fract().abs() < 1e-3 || ((w - a) / std::f32::consts::TAU).fract().abs() > 0.999);
        }
    }
}
