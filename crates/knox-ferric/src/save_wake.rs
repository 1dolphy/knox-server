//! knox-frontdoor's crossing ask (board decision 9; `KNOX_FERRIC_SAVE_WAKE=1`, set only by
//! `layers.sh cross`; off by default, and then nothing is registered).
//!
//! 42.22.2's `ServerPlayersVehicles$SPVThread.runInner()` runs `ServerPlayerDB.process()` (save
//! every queued character), `VehiclesDB2.updateWorldStreamer()`, then `Thread.sleep(500L)`. A
//! departing player's character is queued by `ServerPlayerDB.serverUpdateNetworkCharacter`
//! (`charactersToSave.add`, two overloads) and waits 0 to 500 ms for the next pass; the front
//! door's crossing waits for that save (80, 312 and 452 ms in three runs).
//!
//! Three redirects into `java/knox/ferric/SaveWake.java`: both `add`s go to `SaveWake.add` (the
//! stock add, then a pending mark and a wake), the `sleep` to `SaveWake.sleep` (a wait of the same
//! length that ends early when a save is pending). The saves themselves are unchanged.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::jni::{Env, JValue};

pub const FLAG: &str = "KNOX_FERRIC_SAVE_WAKE";
pub const TARGET: &str = "knox/ferric/SaveWake";
pub const OUT_LEN: usize = 7;
const NAMES: [&str; OUT_LEN] = ["java_on", "adds", "waits", "woken", "timed_out", "stock_sleeps", "reserved"];

/// (method, call, target (name, descriptor), the call is static, expected sites), 42.22.2 `javap -c`.
pub type Site = ((&'static str, &'static str, &'static str), (&'static str, &'static str, &'static str), (&'static str, &'static str), bool, u32);

const QUEUE_ADD: (&str, &str, &str) = ("java/util/concurrent/ConcurrentLinkedQueue", "add", "(Ljava/lang/Object;)Z");
const TO_ADD: (&str, &str) = ("add", "(Ljava/util/concurrent/ConcurrentLinkedQueue;Ljava/lang/Object;)Z");

pub const SITES: [Site; 3] = [
    (("zombie/network/ServerPlayersVehicles$SPVThread", "runInner", "()V"), ("java/lang/Thread", "sleep", "(J)V"), ("sleep", "(J)V"), true, 1),
    (
        ("zombie/savefile/ServerPlayerDB", "serverUpdateNetworkCharacter", "(Ljava/nio/ByteBuffer;Lzombie/core/raknet/UdpConnection;)V"),
        QUEUE_ADD,
        TO_ADD,
        false,
        1,
    ),
    (
        ("zombie/savefile/ServerPlayerDB", "serverUpdateNetworkCharacter", "(Lzombie/characters/IsoPlayer;ILzombie/core/raknet/UdpConnection;)V"),
        QUEUE_ADD,
        TO_ADD,
        false,
        1,
    ),
];

pub static ON: AtomicBool = AtomicBool::new(false);
/// All three redirects registered.
pub static INSTALLED: AtomicBool = AtomicBool::new(false);
pub static INIT_FAILED_AT: Mutex<&'static str> = Mutex::new("");
static STATS: Mutex<Option<[i32; OUT_LEN]>> = Mutex::new(None);

/// The Java class's rule for its switch: exactly "1".
pub fn asked(value: Option<&str>) -> bool {
    value == Some("1")
}

/// The target descriptor a site must have: the call's own for a static call, else the receiver
/// first (ferric's rule, `ferric-classfile` `redirect_descriptors`).
pub fn fits(site: &Site) -> bool {
    let (_, call, to, is_static, _) = site;
    if *is_static { to.1 == call.2 } else { crate::entity_hook::redirect_descriptor_fits(call.0, call.2, to.1) }
}

/// Reads `SaveWake`'s counters for the results.
///
/// # Safety
/// `env` must be the calling thread's `JNIEnv`, with no exception pending.
pub unsafe fn read_stats(env: Env) {
    if !ON.load(Ordering::Relaxed) {
        return;
    }
    unsafe {
        let class = env.load_class(c"knox.ferric.SaveWake");
        if class.is_null() {
            *INIT_FAILED_AT.lock().unwrap_or_else(|e| e.into_inner()) = "load SaveWake";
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

pub fn snapshot() -> Option<[i32; OUT_LEN]> {
    *STATS.lock().unwrap_or_else(|e| e.into_inner())
}

pub fn report() -> String {
    let mut s = format!(
        "save_wake_enabled={}\nsave_wake_installed={}\n",
        ON.load(Ordering::Relaxed) as u8,
        INSTALLED.load(Ordering::Relaxed) as u8
    );
    if let Some(v) = *STATS.lock().unwrap_or_else(|e| e.into_inner()) {
        for (name, x) in NAMES.iter().zip(v) {
            s += &format!("save_wake_{name}={x}\n");
        }
    }
    let failed = *INIT_FAILED_AT.lock().unwrap_or_else(|e| e.into_inner());
    if !failed.is_empty() {
        s += &format!("save_wake_init_failed_at={}\n", failed.replace(' ', "_"));
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sites_fit_and_match_the_java_side() {
        let java = include_str!("../java/knox/ferric/SaveWake.java");
        for site in &SITES {
            assert!(fits(site), "{} -> {}", site.1.1, site.2.0);
            assert_eq!(site.4, 1);
        }
        // A static call keeps its descriptor; a wrong one is refused (the control).
        let mut bad = SITES[0];
        bad.2 = ("sleep", "(Ljava/lang/Thread;J)V");
        assert!(!fits(&bad));
        let mut bad = SITES[1];
        bad.2 = ("add", "(Ljava/lang/Object;)Z");
        assert!(!fits(&bad));
        assert!(java.contains("public static boolean add(ConcurrentLinkedQueue q, Object o)"));
        assert!(java.contains("public static void sleep(long ms) throws InterruptedException"));
        assert!(java.contains(&format!("OUT_LEN = {OUT_LEN};")));
        assert!(java.contains(&format!("\"1\".equals(System.getenv(\"{FLAG}\"))")));
        assert!(TARGET.starts_with("knox/ferric/"));
        assert!(asked(Some("1")) && !asked(Some("true")) && !asked(None));
    }
}
