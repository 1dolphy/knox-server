//! `KNOX_FERRIC_CHUNK_MEASURE=1`: what a chunk-download cache could save (board decision 1).
//! It measures and changes nothing.
//!
//! Every chunk a client downloads is serialised on the main thread by
//! `IsoChunk.SaveLoadedChunk(ClientChunkRequest$Chunk, CRC32)` (from `PlayerDownloadServer.update`;
//! 10.4% of the main thread at 500 players). `IsoChunk.Save` ends by putting
//! `CRC32` over the body (bytes 17 to the end: everything but the 17-byte header) into the header,
//! so after the stock call the passed `CRC32`'s `getValue()` is that body's checksum. The hook runs
//! the stock call, times it, and keeps the last checksum and tick per chunk (`wx`, `wy`):
//!
//! * `repeat`: the chunk was downloaded before in this run;
//! * `same_as_last`: and its body checksum equals the last one, which is what a perfect cache
//!   keyed by the chunk could have served (the ceiling for any change log);
//! * `same_tick`: the chunk was already downloaded earlier in the same tick (a cache that lives
//!   for one tick), and `same_tick_same`: with the same checksum.
//!
//! Checksum equality stands for byte equality here (CRC-32 over a few KB; a collision would only
//! make the ceiling a little high).

use core::ffi::c_void;
use std::collections::HashMap;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use crate::jni::{Env, FieldId, JObject, MethodId};
use crate::{API, API_OK, CallInfo, HOOK_PANICKED, PRE_TICKS, RawCall, RawValue, TAG_OBJECT, proceed};

pub const FLAG: &str = "KNOX_FERRIC_CHUNK_MEASURE";
pub const HOOK: (&str, &str, &str) =
    ("zombie/iso/IsoChunk", "SaveLoadedChunk", "(Lzombie/network/ClientChunkRequest$Chunk;Ljava/util/zip/CRC32;)V");

pub static ON: AtomicBool = AtomicBool::new(false);

/// Per tick, drained by [`end_tick`].
static TICK_SAVES: AtomicU64 = AtomicU64::new(0);
static TICK_NS: AtomicU64 = AtomicU64::new(0);

#[derive(Default)]
struct Counts {
    saves: u64,
    bytes: u64,
    read_failed: u64,
    repeat: u64,
    same_as_last: u64,
    same_tick: u64,
    same_tick_same: u64,
    /// Ticks since the previous download of the same chunk, for repeats (for the median).
    gaps: Vec<u32>,
    per_tick_saves: Vec<u64>,
    per_tick_us: Vec<u64>,
}

struct Ids {
    wx: FieldId,
    wy: FieldId,
    bb: FieldId,
    get_value: MethodId,
    position: MethodId,
}
// SAFETY: JNI member IDs are valid on any thread.
unsafe impl Send for Ids {}

struct State {
    ids: Option<Ids>,
    tried: bool,
    last: HashMap<(i32, i32), (u64, u64)>,
    c: Counts,
}

static STATE: Mutex<Option<State>> = Mutex::new(None);
const GAP_CAP: usize = 1 << 20;

/// What a download was, given the chunk's previous `(checksum, tick)` (if any) and this one's.
#[derive(Debug, PartialEq, Eq)]
pub struct Kind {
    pub repeat: bool,
    pub same_as_last: bool,
    pub same_tick: bool,
}

pub fn classify(prev: Option<(u64, u64)>, crc: u64, tick: u64) -> Kind {
    match prev {
        None => Kind { repeat: false, same_as_last: false, same_tick: false },
        Some((c, t)) => Kind { repeat: true, same_as_last: c == crc, same_tick: t == tick },
    }
}

/// # Safety
/// `env` is the calling thread's, no exception pending.
unsafe fn resolve(env: Env) -> Option<Ids> {
    unsafe {
        let chunk = env.load_class(c"zombie.network.ClientChunkRequest$Chunk");
        let crc = env.load_class(c"java.util.zip.CRC32");
        let buf = env.load_class(c"java.nio.Buffer");
        let ids = if [chunk, crc, buf].iter().any(|c| c.is_null()) {
            None
        } else {
            let i = Ids {
                wx: env.get_field_id(chunk, c"wx", c"I"),
                wy: env.get_field_id(chunk, c"wy", c"I"),
                bb: env.get_field_id(chunk, c"bb", c"Ljava/nio/ByteBuffer;"),
                get_value: env.get_method_id(crc, c"getValue", c"()J"),
                position: env.get_method_id(buf, c"position", c"()I"),
            };
            let bad = env.take_exception()
                || i.wx.is_null()
                || i.wy.is_null()
                || i.bb.is_null()
                || i.get_value.is_null()
                || i.position.is_null();
            (!bad).then_some(i)
        };
        env.take_exception();
        for c in [chunk, crc, buf] {
            if !c.is_null() {
                env.delete_global_ref(c);
            }
        }
        ids
    }
}

fn arg(api: &crate::FerricApi, call: *mut RawCall, i: u32) -> JObject {
    let mut v = RawValue::VOID;
    if unsafe { (api.call_get_arg)(call, i, &mut v) } == API_OK && v.tag == TAG_OBJECT {
        v.bits as usize as JObject
    } else {
        core::ptr::null_mut()
    }
}

/// `IsoChunk.SaveLoadedChunk(Chunk, CRC32)V`: the stock call, then the reading.
pub unsafe extern "C" fn on_save_loaded_chunk(_user: *mut c_void, call: *mut RawCall, ret: *mut RawValue) -> i32 {
    catch_unwind(AssertUnwindSafe(|| {
        let Some(api) = (unsafe { API.load(Ordering::Acquire).as_ref() }) else {
            return HOOK_PANICKED;
        };
        let (chunk, crc) = (arg(api, call, 0), arg(api, call, 1));
        let t0 = std::time::Instant::now();
        let code = proceed(api, call, ret);
        let ns = t0.elapsed().as_nanos() as u64;
        TICK_SAVES.fetch_add(1, Ordering::Relaxed);
        TICK_NS.fetch_add(ns, Ordering::Relaxed);
        let mut info = CallInfo::empty();
        if code != crate::HOOK_OK || unsafe { (api.call_info)(call, &mut info) } != API_OK {
            return code;
        }
        let Some(env) = Env::from_raw(info.env) else {
            return code;
        };
        if unsafe { env.exception_check() } || chunk.is_null() || crc.is_null() {
            return code; // a thrown save goes on as stock
        }
        let tick = PRE_TICKS.load(Ordering::Relaxed);
        let mut guard = STATE.lock().unwrap_or_else(|e| e.into_inner());
        let st = guard.get_or_insert_with(|| State { ids: None, tried: false, last: HashMap::new(), c: Counts::default() });
        if !st.tried {
            st.tried = true;
            st.ids = unsafe { resolve(env) };
        }
        st.c.saves += 1;
        let Some(ids) = st.ids.as_ref() else {
            st.c.read_failed += 1;
            return code;
        };
        let read = unsafe {
            let wx = env.get_int_field(chunk, ids.wx);
            let wy = env.get_int_field(chunk, ids.wy);
            let sum = env.call_long(crc, ids.get_value, &[]) as u64;
            let bb = env.get_object_field(chunk, ids.bb);
            let len = if bb.is_null() { 0 } else { env.call_int(bb, ids.position, &[]) };
            env.delete_local_ref(bb);
            if env.take_exception() { None } else { Some((wx, wy, sum, len)) }
        };
        let Some((wx, wy, sum, len)) = read else {
            st.c.read_failed += 1;
            return code;
        };
        st.c.bytes += len.max(0) as u64;
        let prev = st.last.insert((wx, wy), (sum, tick));
        let k = classify(prev, sum, tick);
        if k.repeat {
            st.c.repeat += 1;
            if st.c.gaps.len() < GAP_CAP {
                st.c.gaps.push(tick.saturating_sub(prev.map_or(tick, |p| p.1)).min(u64::from(u32::MAX)) as u32);
            }
        }
        st.c.same_as_last += u64::from(k.same_as_last);
        st.c.same_tick += u64::from(k.same_tick);
        st.c.same_tick_same += u64::from(k.same_tick && k.same_as_last);
        code
    }))
    .unwrap_or(HOOK_PANICKED)
}

/// After each world update: drain the tick's sums; keep them while `measuring`.
pub fn end_tick(measuring: bool, cap: usize) {
    let (n, ns) = (TICK_SAVES.swap(0, Ordering::Relaxed), TICK_NS.swap(0, Ordering::Relaxed));
    if !measuring {
        return;
    }
    let mut guard = STATE.lock().unwrap_or_else(|e| e.into_inner());
    let st = guard.get_or_insert_with(|| State { ids: None, tried: false, last: HashMap::new(), c: Counts::default() });
    if st.c.per_tick_saves.len() < cap {
        st.c.per_tick_saves.push(n);
        st.c.per_tick_us.push(ns / 1000);
    }
}

fn q(v: &mut [u64], p: usize) -> u64 {
    v.sort_unstable();
    v.get(v.len().saturating_sub(1) * p / 100).copied().unwrap_or(0)
}

pub fn report() -> String {
    let on = ON.load(Ordering::Relaxed);
    let mut s = format!("chunk_measure_on={}\n", on as u8);
    let mut guard = STATE.lock().unwrap_or_else(|e| e.into_inner());
    let Some(st) = guard.as_mut() else {
        return s;
    };
    let c = &mut st.c;
    let mut gaps: Vec<u64> = c.gaps.iter().map(|&g| u64::from(g)).collect();
    s += &format!(
        "chunk_saves_total={}\nchunk_bytes_total={}\nchunk_read_failed={}\nchunk_distinct={}\nchunk_repeat={}\n\
         chunk_same_as_last={}\nchunk_same_tick={}\nchunk_same_tick_same={}\nchunk_repeat_gap_ticks_p50_p90={},{}\n",
        c.saves,
        c.bytes,
        c.read_failed,
        st.last.len(),
        c.repeat,
        c.same_as_last,
        c.same_tick,
        c.same_tick_same,
        q(&mut gaps, 50),
        q(&mut gaps, 90),
    );
    let (sv, us) = (c.per_tick_saves.iter().sum::<u64>(), c.per_tick_us.iter().sum::<u64>());
    s += &format!(
        "chunk_saves_per_tick_p50_p99={},{}\nchunk_saves_measured={sv}\nchunk_save_us_per_tick_p50_p99={},{}\nchunk_save_us_measured={us}\n",
        q(&mut c.per_tick_saves, 50),
        q(&mut c.per_tick_saves, 99),
        q(&mut c.per_tick_us, 50),
        q(&mut c.per_tick_us, 99),
    );
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The four counts are told apart: first sight, a repeat with the same or another checksum,
    /// in the same tick or later. Control: a different checksum is never `same_as_last`.
    #[test]
    fn downloads_are_classified_by_the_previous_checksum_and_tick() {
        assert_eq!(classify(None, 5, 1), Kind { repeat: false, same_as_last: false, same_tick: false });
        assert_eq!(classify(Some((5, 1)), 5, 1), Kind { repeat: true, same_as_last: true, same_tick: true });
        assert_eq!(classify(Some((5, 1)), 5, 9), Kind { repeat: true, same_as_last: true, same_tick: false });
        assert_eq!(classify(Some((5, 1)), 6, 1), Kind { repeat: true, same_as_last: false, same_tick: true });
        assert_eq!(classify(Some((5, 1)), 6, 2), Kind { repeat: true, same_as_last: false, same_tick: false });
        assert!(report().starts_with("chunk_measure_on="));
    }
}
