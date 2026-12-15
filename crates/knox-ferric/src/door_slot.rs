//! The front door names a player's slot (BORDER.md open 1, knox-frontdoor's ask;
//! `KNOX_FERRIC_DOOR_SLOT=1` with `KNOX_FERRIC_DOOR_SLOT_DIR`, set only by `layers.sh cross`; off
//! by default, and then nothing is registered).
//!
//! 42.22.2's `GameServer.receiveClientConnect(UdpConnection, LogonResult)` takes the lowest free
//! slot (`getFreeSlot()`, offset 10) and makes the online id `slot * 4`, so a player crossing to
//! another server gets a different id unless the logins came in the same order.
//!
//! Two redirects into `java/knox/ferric/DoorSlot.java`, both inside `receiveClientConnect`: the
//! `ConnectionManager.log(String, String, IConnection)` at offset 7 (it notes the connection, then
//! logs as stock does) and the `getFreeSlot()` (the slot the door wrote for that username when it
//! is valid and free; otherwise the stock lowest free slot).

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::jni::{Env, JValue};

pub const FLAG: &str = "KNOX_FERRIC_DOOR_SLOT";
pub const DIR: &str = "KNOX_FERRIC_DOOR_SLOT_DIR";
pub const TARGET: &str = "knox/ferric/DoorSlot";
pub const OUT_LEN: usize = 8;
const NAMES: [&str; OUT_LEN] = ["java_on", "asked", "named", "none", "taken", "bad", "no_connection", "stock_calls"];

/// (method, call, target (name, descriptor), the call is static, expected sites), 42.22.2 `javap -c -p`.
pub type Site = ((&'static str, &'static str, &'static str), (&'static str, &'static str, &'static str), (&'static str, &'static str), bool, u32);

const RECEIVE: (&str, &str, &str) =
    ("zombie/network/GameServer", "receiveClientConnect", "(Lzombie/core/raknet/UdpConnection;Lzombie/network/ServerWorldDatabase$LogonResult;)V");

pub const SITES: [Site; 2] = [
    (
        RECEIVE,
        ("zombie/network/ConnectionManager", "log", "(Ljava/lang/String;Ljava/lang/String;Lzombie/network/IConnection;)V"),
        ("log", "(Ljava/lang/String;Ljava/lang/String;Lzombie/network/IConnection;)V"),
        true,
        1,
    ),
    (RECEIVE, ("zombie/network/GameServer", "getFreeSlot", "()S"), ("freeSlot", "()S"), true, 1),
];

pub static ON: AtomicBool = AtomicBool::new(false);
/// Both redirects registered.
pub static INSTALLED: AtomicBool = AtomicBool::new(false);
pub static INIT_FAILED_AT: Mutex<&'static str> = Mutex::new("");
static STATS: Mutex<Option<[i32; OUT_LEN]>> = Mutex::new(None);

/// On only with the switch exactly "1" (the Java class's rule) and a folder to read.
pub fn asked(flag: Option<&str>, dir: Option<&str>) -> bool {
    flag == Some("1") && dir.is_some_and(|d| !d.is_empty())
}

/// A static call keeps its descriptor (ferric's rule, `ferric-classfile` `redirect_descriptors`).
pub fn fits(site: &Site) -> bool {
    let (_, call, to, is_static, _) = site;
    if *is_static { to.1 == call.2 } else { crate::entity_hook::redirect_descriptor_fits(call.0, call.2, to.1) }
}

/// Reads `DoorSlot`'s counters for the results.
///
/// # Safety
/// `env` must be the calling thread's `JNIEnv`, with no exception pending.
pub unsafe fn read_stats(env: Env) {
    if !ON.load(Ordering::Relaxed) {
        return;
    }
    unsafe {
        let class = env.load_class(c"knox.ferric.DoorSlot");
        if class.is_null() {
            *INIT_FAILED_AT.lock().unwrap_or_else(|e| e.into_inner()) = "load DoorSlot";
            return;
        }
        let m = env.get_static_method_id(class, c"stats", c"([I)V");
        if !env.take_exception() && !m.is_null() {
            let arr = env.new_int_array(OUT_LEN as i32);
            if !arr.is_null() && !env.take_exception() {
                env.call_static_void(class, m, &[JValue { l: arr }]);
                if !env.take_exception() {
                    let mut out = [0i32; OUT_LEN];
                    env.get_int_array_region(arr, 0, &mut out);
                    if !env.take_exception() {
                        *STATS.lock().unwrap_or_else(|e| e.into_inner()) = Some(out);
                    }
                }
                env.delete_local_ref(arr);
            }
        }
        env.take_exception();
        env.delete_global_ref(class);
    }
}

pub fn report() -> String {
    let mut s = format!(
        "door_slot_enabled={}\ndoor_slot_installed={}\n",
        ON.load(Ordering::Relaxed) as u8,
        INSTALLED.load(Ordering::Relaxed) as u8
    );
    if let Some(v) = *STATS.lock().unwrap_or_else(|e| e.into_inner()) {
        for (name, x) in NAMES.iter().zip(v) {
            s += &format!("door_slot_{name}={x}\n");
        }
    }
    let failed = *INIT_FAILED_AT.lock().unwrap_or_else(|e| e.into_inner());
    if !failed.is_empty() {
        s += &format!("door_slot_init_failed_at={}\n", failed.replace(' ', "_"));
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sites_fit_and_match_the_java_side() {
        let java = include_str!("../java/knox/ferric/DoorSlot.java");
        for site in &SITES {
            assert!(fits(site), "{} -> {}", site.1.1, site.2.0);
            assert_eq!(site.4, 1);
            assert_eq!(site.0, RECEIVE, "both redirects are inside receiveClientConnect only");
        }
        // Control: a target that does not keep the static call's descriptor is refused.
        let mut bad = SITES[1];
        bad.2 = ("freeSlot", "()I");
        assert!(!fits(&bad));
        let mut bad = SITES[0];
        bad.2 = ("log", "(Ljava/lang/String;Ljava/lang/String;Lzombie/core/raknet/UdpConnection;)V");
        assert!(!fits(&bad));
        assert!(java.contains("public static void log(String a, String b, IConnection c)"));
        assert!(java.contains("public static short freeSlot()"));
        assert!(java.contains(&format!("OUT_LEN = {OUT_LEN};")));
        assert!(java.contains(&format!("\"1\".equals(System.getenv(\"{FLAG}\"))")));
        assert!(java.contains(&format!("System.getenv(\"{DIR}\")")));
        assert!(TARGET.starts_with("knox/ferric/"));
    }

    #[test]
    fn on_needs_the_switch_and_a_folder() {
        assert!(asked(Some("1"), Some("/x")));
        assert!(!asked(Some("1"), None) && !asked(Some("1"), Some("")));
        assert!(!asked(Some("true"), Some("/x")) && !asked(None, Some("/x")));
    }

    /// The file name the door writes for `user`: lowercase hex of its UTF-8 bytes (`DoorSlot.fileName`).
    fn file_name(user: &str) -> String {
        user.bytes().map(|b| format!("{b:02x}")).collect()
    }

    #[test]
    fn file_names_are_the_java_sides() {
        // DoorSlotCheck pins the same pairs on the Java side.
        assert_eq!(file_name("ab"), "6162");
        assert_eq!(file_name("é"), "c3a9");
        assert_eq!(file_name("../x"), "2e2e2f78");
        assert!(!file_name("a/b").contains('/'));
    }
}
