//! Same-tick serialized chunk download cache (wall 0n, `KNOX_FERRIC_CHUNK_CACHE=1`), in
//! `java/knox/ferric/ChunkCache.java`.
//!
//! `GameServer.main()` updates every connection's `PlayerDownloadServer` in a tight loop with no
//! world mutations between connections. Redirecting `IsoChunk.SaveLoadedChunk` inside
//! `PlayerDownloadServer.update` caches serialized chunk bytes for the duration of that single
//! tick (cleared at `preupdate` and `postupdate`), eliminating redundant `IsoChunk.Save` calls
//! when dozens or hundreds of players share a town or join simultaneously.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::entity_hook::Site;
use crate::jni::{Env, JObject, JValue, MethodId};

/// Redirect installed (either cache on, or stock-path redirect control).
pub static INSTALLED: AtomicBool = AtomicBool::new(false);
/// Cache active (`KNOX_FERRIC_CHUNK_CACHE=1`).
pub static ON: AtomicBool = AtomicBool::new(false);
pub static INIT_FAILED_AT: Mutex<&'static str> = Mutex::new("");
/// `ChunkCache.OUT_LEN`.
pub const OUT_LEN: usize = 10;
static STATS: Mutex<Option<[i32; OUT_LEN]>> = Mutex::new(None);

pub const NAMES: [&str; OUT_LEN] = [
    "java_on",
    "calls",
    "stock_path",
    "other_thread",
    "hits",
    "misses",
    "bytes_saved",
    "clears",
    "verify_checked",
    "verify_differed",
];

pub const TARGET: &str = "knox/ferric/ChunkCache";

/// 42.22.2 (`javap -c`): exactly 1 `IsoChunk.SaveLoadedChunk` call in `PlayerDownloadServer.update`.
pub const SITES: [Site; 1] = [Site {
    method: ("zombie/network/PlayerDownloadServer", "update", "()V"),
    call: (
        "zombie/iso/IsoChunk",
        "SaveLoadedChunk",
        "(Lzombie/network/ClientChunkRequest$Chunk;Ljava/util/zip/CRC32;)V",
    ),
    to: (
        "saveLoadedChunk",
        "(Lzombie/iso/IsoChunk;Lzombie/network/ClientChunkRequest$Chunk;Ljava/util/zip/CRC32;)V",
    ),
    expect: 1,
}];

struct ClearIds {
    class: JObject,
    clear: MethodId,
}
// SAFETY: JNI global ref + static method ID are valid across threads.
unsafe impl Send for ClearIds {}

static CLEAR_IDS: Mutex<Option<ClearIds>> = Mutex::new(None);
static CLEAR_TRIED: AtomicBool = AtomicBool::new(false);

pub fn configure(on: bool, redirect: bool) {
    ON.store(on, Ordering::Relaxed);
    INSTALLED.store(on || redirect, Ordering::Relaxed);
}

pub fn asked(value: Option<&str>) -> bool {
    value == Some("1")
}

fn init_failed(step: &'static str) {
    *INIT_FAILED_AT.lock().unwrap_or_else(|e| e.into_inner()) = step;
}

/// Clears the same-tick chunk cache in Java (`ChunkCache.clear()`).
///
/// # Safety
/// `env` must be the calling thread's `JNIEnv`, with no exception pending.
pub unsafe fn clear(env: Env) {
    if !ON.load(Ordering::Relaxed) {
        return;
    }
    let mut guard = CLEAR_IDS.lock().unwrap_or_else(|e| e.into_inner());
    unsafe {
        if guard.is_none() && !CLEAR_TRIED.swap(true, Ordering::Relaxed) {
            let class = env.load_class(c"knox.ferric.ChunkCache");
            if !class.is_null() {
                let m = env.get_static_method_id(class, c"clear", c"()V");
                if !env.take_exception() && !m.is_null() {
                    *guard = Some(ClearIds { class, clear: m });
                } else {
                    env.delete_global_ref(class);
                    init_failed("resolve ChunkCache.clear");
                }
            } else {
                env.take_exception();
                init_failed("load knox.ferric.ChunkCache");
            }
        }
        if let Some(ids) = guard.as_ref() {
            env.call_static_void(ids.class, ids.clear, &[]);
            env.take_exception();
        }
    }
}

/// Reads `ChunkCache`'s counters for the results.
///
/// # Safety
/// `env` must be the calling thread's `JNIEnv`, with no exception pending.
pub unsafe fn read_stats(env: Env) {
    if !INSTALLED.load(Ordering::Relaxed) {
        return;
    }
    unsafe {
        let class = env.load_class(c"knox.ferric.ChunkCache");
        if class.is_null() {
            init_failed("load knox.ferric.ChunkCache");
            return;
        }
        let stats = env.get_static_method_id(class, c"stats", c"([I)V");
        if env.take_exception() || stats.is_null() {
            env.delete_global_ref(class);
            init_failed("resolve ChunkCache.stats");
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
        "chunk_cache_installed={}\nchunk_cache_asked={}\n",
        INSTALLED.load(Ordering::Relaxed) as u8,
        ON.load(Ordering::Relaxed) as u8
    );
    if let Some(v) = *STATS.lock().unwrap_or_else(|e| e.into_inner()) {
        for (name, x) in NAMES.iter().zip(v) {
            s += &format!("chunk_cache_{name}={x}\n");
        }
    }
    let failed = *INIT_FAILED_AT.lock().unwrap_or_else(|e| e.into_inner());
    if !failed.is_empty() {
        s += &format!("chunk_cache_init_failed_at={}\n", failed.replace(' ', "_"));
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redirect_descriptors_fit_and_flag_is_strict() {
        for site in &SITES {
            assert!(
                crate::entity_hook::redirect_descriptor_fits(site.call.0, site.call.2, site.to.1),
                "site descriptor mismatch: {:?}",
                site.to
            );
        }
        assert!(asked(Some("1")));
        for off in [None, Some(""), Some("0"), Some("true")] {
            assert!(!asked(off), "{off:?}");
        }
    }
}
