//! Wall 0q: Zero-allocation, state-guarded `NetworkZombieVariables.setBooleanVariables` and
//! identity-cached `IsoZombie.setSpeedTypeFromWalkType` inside `NetworkZombiePacker.applyZombie`
//! (`FastZombieIngest.java`, `KNOX_FERRIC_FAST_ZOMBIE_INGEST=1`).
//!
//! Redirects both calls inside `NetworkZombiePacker.applyZombie(IsoZombie)V` (`expect: 1` each,
//! verified against 42.22.2 `javap -c`).

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::entity_hook::Site;
use crate::jni::{Env, JValue};

pub static INSTALLED: AtomicBool = AtomicBool::new(false);
pub static ON: AtomicBool = AtomicBool::new(false);
pub static INIT_FAILED_AT: Mutex<&'static str> = Mutex::new("");
pub const OUT_LEN: usize = 10;
static STATS: Mutex<Option<[i32; OUT_LEN]>> = Mutex::new(None);

pub const NAMES: [&str; OUT_LEN] = [
    "java_on",
    "verify",
    "flag_calls",
    "flag_fast_path",
    "sit_bypassed",
    "speed_calls",
    "speed_hits",
    "speed_misses",
    "verify_checked",
    "verify_differed",
];

pub const TARGET: &str = "knox/ferric/FastZombieIngest";

/// 42.22.2 (`javap -c`): 1 static call (`setBooleanVariables`) + 1 virtual call
/// (`setSpeedTypeFromWalkType`) inside `NetworkZombiePacker.applyZombie(IsoZombie)V`.
pub const SITES: [Site; 2] = [
    Site {
        method: (
            "zombie/popman/NetworkZombiePacker",
            "applyZombie",
            "(Lzombie/characters/IsoZombie;)V",
        ),
        call: (
            "zombie/characters/NetworkZombieVariables",
            "setBooleanVariables",
            "(Lzombie/characters/IsoZombie;S)V",
        ),
        to: ("setBooleanVariables", "(Lzombie/characters/IsoZombie;S)V"),
        expect: 1,
    },
    Site {
        method: (
            "zombie/popman/NetworkZombiePacker",
            "applyZombie",
            "(Lzombie/characters/IsoZombie;)V",
        ),
        call: ("zombie/characters/IsoZombie", "setSpeedTypeFromWalkType", "()V"),
        to: ("setSpeedTypeFromWalkType", "(Lzombie/characters/IsoZombie;)V"),
        expect: 1,
    },
];

pub fn descriptor_fits(site: &Site) -> bool {
    site.call.2 == site.to.1
        || crate::entity_hook::redirect_descriptor_fits(site.call.0, site.call.2, site.to.1)
}

pub fn configure(on: bool, redirect: bool) {
    ON.store(on, Ordering::Relaxed);
    INSTALLED.store(on || redirect, Ordering::Relaxed);
}

pub fn asked(value: Option<&str>) -> bool {
    value == Some("1")
}

/// Reads `FastZombieIngest`'s counters for telemetry and shutdown results.
///
/// # Safety
/// `env` must be the calling thread's `JNIEnv`, with no exception pending.
pub unsafe fn read_stats(env: Env) {
    if !INSTALLED.load(Ordering::Relaxed) {
        return;
    }
    unsafe {
        let class = env.load_class(c"knox.ferric.FastZombieIngest");
        if class.is_null() {
            *INIT_FAILED_AT.lock().unwrap_or_else(|e| e.into_inner()) = "load knox.ferric.FastZombieIngest";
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
        "fast_zombie_ingest_installed={}\nfast_zombie_ingest_on={}\n",
        INSTALLED.load(Ordering::Relaxed) as u8,
        ON.load(Ordering::Relaxed) as u8,
    );
    let failed = *INIT_FAILED_AT.lock().unwrap_or_else(|e| e.into_inner());
    if !failed.is_empty() {
        s += &format!("fast_zombie_ingest_init_failed_at={}\n", failed.replace(' ', "_"));
    }
    if let Some(vals) = *STATS.lock().unwrap_or_else(|e| e.into_inner()) {
        for (name, v) in NAMES.iter().zip(vals) {
            s += &format!("fast_zombie_ingest_{name}={v}\n");
        }
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redirect_descriptors_fit_and_flag_is_strict() {
        assert!(asked(Some("1")));
        assert!(!asked(Some("0")));
        assert!(!asked(None));
        for site in &SITES {
            assert!(
                descriptor_fits(site),
                "bad redirect descriptor on {}.{}",
                site.method.0,
                site.method.1
            );
        }
        let java = include_str!("../java/knox/ferric/FastZombieIngest.java");
        assert!(java.contains("public static void setBooleanVariables(IsoZombie z, short rawFlags)"));
        assert!(java.contains("public static void setSpeedTypeFromWalkType(IsoZombie z)"));
        assert!(java.contains("public static final int OUT_LEN = 10;"));
    }
}
