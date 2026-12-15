//! Two scans that grow with players times something else, made exact and short (part 4 series 11,
//! the JFR at 500 players). Each is one ferric redirect to a Java class in knox-ferric's jar.
//!
//! - Wall 0i (`KNOX_FERRIC_ZOMBIE_LIST_INDEX=1`, `java/knox/ferric/ListIndex.java`): every zombie
//!   update a client sends ran `IsoCell.getZombieList().contains(zombie)` in
//!   `NetworkZombiePacker.parseZombie`, a scan of every loaded zombie. That was 3.2% of the main
//!   thread at 500 players. `ListIndex` answers from a remembered position that it checks against
//!   the list, searching only when that position is out of date.
//! - Wall 0j (`KNOX_FERRIC_SOUND_FILTER=1`, `java/knox/ferric/SoundRelevance.java`): for every
//!   connection, every
//!   tick, `vehicleNetworkSound.server.Manager` walked every vehicle and asked
//!   `Connection.isRelevant`, which is false for any vehicle making no sound. That was 3.8% of the
//!   main thread at 500. `SoundRelevance` lists the sounding vehicles once per pass, in stock
//!   order.
//! - Wall 0k (`KNOX_FERRIC_NEAR_VEHICLE=1`, `java/knox/ferric/NearVehicle.java`): each player's
//!   `checkIsNearVehicle` (twice per update) walked every vehicle, 1.9% of the main thread at 500.
//!   `NearVehicle` asks only the vehicles in grid cells near the player (exact while no vehicle
//!   moves more than `KNOX_FERRIC_NEAR_VEHICLE_SLACK` tiles, default 8, within a tick; verify mode
//!   `KNOX_FERRIC_NEAR_VEHICLE_VERIFY=1`).
//!
//! - Wall 0l (`KNOX_FERRIC_NET_ZOMBIE_INDEX=1`, `java/knox/ferric/NetZombieIndex.java`):
//!   `NetworkZombieList.getNetworkZombie(connection)` walked a `LinkedList` of every connection's
//!   entry, once per connection per tick in `getZombieData` and `getZombieAuth` (1.7% of the main
//!   thread at 500). The list only grows and an entry's connection is final, so `NetZombieIndex`
//!   remembers each connection's entry by identity after the first stock answer
//!   (`KNOX_FERRIC_NET_ZOMBIE_VERIFY=1` asks the stock method too and compares). Four sites, one
//!   target; the counters are reported once, under the first.
//!
//! - Wall 0m (`KNOX_FERRIC_LOS_INDEX=1`, `java/knox/ferric/LosIndex.java`): `ServerLOS.isCouldSee`
//!   began with the private `findData`, a walk of every player's LOS record, for every object a
//!   player's `updateLOS` looks at (1.8% of the main thread at 500). `LosIndex` checks a remembered
//!   position against the list (each player has at most one record) and transcribes the rest of
//!   `isCouldSee` (`KNOX_FERRIC_LOS_INDEX_VERIFY=1` asks the stock method too). Four callers.
//!
//! Each Java class reads its own switch, with the same rule as here (exactly "1"); the redirects
//! are installed when either is asked, and `KNOX_FERRIC_SCAN_REDIRECT=1` installs both with the
//! stock path (the counting without the fixes). Verify modes: `KNOX_FERRIC_ZOMBIE_LIST_VERIFY=1`,
//! `KNOX_FERRIC_SOUND_VERIFY=1` (each answer also computed the stock way and compared).

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::jni::{Env, JValue};

pub static INSTALLED: AtomicBool = AtomicBool::new(false);
pub static INIT_FAILED_AT: Mutex<&'static str> = Mutex::new("");

/// A redirect: in `method`, the `call` sites (`expect` of them, 42.22.2 `javap -c`) go to the
/// static `to` (owner, name, descriptor).
pub struct Site {
    pub key: &'static str,
    pub method: (&'static str, &'static str, &'static str),
    pub call: (&'static str, &'static str, &'static str),
    pub to: (&'static str, &'static str, &'static str),
    pub expect: u32,
    /// The Java class's `stats` length and counter names (results keys `<key>_<name>`).
    pub names: &'static [&'static str],
    /// Argument types the target declares wider than the call's (a package-private game type
    /// taken as `Object`): (call's type, target's type).
    pub widen: &'static [(&'static str, &'static str)],
}

/// The target takes the call's receiver first, then the call's arguments (with `widen` applied),
/// and returns the same type.
pub fn fits(site: &Site) -> bool {
    let mut call = site.call.2.to_string();
    for (from, to) in site.widen {
        call = call.replace(from, to);
    }
    crate::entity_hook::redirect_descriptor_fits(site.call.0, &call, site.to.2)
}

const LIST_NAMES: &[&str] = &[
    "java_on",
    "verify",
    "calls",
    "stock_path",
    "at_remembered",
    "after_moving",
    "moving_steps",
    "from_start",
    "not_in_list",
    "forgets",
    "verify_checked",
    "verify_differed",
];
const NEAR_NAMES: &[&str] = &["java_on", "verify", "calls", "stock_path", "grid_builds", "vehicles_asked", "near", "verify_checked", "verify_differed"];
const NETZ_NAMES: &[&str] = &["java_on", "verify", "calls", "stock_path", "hits", "misses", "verify_checked", "verify_differed"];
const NETZ_CALL: (&str, &str, &str) =
    ("zombie/popman/NetworkZombieList", "getNetworkZombie", "(Lzombie/network/IConnection;)Lzombie/popman/NetworkZombieList$NetworkZombie;");
const NETZ_TO: (&str, &str, &str) = (
    "knox/ferric/NetZombieIndex",
    "get",
    "(Lzombie/popman/NetworkZombieList;Lzombie/network/IConnection;)Lzombie/popman/NetworkZombieList$NetworkZombie;",
);
const LOSI_NAMES: &[&str] = &[
    "java_on",
    "verify",
    "calls",
    "stock_path",
    "other_thread",
    "at_remembered",
    "walked",
    "absent",
    "forgets",
    "verify_checked",
    "verify_differed",
    "lookup_failed",
];
const LOSI_CALL: (&str, &str, &str) =
    ("zombie/network/ServerLOS", "isCouldSee", "(Lzombie/characters/IsoPlayer;Lzombie/iso/IsoGridSquare;)Z");
const LOSI_TO: (&str, &str, &str) =
    ("knox/ferric/LosIndex", "isCouldSee", "(Lzombie/network/ServerLOS;Lzombie/characters/IsoPlayer;Lzombie/iso/IsoGridSquare;)Z");
const SOUND_NAMES: &[&str] = &[
    "java_on",
    "verify",
    "calls",
    "stock_path",
    "passes",
    "passes_by_second_serve",
    "vehicles_walked",
    "sounding_max",
    "verify_checked",
    "verify_differed",
];

pub const SITES: [Site; 11] = [
    Site {
        key: "zombie_list_index",
        method: ("zombie/popman/NetworkZombiePacker", "parseZombie", "(Lzombie/core/network/ByteBufferReader;Lzombie/network/IConnection;)V"),
        call: ("java/util/ArrayList", "contains", "(Ljava/lang/Object;)Z"),
        to: ("knox/ferric/ListIndex", "contains", "(Ljava/util/ArrayList;Ljava/lang/Object;)Z"),
        expect: 1,
        names: LIST_NAMES,
        widen: &[],
    },
    Site {
        key: "sound_filter",
        method: ("zombie/vehicleNetworkSound/server/Manager", "updateConnection", "(Lzombie/core/raknet/UdpConnection;)V"),
        call: (
            "zombie/vehicleNetworkSound/server/Manager",
            "getVehiclesRelevantToConnection",
            "(Lzombie/vehicleNetworkSound/server/Connection;Ljava/util/Set;)V",
        ),
        // ferric needs the exact descriptor (it refused an `Object` parameter, series 13), so
        // `SoundRelevance` is compiled against a stand-in for the package-private `Connection`
        // (`java/stubs/`, never in the jar).
        to: (
            "knox/ferric/SoundRelevance",
            "relevant",
            "(Lzombie/vehicleNetworkSound/server/Manager;Lzombie/vehicleNetworkSound/server/Connection;Ljava/util/Set;)V",
        ),
        expect: 1,
        names: SOUND_NAMES,
        widen: &[],
    },
    Site {
        key: "near_vehicle",
        method: ("zombie/characters/IsoPlayer", "updateInternal2", "()Z"),
        call: ("zombie/characters/IsoPlayer", "checkIsNearVehicle", "()Z"),
        to: ("knox/ferric/NearVehicle", "check", "(Lzombie/characters/IsoPlayer;)Z"),
        expect: 2,
        names: NEAR_NAMES,
        widen: &[],
    },
    Site {
        key: "net_zombie_index",
        method: (
            "zombie/popman/NetworkZombiePacker",
            "getZombieData",
            "(Lzombie/core/raknet/UdpConnection;Lzombie/network/packets/character/ZombieSynchronizationPacket;)I",
        ),
        call: NETZ_CALL,
        to: NETZ_TO,
        expect: 1,
        names: NETZ_NAMES,
        widen: &[],
    },
    Site {
        key: "net_zombie_index_auth",
        method: (
            "zombie/popman/NetworkZombieManager",
            "getZombieAuth",
            "(Lzombie/core/raknet/UdpConnection;Lzombie/network/packets/character/ZombieListPacket;)I",
        ),
        call: NETZ_CALL,
        to: NETZ_TO,
        expect: 1,
        names: &[],
        widen: &[],
    },
    Site {
        key: "net_zombie_index_post",
        method: ("zombie/popman/NetworkZombiePacker", "postupdate", "()V"),
        call: NETZ_CALL,
        to: NETZ_TO,
        expect: 1,
        names: &[],
        widen: &[],
    },
    Site {
        key: "net_zombie_index_request",
        method: ("zombie/network/packets/character/ZombieRequestPacket", "parse", "(Lzombie/core/network/ByteBufferReader;Lzombie/network/IConnection;)V"),
        call: NETZ_CALL,
        to: NETZ_TO,
        expect: 1,
        names: &[],
        widen: &[],
    },
    Site {
        key: "los_index",
        method: ("zombie/characters/IsoPlayer", "updateLOS", "()V"),
        call: LOSI_CALL,
        to: LOSI_TO,
        expect: 1,
        names: LOSI_NAMES,
        widen: &[],
    },
    Site {
        key: "los_index_seen",
        method: ("zombie/characters/IsoGameCharacter", "TestIfSeen", "(ILzombie/characters/IsoPlayer;)Z"),
        call: LOSI_CALL,
        to: LOSI_TO,
        expect: 1,
        names: &[],
        widen: &[],
    },
    Site {
        key: "los_index_target",
        method: ("zombie/characters/IsoZombie", "isTargetVisible", "()Z"),
        call: LOSI_CALL,
        to: LOSI_TO,
        expect: 1,
        names: &[],
        widen: &[],
    },
    Site {
        key: "los_index_body",
        method: ("zombie/iso/objects/IsoDeadBody", "isPlayerNearby", "()Z"),
        call: LOSI_CALL,
        to: LOSI_TO,
        expect: 1,
        names: &[],
        widen: &[],
    },
];

static STATS: Mutex<Vec<Option<Vec<i32>>>> = Mutex::new(Vec::new());

/// The Java classes' rule for their switches.
pub fn asked(value: Option<&str>) -> bool {
    value == Some("1")
}

pub fn configure(list: bool, sound: bool, near: bool, netz: bool, losi: bool, redirect: bool) {
    INSTALLED.store(list || sound || near || netz || losi || redirect, Ordering::Relaxed);
}

fn class_name(owner: &str) -> std::ffi::CString {
    std::ffi::CString::new(owner.replace('/', ".")).unwrap_or_default()
}

/// Reads both classes' counters for the results.
///
/// # Safety
/// `env` must be the calling thread's `JNIEnv`, with no exception pending.
pub unsafe fn read_stats(env: Env) {
    if !INSTALLED.load(Ordering::Relaxed) {
        return;
    }
    let mut all = Vec::new();
    for site in &SITES {
        let mut got = None;
        if site.names.is_empty() {
            all.push(None); // another site of the same class reports its counters
            continue;
        }
        unsafe {
            let class = env.load_class(&class_name(site.to.0));
            if class.is_null() {
                *INIT_FAILED_AT.lock().unwrap_or_else(|e| e.into_inner()) = "load a scan-fix class";
                all.push(None);
                continue;
            }
            let m = env.get_static_method_id(class, c"stats", c"([I)V");
            if !env.take_exception() && !m.is_null() {
                let n = site.names.len();
                let arr = env.new_int_array(n as i32);
                if !arr.is_null() && !env.take_exception() {
                    env.call_static_void(class, m, &[JValue { l: arr }]);
                    if !env.take_exception() {
                        let mut out = vec![0i32; n];
                        env.get_int_array_region(arr, 0, &mut out);
                        if !env.take_exception() {
                            got = Some(out);
                        }
                    }
                    env.delete_local_ref(arr);
                }
            }
            env.take_exception();
            env.delete_global_ref(class);
        }
        all.push(got);
    }
    *STATS.lock().unwrap_or_else(|e| e.into_inner()) = all;
}

/// Returns `(site_key, names, values)` for every scan fix that has been sampled.
pub fn snapshot() -> Vec<(&'static str, &'static [&'static str], Vec<i32>)> {
    let guard = STATS.lock().unwrap_or_else(|e| e.into_inner());
    let mut out = Vec::new();
    for (site, vals) in SITES.iter().zip(guard.iter()) {
        if let Some(v) = vals {
            out.push((site.key, site.names, v.clone()));
        }
    }
    out
}

pub fn report() -> String {
    let mut s = format!("scan_fixes_installed={}\n", INSTALLED.load(Ordering::Relaxed) as u8);
    let stats = STATS.lock().unwrap_or_else(|e| e.into_inner());
    for (site, v) in SITES.iter().zip(stats.iter()) {
        if let Some(v) = v {
            for (name, x) in site.names.iter().zip(v) {
                s += &format!("{}_{name}={x}\n", site.key);
            }
        }
    }
    let failed = *INIT_FAILED_AT.lock().unwrap_or_else(|e| e.into_inner());
    if !failed.is_empty() {
        s += &format!("scan_fixes_init_failed_at={}\n", failed.replace(' ', "_"));
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entity_hook::redirect_descriptor_fits;

    /// Each target takes the call's receiver first, and matches its Java class's signature,
    /// counter count and switch rule.
    #[test]
    fn sites_match_the_java_side() {
        let netz = include_str!("../java/knox/ferric/NetZombieIndex.java");
        let losi = include_str!("../java/knox/ferric/LosIndex.java");
        let java = [
            include_str!("../java/knox/ferric/ListIndex.java"),
            include_str!("../java/knox/ferric/SoundRelevance.java"),
            include_str!("../java/knox/ferric/NearVehicle.java"),
            netz,
            netz,
            netz,
            netz,
            losi,
            losi,
            losi,
            losi,
        ];
        let losi_sig = "public static boolean isCouldSee(ServerLOS los, IsoPlayer p, IsoGridSquare sq)";
        let netz_sig = "public static NetworkZombieList.NetworkZombie get(NetworkZombieList l, IConnection c)";
        let sig = [
            "public static boolean contains(ArrayList<?> l, Object o)",
            "public static void relevant(Manager m, Connection conn, Set<BaseVehicle> out)",
            "public static boolean check(IsoPlayer p)",
            netz_sig,
            netz_sig,
            netz_sig,
            netz_sig,
            losi_sig,
            losi_sig,
            losi_sig,
            losi_sig,
        ];
        let netz_env = "KNOX_FERRIC_NET_ZOMBIE_INDEX";
        let losi_env = "KNOX_FERRIC_LOS_INDEX";
        let env = [
            "KNOX_FERRIC_ZOMBIE_LIST_INDEX",
            "KNOX_FERRIC_SOUND_FILTER",
            "KNOX_FERRIC_NEAR_VEHICLE",
            netz_env,
            netz_env,
            netz_env,
            netz_env,
            losi_env,
            losi_env,
            losi_env,
            losi_env,
        ];
        for (i, site) in SITES.iter().enumerate() {
            assert!(fits(site), "{}", site.key);
            // Every target lives in Knox's own package: the game jar is signed, and a class in one
            // of its packages from another jar is refused.
            assert!(site.to.0.starts_with("knox/ferric/"), "{}", site.key);
            assert_eq!(site.expect, if site.key == "near_vehicle" { 2 } else { 1 });
            assert!(java[i].contains(sig[i]), "{}", site.key);
            // Counters are reported once per class: by the first site naming it.
            let first = SITES.iter().position(|s| s.to.0 == site.to.0) == Some(i);
            assert_eq!(site.names.is_empty(), !first, "{}", site.key);
            if first {
                assert!(java[i].contains(&format!("OUT_LEN = {};", site.names.len())), "{}", site.key);
            }
            assert!(java[i].contains(&format!("\"1\".equals(System.getenv(\"{}\"))", env[i])), "{}", site.key);
        }
        // The four 0l sites redirect the same call into the same target from four methods.
        let n: Vec<_> = SITES.iter().filter(|s| s.to == NETZ_TO).map(|s| (s.method.0, s.method.1)).collect();
        assert_eq!(n.len(), 4);
        assert!(n.contains(&("zombie/popman/NetworkZombiePacker", "getZombieData")));
        assert!(n.contains(&("zombie/popman/NetworkZombieManager", "getZombieAuth")));
        // 0m: every caller of ServerLOS.isCouldSee in 42.22.2 (javap over the jar), one each.
        let l: Vec<_> = SITES.iter().filter(|s| s.to == LOSI_TO).map(|s| s.method.1).collect();
        assert_eq!(l, ["updateLOS", "TestIfSeen", "isTargetVisible", "isPlayerNearby"]);
        // Controls: a target without the receiver does not fit, nor one taking the package-private
        // connection as `Object` (ferric refused that on the server, series 13).
        assert!(!redirect_descriptor_fits(SITES[0].call.0, SITES[0].call.2, "(Ljava/lang/Object;)Z"));
        assert!(!redirect_descriptor_fits(
            SITES[1].call.0,
            SITES[1].call.2,
            "(Lzombie/vehicleNetworkSound/server/Manager;Ljava/lang/Object;Ljava/util/Set;)V"
        ));
        for site in &SITES {
            assert!(site.widen.is_empty(), "ferric takes exact descriptors only: {}", site.key);
        }
        let stub = include_str!("../java/stubs/zombie/vehicleNetworkSound/server/Connection.java");
        assert!(stub.contains("public class Connection") && stub.contains("NEVER put in knox-ferric's jar"));
        assert!(asked(Some("1")) && !asked(Some("true")) && !asked(None));
    }
}
