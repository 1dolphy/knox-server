//! Wall 0o: Warm work-stealing parallel `ServerMap.SaveAll()` (`KNOX_FERRIC_FAST_SAVE=1`), in
//! `java/knox/ferric/FastSave.java`.
//!
//! Redirects the single `ServerMap.SaveAll()V` call inside `ServerMap.QueuedSaveAll(Z)V`
//! (`expect: 1`, verified against 42.22.2 `javap -c`) to `knox.ferric.FastSave.saveAll(ServerMap)`.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::entity_hook::Site;
use crate::jni::{Env, JValue};

pub static INSTALLED: AtomicBool = AtomicBool::new(false);
pub static ON: AtomicBool = AtomicBool::new(false);
pub static INIT_FAILED_AT: Mutex<&'static str> = Mutex::new("");
pub const OUT_LEN: usize = 8;
static STATS: Mutex<Option<[i32; OUT_LEN]>> = Mutex::new(None);

pub const NAMES: [&str; OUT_LEN] = [
    "java_on",
    "handles_ok",
    "threads",
    "calls",
    "parallel_saves",
    "cells_saved",
    "worst_ms",
    "stock_fallbacks",
];

pub const TARGET: &str = "knox/ferric/FastSave";

/// 42.22.2 (`javap -c`): exactly 1 `ServerMap.SaveAll()V` call in `ServerMap.QueuedSaveAll(Z)V`.
pub const SITES: [Site; 1] = [Site {
    method: ("zombie/network/ServerMap", "QueuedSaveAll", "(Z)V"),
    call: ("zombie/network/ServerMap", "SaveAll", "()V"),
    to: ("saveAll", "(Lzombie/network/ServerMap;)V"),
    expect: 1,
}];

pub fn configure(on: bool, redirect: bool) {
    ON.store(on, Ordering::Relaxed);
    INSTALLED.store(on || redirect, Ordering::Relaxed);
}

pub fn asked(value: Option<&str>) -> bool {
    value == Some("1")
}

/// Reads `FastSave`'s counters for telemetry and shutdown results.
///
/// # Safety
/// `env` must be the calling thread's `JNIEnv`, with no exception pending.
pub unsafe fn read_stats(env: Env) {
    if !INSTALLED.load(Ordering::Relaxed) {
        return;
    }
    unsafe {
        let class = env.load_class(c"knox.ferric.FastSave");
        if class.is_null() {
            *INIT_FAILED_AT.lock().unwrap_or_else(|e| e.into_inner()) = "load knox.ferric.FastSave";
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
        "fast_save_installed={}\nfast_save_on={}\n",
        INSTALLED.load(Ordering::Relaxed) as u8,
        ON.load(Ordering::Relaxed) as u8,
    );
    let failed = *INIT_FAILED_AT.lock().unwrap_or_else(|e| e.into_inner());
    if !failed.is_empty() {
        s += &format!("fast_save_init_failed_at={}\n", failed.replace(' ', "_"));
    }
    if let Some(vals) = *STATS.lock().unwrap_or_else(|e| e.into_inner()) {
        for (name, v) in NAMES.iter().zip(vals) {
            s += &format!("fast_save_{name}={v}\n");
        }
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redirect_descriptor_fits_and_flag_is_strict() {
        assert!(asked(Some("1")));
        assert!(!asked(Some("0")));
        assert!(!asked(None));
        for site in &SITES {
            assert!(
                crate::entity_hook::redirect_descriptor_fits(site.call.0, site.call.2, site.to.1),
                "bad redirect descriptor on {}.{}",
                site.method.0,
                site.method.1
            );
        }
        let java = include_str!("../java/knox/ferric/FastSave.java");
        assert!(java.contains("public static void saveAll(ServerMap map)"));
        assert!(java.contains("public static final int OUT_LEN = 8;"));
    }
}
