//! An admission queue for joins (`KNOX_FERRIC_ADMISSION=1`, `KNOX_FERRIC_ADMISSION_SLOTS=K`), in
//! `java/knox/ferric/Admission.java`: at most K connections load at once, the rest wait in line
//! and are told their place.
//!
//! 1,000 load clients joining within about 150 s dropped 615 of them on a 42.22.2 server with
//! every Knox fix (rust-load-client, 2026-12-01): 221 stuck loading past the client's 120 s, 394
//! kicked by the game's speed anti-cheat when the stalled main thread caught up on their
//! movement. The stock `LoginQueue` admits everyone at once (`LoginQueueEnabled` off, the default)
//! or exactly one at a time (on). `Admission` keeps its rules with K slots.
//!
//! Six redirects: every call the game makes into `LoginQueue` goes to the method of the same
//! name and descriptor in `Admission`. With `KNOX_FERRIC_ADMISSION` not "1" (the redirects alone,
//! `KNOX_FERRIC_ADMISSION_REDIRECT=1`) each passes its call to `LoginQueue` unchanged.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::entity_hook::Site;
use crate::jni::{Env, JValue};

/// Redirects asked for (the queue, or its stock-path control).
pub static INSTALLED: AtomicBool = AtomicBool::new(false);
/// The queue itself asked for (`KNOX_FERRIC_ADMISSION=1`).
pub static ON: AtomicBool = AtomicBool::new(false);
pub static INIT_FAILED_AT: Mutex<&'static str> = Mutex::new("");
/// `Admission.OUT_LEN`.
pub const OUT_LEN: usize = 22;
static STATS: Mutex<Option<[i32; OUT_LEN]>> = Mutex::new(None);

/// `Admission.stats` order, as results keys (`admission_<name>`).
pub const NAMES: [&str; OUT_LEN] = [
    "java_on",
    "slots",
    "admitted",
    "admitted_at_once",
    "waited",
    "done",
    "timed_out",
    "left",
    "most_waiting",
    "most_loading",
    "place_packets",
    "waiting_at_read",
    "max_slots",
    "slots_at_read",
    "most_slots",
    "pacer_up",
    "pacer_down",
    "load_avg_ms",
    "down_slow_load",
    "down_timeout",
    "down_stall",
    "worst_period_ms",
];

pub const TARGET: &str = "knox/ferric/Admission";
const QUEUE: &str = "zombie/network/LoginQueue";

const fn site(method: (&'static str, &'static str, &'static str), name: &'static str, desc: &'static str) -> Site {
    Site { method, call: (QUEUE, name, desc), to: (name, desc), expect: 1 }
}

/// 42.22.2 (`javap -c`): every call into `LoginQueue` in the game, one each.
pub const SITES: [Site; 6] = [
    site(
        ("zombie/network/packets/connection/QueuePacket", "processServer", "(Lzombie/network/PacketTypes$PacketType;Lzombie/core/raknet/UdpConnection;)V"),
        "receiveServerLoginQueueRequest",
        "(Lzombie/core/raknet/UdpConnection;)V",
    ),
    site(
        ("zombie/network/packets/connection/LoginQueueDonePacket", "processServer", "(Lzombie/network/PacketTypes$PacketType;Lzombie/core/raknet/UdpConnection;)V"),
        "receiveLoginQueueDone",
        "(JLzombie/core/raknet/UdpConnection;)V",
    ),
    site(("zombie/network/GameServer", "main", "([Ljava/lang/String;)V"), "update", "()V"),
    site(("zombie/network/GameServer", "main", "([Ljava/lang/String;)V"), "isInTheQueue", "(Lzombie/core/raknet/UdpConnection;)Z"),
    site(("zombie/network/GameServer$DelayedConnection", "disconnect", "()V"), "disconnect", "(Lzombie/core/raknet/UdpConnection;)V"),
    site(("zombie/network/packets/connection/QueuePacket", "setInformationFields", "()V"), "getCountPlayers", "()I"),
];

/// `on`: `KNOX_FERRIC_ADMISSION` is exactly "1" (`Admission`'s own rule). `redirect`:
/// `KNOX_FERRIC_ADMISSION_REDIRECT=1`, the redirects with every call passed to `LoginQueue`.
pub fn configure(on: bool, redirect: bool) {
    ON.store(on, Ordering::Relaxed);
    INSTALLED.store(on || redirect, Ordering::Relaxed);
}

/// `Admission`'s rule for `KNOX_FERRIC_ADMISSION`.
pub fn asked(value: Option<&str>) -> bool {
    value == Some("1")
}

fn init_failed(step: &'static str) {
    *INIT_FAILED_AT.lock().unwrap_or_else(|e| e.into_inner()) = step;
}

/// Reads `Admission`'s counters for the results.
///
/// # Safety
/// `env` must be the calling thread's `JNIEnv`, with no exception pending.
pub unsafe fn read_stats(env: Env) {
    if !INSTALLED.load(Ordering::Relaxed) {
        return;
    }
    unsafe {
        let class = env.load_class(c"knox.ferric.Admission");
        if class.is_null() {
            init_failed("load knox.ferric.Admission");
            return;
        }
        let stats = env.get_static_method_id(class, c"stats", c"([I)V");
        if env.take_exception() || stats.is_null() {
            env.delete_global_ref(class);
            init_failed("resolve Admission.stats");
            return;
        }
        let arr = env.new_int_array(OUT_LEN as i32);
        if !arr.is_null() && !env.take_exception() {
            env.call_static_void(class, stats, &[JValue { l: arr }]);
            if !env.take_exception() {
                let mut out = [0i32; OUT_LEN];
                env.get_int_array_region(arr, 0, &mut out);
                if !env.take_exception() {
                    *STATS.lock().unwrap_or_else(|e| e.into_inner()) = Some(out);
                }
            }
            env.delete_local_ref(arr);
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
        "admission_installed={}\nadmission_asked={}\n",
        INSTALLED.load(Ordering::Relaxed) as u8,
        ON.load(Ordering::Relaxed) as u8
    );
    if let Some(v) = *STATS.lock().unwrap_or_else(|e| e.into_inner()) {
        for (name, x) in NAMES.iter().zip(v) {
            s += &format!("admission_{name}={x}\n");
        }
    }
    let failed = *INIT_FAILED_AT.lock().unwrap_or_else(|e| e.into_inner());
    if !failed.is_empty() {
        s += &format!("admission_init_failed_at={}\n", failed.replace(' ', "_"));
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entity_hook::redirect_descriptor_fits;

    const CONN: &str = "Lzombie/core/raknet/UdpConnection;";

    #[test]
    fn redirects_keep_the_descriptor_and_match_the_java_side() {
        let java = include_str!("../java/knox/ferric/Admission.java");
        for s in &SITES {
            // A static call redirected to a static method of the same descriptor (ferric's
            // `redirect_descriptors` for invokestatic: the call's own descriptor).
            assert_eq!(s.call.2, s.to.1, "{}", s.call.1);
            // Control: the instance-call rule (receiver first) would not take it.
            assert!(!redirect_descriptor_fits(s.call.0, s.call.2, s.to.1), "{}", s.call.1);
            assert_eq!(s.expect, 1);
            assert!(s.call.2.contains(CONN) || s.call.1 == "update" || s.call.1 == "getCountPlayers", "{}", s.call.1);
        }
        for (name, sig) in [
            ("receiveServerLoginQueueRequest", "public static void receiveServerLoginQueueRequest(UdpConnection c)"),
            ("receiveLoginQueueDone", "public static void receiveLoginQueueDone(long loadMs, UdpConnection c)"),
            ("update", "public static void update()"),
            ("disconnect", "public static void disconnect(UdpConnection c)"),
            ("isInTheQueue", "public static boolean isInTheQueue(UdpConnection c)"),
            ("getCountPlayers", "public static int getCountPlayers()"),
        ] {
            assert!(SITES.iter().any(|s| s.to.0 == name), "{name}");
            assert!(java.contains(sig), "Admission lost {sig}");
            // Off, each passes to the stock queue.
            assert!(java.contains(&format!("LoginQueue.{name}(")), "Admission.{name} has no stock path");
        }
        assert!(java.contains(&format!("OUT_LEN = {OUT_LEN};")));
        assert!(
            java.contains("long[] v = {on ? 1 : 0, SLOTS, CORE.admitted, CORE.admittedAtOnce, CORE.waited, CORE.done, CORE.timedOut,"),
            "Admission.stats changed order"
        );
        assert!(java.contains("\"1\".equals(System.getenv(\"KNOX_FERRIC_ADMISSION\"))"), "Admission's switch rule changed");
    }

    /// Every caller of `LoginQueue` in 42.22.2, once: two in `GameServer.main`, two in
    /// `QueuePacket`, one in the done packet, one in the delayed disconnect.
    #[test]
    fn sites_cover_every_call_into_the_stock_queue_once() {
        let mut names: Vec<_> = SITES.iter().map(|s| s.call.1).collect();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), 6);
        assert_eq!(SITES.iter().filter(|s| s.method.1 == "main").count(), 2);
        assert!(SITES.iter().all(|s| s.call.0 == QUEUE));
    }

    #[test]
    fn switches() {
        assert!(asked(Some("1")));
        // Control: anything else is off on both sides.
        for v in [None, Some("0"), Some("true"), Some("2"), Some(" 1"), Some("")] {
            assert!(!asked(v), "{v:?}");
        }
        configure(false, true);
        assert!(INSTALLED.load(Ordering::Relaxed) && !ON.load(Ordering::Relaxed));
        configure(true, false);
        assert!(INSTALLED.load(Ordering::Relaxed) && ON.load(Ordering::Relaxed));
        configure(false, false);
        assert!(!INSTALLED.load(Ordering::Relaxed));
        assert_eq!(NAMES.len(), OUT_LEN);
    }
}
