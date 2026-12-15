//! Zero-blocking 1 Hz live telemetry stream (`KNOX_FERRIC_LIVE_JSON=/path/to/live.json`).
//!
//! Records every game tick's update & period duration into a fixed ring buffer on the tick
//! thread (zero allocations), and once per second snapshots live players and all active
//! `knox-ferric` patch counters onto a background writer thread that atomically replaces
//! `live.json` (`tmp` -> `rename`). Consumed by `knox-panel` (live Web Dashboard, Prometheus
//! `/metrics`, interactive Kentucky map, and Discord alerts).

use std::fmt::Write as _;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::jni::{Env, FieldId, JObject, JValue, MethodId};

const WINDOW_TICKS: usize = 600;
const HISTORY_SECS: usize = 60;
const SLOW_CAP: usize = 16;
const SOUND_CAP: usize = 24;

pub static ON: AtomicBool = AtomicBool::new(false);

#[derive(Clone, Copy, Debug)]
pub struct LiveSound {
    pub unix_ms: u64,
    pub x: i32,
    pub y: i32,
    pub radius: i32,
}

#[derive(Clone, Debug)]
pub struct LivePlayer {
    pub id: i32,
    pub name: String,
    pub x: f32,
    pub y: f32,
    pub z: i8,
}

#[derive(Clone, Copy, Debug)]
pub struct SlowTickEntry {
    pub unix_ms: u64,
    pub tick: u64,
    pub update_ms: f32,
    pub period_ms: f32,
    pub players: u32,
}

#[derive(Clone, Debug, Default)]
pub struct PatchCounters {
    pub chunk_cache_on: bool,
    pub chunk_cache_hits: i64,
    pub chunk_cache_misses: i64,
    pub chunk_cache_bytes_saved: i64,
    pub chunk_cache_clears: i64,

    pub admission_on: bool,
    pub admission_slots: i64,
    pub admission_max_slots: i64,
    pub admission_admitted: i64,
    pub admission_waited: i64,
    pub admission_waiting: i64,
    pub admission_most_waiting: i64,
    pub admission_load_avg_ms: i64,

    pub header_pool_on: bool,
    pub header_pool_reuses: i64,
    pub header_pool_offers_kept: i64,

    pub entity_index_on: bool,
    pub entity_index_removals: i64,
    pub entity_index_live: i64,

    pub save_wake_on: bool,
    pub save_wake_woken: i64,
    pub save_wake_adds: i64,

    pub id_guard_on: bool,
    pub id_guard_allocs: u64,
    pub id_guard_collisions_prevented: u64,

    pub los_index_calls: i64,
    pub los_index_hits: i64,
    pub net_zombie_calls: i64,
    pub net_zombie_hits: i64,
    pub list_index_calls: i64,
    pub list_index_hits: i64,
    pub near_vehicle_calls: i64,
    pub sound_filter_calls: i64,

    pub fast_save_on: bool,
    pub fast_save_threads: i64,
    pub fast_save_parallel: i64,
    pub fast_save_cells: i64,
    pub fast_save_worst_ms: i64,

    pub parallel_packer_on: bool,
    pub parallel_packer_workers: i64,
    pub parallel_packer_ticks: i64,
    pub parallel_packer_conns: i64,
    pub parallel_packer_arena_hits: i64,
    pub parallel_packer_arena_saved_kb: i64,

    pub fast_zombie_ingest_on: bool,
    pub fast_zombie_ingest_flag_calls: i64,
    pub fast_zombie_ingest_sit_bypassed: i64,
    pub fast_zombie_ingest_speed_hits: i64,
}

#[derive(Clone, Debug)]
pub struct LiveSnapshot {
    pub node: String,
    pub pid: u32,
    pub unix_ms: u64,
    pub uptime_s: u64,
    pub target_hz: u32,
    pub actual_tps: f32,
    pub ticks_total: u64,
    pub tick_p50_ms: f32,
    pub tick_p95_ms: f32,
    pub tick_p99_ms: f32,
    pub tick_max_ms: f32,
    pub period_p50_ms: f32,
    pub period_p99_ms: f32,
    pub late_ticks_window: u32,
    pub late_ticks_total: u64,
    pub history_ms: Vec<f32>,
    pub slow_ticks: Vec<SlowTickEntry>,
    pub patches: PatchCounters,
    pub world_horde: crate::world_horde::WorldHordeSnapshot,
    pub players: Vec<LivePlayer>,
    pub sounds: Vec<LiveSound>,
}

struct LivePlayerReader {
    class: JObject,
    players: FieldId,
    size: MethodId,
    get: MethodId,
    get_x: MethodId,
    get_y: MethodId,
    get_z: MethodId,
    online_id: MethodId,
    username: MethodId,
}
// SAFETY: JNI global ref & member IDs are valid across threads; only used on the server tick thread.
unsafe impl Send for LivePlayerReader {}

impl LivePlayerReader {
    unsafe fn resolve(env: Env) -> Option<Self> {
        unsafe {
            let class = env.load_class(c"zombie.network.GameServer");
            let list = env.load_class(c"java.util.ArrayList");
            let player = env.load_class(c"zombie.characters.IsoPlayer");
            if class.is_null() || list.is_null() || player.is_null() {
                env.take_exception();
                if !class.is_null() {
                    env.delete_global_ref(class);
                }
                if !list.is_null() {
                    env.delete_global_ref(list);
                }
                if !player.is_null() {
                    env.delete_global_ref(player);
                }
                return None;
            }
            let r = Self {
                class,
                players: env.get_static_field_id(class, c"Players", c"Ljava/util/ArrayList;"),
                size: env.get_method_id(list, c"size", c"()I"),
                get: env.get_method_id(list, c"get", c"(I)Ljava/lang/Object;"),
                get_x: env.get_method_id(player, c"getX", c"()F"),
                get_y: env.get_method_id(player, c"getY", c"()F"),
                get_z: env.get_method_id(player, c"getZ", c"()F"),
                online_id: env.get_method_id(player, c"getOnlineID", c"()S"),
                username: env.get_method_id(player, c"getUsername", c"()Ljava/lang/String;"),
            };
            env.delete_global_ref(list);
            env.delete_global_ref(player);
            if env.take_exception()
                || [r.players, r.size, r.get, r.get_x, r.get_y, r.get_z, r.online_id, r.username]
                    .iter()
                    .any(|p| p.is_null())
            {
                env.delete_global_ref(class);
                return None;
            }
            Some(r)
        }
    }

    unsafe fn read(&self, env: Env, out: &mut Vec<LivePlayer>) {
        out.clear();
        unsafe {
            let list = env.get_static_object_field(self.class, self.players);
            if list.is_null() || env.take_exception() {
                return;
            }
            let n = env.call_int(list, self.size, &[]).clamp(0, 4096);
            for i in 0..n {
                let p = env.call_object(list, self.get, &[JValue { i }]);
                if p.is_null() || env.take_exception() {
                    continue;
                }
                let x = env.call_float(p, self.get_x, &[]);
                let y = env.call_float(p, self.get_y, &[]);
                let z = env.call_float(p, self.get_z, &[]);
                let id = env.call_short(p, self.online_id, &[]) as i32;
                let uname_obj = env.call_object(p, self.username, &[]);
                let name = if !uname_obj.is_null() && !env.take_exception() {
                    let s = env.string_utf(uname_obj).unwrap_or_default();
                    env.delete_local_ref(uname_obj);
                    s
                } else {
                    String::new()
                };
                env.delete_local_ref(p);
                if !env.take_exception() && x.is_finite() && y.is_finite() {
                    out.push(LivePlayer { id, name, x, y, z: z.floor() as i8 });
                }
            }
            env.delete_local_ref(list);
        }
    }
}

struct WriterSlot {
    pending: Option<LiveSnapshot>,
    quit: bool,
}

struct LiveState {
    node: String,
    target_hz: u32,
    started_at: Instant,
    last_emit: Instant,
    ticks_total: u64,
    ticks_since_emit: u32,
    late_ticks_total: u64,
    update_ring: [u32; WINDOW_TICKS],
    period_ring: [u32; WINDOW_TICKS],
    ring_len: usize,
    ring_pos: usize,
    sec_max_us: u32,
    history_ms: [f32; HISTORY_SECS],
    history_len: usize,
    history_pos: usize,
    slow_ring: Vec<SlowTickEntry>,
    slow_pos: usize,
    sound_ring: Vec<LiveSound>,
    sound_pos: usize,
    reader: Option<LivePlayerReader>,
    reader_failed: bool,
    players_scratch: Vec<LivePlayer>,
    writer_slot: Arc<(Mutex<WriterSlot>, Condvar)>,
    writer_thread: Option<JoinHandle<()>>,
}

static STATE: Mutex<Option<LiveState>> = Mutex::new(None);

fn now_unix_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

pub fn init(path: PathBuf, node: String, target_hz: u32) {
    let hz = target_hz.clamp(1, 120);
    let slot = Arc::new((Mutex::new(WriterSlot { pending: None, quit: false }), Condvar::new()));
    let slot_bg = Arc::clone(&slot);
    let path_bg = path.clone();
    let thread = std::thread::Builder::new()
        .name("knox-live-json".into())
        .spawn(move || writer_loop(path_bg, slot_bg))
        .ok();
    let now = Instant::now();
    *STATE.lock().unwrap_or_else(|e| e.into_inner()) = Some(LiveState {
        node,
        target_hz: hz,
        started_at: now,
        last_emit: now.checked_sub(Duration::from_secs(1)).unwrap_or(now),
        ticks_total: 0,
        ticks_since_emit: 0,
        late_ticks_total: 0,
        update_ring: [0; WINDOW_TICKS],
        period_ring: [0; WINDOW_TICKS],
        ring_len: 0,
        ring_pos: 0,
        sec_max_us: 0,
        history_ms: [0.0; HISTORY_SECS],
        history_len: 0,
        history_pos: 0,
        slow_ring: Vec::with_capacity(SLOW_CAP),
        slow_pos: 0,
        sound_ring: Vec::with_capacity(SOUND_CAP),
        sound_pos: 0,
        reader: None,
        reader_failed: false,
        players_scratch: Vec::with_capacity(64),
        writer_slot: slot,
        writer_thread: thread,
    });
    ON.store(true, Ordering::Relaxed);
}

pub fn shutdown() {
    ON.store(false, Ordering::Relaxed);
    let state = STATE.lock().unwrap_or_else(|e| e.into_inner()).take();
    if let Some(mut st) = state {
        {
            let mut g = st.writer_slot.0.lock().unwrap_or_else(|e| e.into_inner());
            g.quit = true;
            st.writer_slot.1.notify_all();
        }
        if let Some(h) = st.writer_thread.take() {
            let _ = h.join();
        }
    }
}

/// Records an in-game world sound (`n_worldSound`) into the fixed ring buffer (zero alloc once warmed).
pub fn record_sound(x: i32, y: i32, radius: i32) {
    if !ON.load(Ordering::Relaxed) || radius <= 0 {
        return;
    }
    let mut guard = STATE.lock().unwrap_or_else(|e| e.into_inner());
    let Some(st) = guard.as_mut() else {
        return;
    };
    let entry = LiveSound {
        unix_ms: now_unix_ms(),
        x,
        y,
        radius,
    };
    if st.sound_ring.len() < SOUND_CAP {
        st.sound_ring.push(entry);
    } else {
        st.sound_ring[st.sound_pos] = entry;
        st.sound_pos = (st.sound_pos + 1) % SOUND_CAP;
    }
}

/// Records one server tick; once per second snapshots live players & patch counters and hands off
/// to the background JSON writer without blocking the game tick thread.
///
/// # Safety
/// If `env` is `Some`, it must be the calling server tick thread's `JNIEnv` with no exception pending.
pub unsafe fn record_tick(update_us: u64, period_us: u64, env: Option<Env>) {
    if !ON.load(Ordering::Relaxed) {
        return;
    }
    let mut guard = STATE.lock().unwrap_or_else(|e| e.into_inner());
    let Some(st) = guard.as_mut() else {
        return;
    };

    let upd = update_us.min(u32::MAX as u64) as u32;
    let per = period_us.min(u32::MAX as u64) as u32;
    st.ticks_total += 1;
    st.ticks_since_emit += 1;
    st.update_ring[st.ring_pos] = upd;
    st.period_ring[st.ring_pos] = per;
    st.ring_pos = (st.ring_pos + 1) % WINDOW_TICKS;
    if st.ring_len < WINDOW_TICKS {
        st.ring_len += 1;
    }
    if upd > st.sec_max_us {
        st.sec_max_us = upd;
    }

    let budget_us = (1_000_000u32 / st.target_hz.max(1)).max(10_000);
    let late_thresh = budget_us + budget_us / 10; // +10% tolerance (110ms @ 10Hz)
    let is_late = per > late_thresh || upd > (budget_us * 85 / 100);
    if is_late {
        st.late_ticks_total += 1;
        let entry = SlowTickEntry {
            unix_ms: now_unix_ms(),
            tick: st.ticks_total,
            update_ms: upd as f32 / 1000.0,
            period_ms: per as f32 / 1000.0,
            players: st.players_scratch.len() as u32,
        };
        if st.slow_ring.len() < SLOW_CAP {
            st.slow_ring.push(entry);
        } else {
            st.slow_ring[st.slow_pos] = entry;
            st.slow_pos = (st.slow_pos + 1) % SLOW_CAP;
        }
    }

    let elapsed = st.last_emit.elapsed();
    if elapsed < Duration::from_secs(1) {
        return;
    }
    let elapsed_s = elapsed.as_secs_f32().max(0.1);
    let actual_tps = (st.ticks_since_emit as f32 / elapsed_s).min(st.target_hz as f32 * 1.5);
    st.ticks_since_emit = 0;
    st.last_emit = Instant::now();

    st.history_ms[st.history_pos] = st.sec_max_us as f32 / 1000.0;
    st.history_pos = (st.history_pos + 1) % HISTORY_SECS;
    if st.history_len < HISTORY_SECS {
        st.history_len += 1;
    }
    st.sec_max_us = 0;

    if let Some(env) = env {
        unsafe {
            if st.reader.is_none() && !st.reader_failed {
                st.reader = LivePlayerReader::resolve(env);
                st.reader_failed = st.reader.is_none();
            }
            if let Some(r) = st.reader.as_ref() {
                r.read(env, &mut st.players_scratch);
            }
            if crate::world_horde::ON.load(Ordering::Relaxed) {
                let coords: Vec<(u32, f32, f32)> = st
                    .players_scratch
                    .iter()
                    .map(|p| ((p.id + 1).max(1) as u32, p.x, p.y))
                    .collect();
                crate::world_horde::sync_players(&coords);
            }
            // Refresh Java patch counters once per second (off the hot per-tick path).
            crate::chunk_cache::read_stats(env);
            crate::fast_save::read_stats(env);
            crate::parallel_packer::read_stats(env);
            crate::fast_zombie_ingest::read_stats(env);
            crate::admission::read_stats(env);
            crate::header_pool::read_stats(env);
            crate::entity_hook::read_stats(env);
            crate::save_wake::read_stats(env);
            crate::scan_fixes::read_stats(env);
        }
    }

    let snap = build_snapshot(st, actual_tps, late_thresh);
    let mut w = st.writer_slot.0.lock().unwrap_or_else(|e| e.into_inner());
    w.pending = Some(snap);
    st.writer_slot.1.notify_one();
}

fn percentile(sorted: &[u32], pct: usize) -> f32 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = (sorted.len() - 1) * pct / 100;
    sorted[idx] as f32 / 1000.0
}

fn collect_patch_counters() -> PatchCounters {
    let mut p = PatchCounters {
        chunk_cache_on: crate::chunk_cache::ON.load(Ordering::Relaxed),
        ..PatchCounters::default()
    };
    if let Some(s) = crate::chunk_cache::snapshot() {
        p.chunk_cache_hits = s[4] as i64;
        p.chunk_cache_misses = s[5] as i64;
        p.chunk_cache_bytes_saved = s[6] as i64;
        p.chunk_cache_clears = s[7] as i64;
    }

    p.admission_on = crate::admission::ON.load(Ordering::Relaxed);
    if let Some(s) = crate::admission::snapshot() {
        p.admission_slots = s[13].max(s[1]) as i64;
        p.admission_max_slots = s[12] as i64;
        p.admission_admitted = s[2] as i64;
        p.admission_waited = s[4] as i64;
        p.admission_waiting = s[11] as i64;
        p.admission_most_waiting = s[8] as i64;
        p.admission_load_avg_ms = s[17] as i64;
    }

    p.header_pool_on = crate::header_pool::POOL.load(Ordering::Relaxed);
    if let Some(s) = crate::header_pool::snapshot() {
        p.header_pool_reuses = s[3] as i64;
        p.header_pool_offers_kept = s[6] as i64;
    }

    p.entity_index_on = crate::entity_hook::MODE.load(Ordering::Relaxed) != 0;
    if let Some(s) = crate::entity_hook::snapshot() {
        p.entity_index_live = s[4] as i64;
        p.entity_index_removals = s[5] as i64;
    }

    p.save_wake_on = crate::save_wake::ON.load(Ordering::Relaxed);
    if let Some(s) = crate::save_wake::snapshot() {
        p.save_wake_adds = s[1] as i64;
        p.save_wake_woken = s[3] as i64;
    }

    p.id_guard_on = crate::ids_hook::GUARD.load(Ordering::Relaxed);
    p.id_guard_allocs = crate::ids_hook::ALLOCS.load(Ordering::Relaxed);
    p.id_guard_collisions_prevented = crate::ids_hook::STOCK_LIVE.load(Ordering::Relaxed);

    for (key, names, vals) in crate::scan_fixes::snapshot() {
        let get = |field: &str| -> i64 {
            names
                .iter()
                .position(|&n| n == field)
                .and_then(|i| vals.get(i).copied())
                .unwrap_or(0) as i64
        };
        match key {
            "los_index" => {
                p.los_index_calls = get("calls");
                p.los_index_hits = get("at_remembered");
            }
            "net_zombie_index" => {
                p.net_zombie_calls = get("calls");
                p.net_zombie_hits = get("hits");
            }
            "zombie_list_index" => {
                p.list_index_calls = get("calls");
                p.list_index_hits = get("at_remembered");
            }
            "near_vehicle" => {
                p.near_vehicle_calls = get("calls");
            }
            "sound_filter" => {
                p.sound_filter_calls = get("calls");
            }
            _ => {}
        }
    }

    p.fast_save_on = crate::fast_save::ON.load(Ordering::Relaxed);
    if let Some(s) = crate::fast_save::snapshot() {
        p.fast_save_threads = s[2] as i64;
        p.fast_save_parallel = s[4] as i64;
        p.fast_save_cells = s[5] as i64;
        p.fast_save_worst_ms = s[6] as i64;
    }
    p.parallel_packer_on = crate::parallel_packer::ON.load(Ordering::Relaxed);
    if let Some(s) = crate::parallel_packer::snapshot() {
        p.parallel_packer_workers = s[2] as i64;
        p.parallel_packer_ticks = s[3] as i64;
        p.parallel_packer_conns = s[4] as i64;
        p.parallel_packer_arena_hits = s[6] as i64;
        p.parallel_packer_arena_saved_kb = s[7] as i64;
    }
    p.fast_zombie_ingest_on = crate::fast_zombie_ingest::ON.load(Ordering::Relaxed);
    if let Some(s) = crate::fast_zombie_ingest::snapshot() {
        p.fast_zombie_ingest_flag_calls = s[2] as i64;
        p.fast_zombie_ingest_sit_bypassed = s[4] as i64;
        p.fast_zombie_ingest_speed_hits = s[6] as i64;
    }

    p
}

fn build_snapshot(st: &LiveState, actual_tps: f32, late_thresh: u32) -> LiveSnapshot {
    let mut upds: Vec<u32> = st.update_ring[..st.ring_len].to_vec();
    let mut pers: Vec<u32> = st.period_ring[..st.ring_len].to_vec();
    let late_window = pers.iter().filter(|&&p| p > late_thresh).count() as u32;
    upds.sort_unstable();
    pers.sort_unstable();

    let mut hist = Vec::with_capacity(st.history_len);
    if st.history_len == HISTORY_SECS {
        for i in 0..HISTORY_SECS {
            hist.push(st.history_ms[(st.history_pos + i) % HISTORY_SECS]);
        }
    } else {
        hist.extend_from_slice(&st.history_ms[..st.history_len]);
    }

    let mut slow = st.slow_ring.clone();
    slow.sort_by_key(|a| std::cmp::Reverse(a.unix_ms));

    let now_ms = now_unix_ms();
    let mut sounds: Vec<LiveSound> = st
        .sound_ring
        .iter()
        .copied()
        .filter(|snd| now_ms.saturating_sub(snd.unix_ms) <= 12_000)
        .collect();
    sounds.sort_by_key(|s| std::cmp::Reverse(s.unix_ms));

    LiveSnapshot {
        node: st.node.clone(),
        pid: std::process::id(),
        unix_ms: now_ms,
        uptime_s: st.started_at.elapsed().as_secs(),
        target_hz: st.target_hz,
        actual_tps,
        ticks_total: st.ticks_total,
        tick_p50_ms: percentile(&upds, 50),
        tick_p95_ms: percentile(&upds, 95),
        tick_p99_ms: percentile(&upds, 99),
        tick_max_ms: upds.last().copied().unwrap_or(0) as f32 / 1000.0,
        period_p50_ms: percentile(&pers, 50),
        period_p99_ms: percentile(&pers, 99),
        late_ticks_window: late_window,
        late_ticks_total: st.late_ticks_total,
        history_ms: hist,
        slow_ticks: slow,
        patches: collect_patch_counters(),
        world_horde: crate::world_horde::snapshot(),
        players: st.players_scratch.clone(),
        sounds,
    }
}

fn push_json_str(out: &mut String, s: &str) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

pub fn format_snapshot_json(s: &LiveSnapshot) -> String {
    let mut out = String::with_capacity(2048);
    out.push_str("{\"node\":");
    push_json_str(&mut out, &s.node);
    let _ = write!(
        out,
        ",\"pid\":{},\"unix_ms\":{},\"uptime_s\":{},\"target_hz\":{},\"actual_tps\":{:.2},\
         \"ticks_total\":{},\"tick_p50_ms\":{:.2},\"tick_p95_ms\":{:.2},\"tick_p99_ms\":{:.2},\
         \"tick_max_ms\":{:.2},\"period_p50_ms\":{:.2},\"period_p99_ms\":{:.2},\
         \"late_ticks_window\":{},\"late_ticks_total\":{},\"player_count\":{},\"history_ms\":[",
        s.pid,
        s.unix_ms,
        s.uptime_s,
        s.target_hz,
        s.actual_tps,
        s.ticks_total,
        s.tick_p50_ms,
        s.tick_p95_ms,
        s.tick_p99_ms,
        s.tick_max_ms,
        s.period_p50_ms,
        s.period_p99_ms,
        s.late_ticks_window,
        s.late_ticks_total,
        s.players.len(),
    );
    for (i, v) in s.history_ms.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        let _ = write!(out, "{v:.2}");
    }
    out.push_str("],\"slow_ticks\":[");
    for (i, st) in s.slow_ticks.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        let _ = write!(
            out,
            "{{\"unix_ms\":{},\"tick\":{},\"update_ms\":{:.2},\"period_ms\":{:.2},\"players\":{}}}",
            st.unix_ms, st.tick, st.update_ms, st.period_ms, st.players
        );
    }
    let p = &s.patches;
    let _ = write!(
        out,
        "],\"patches\":{{\
         \"chunk_cache_on\":{},\"chunk_cache_hits\":{},\"chunk_cache_misses\":{},\"chunk_cache_bytes_saved\":{},\"chunk_cache_clears\":{},\
         \"admission_on\":{},\"admission_slots\":{},\"admission_max_slots\":{},\"admission_admitted\":{},\"admission_waited\":{},\"admission_waiting\":{},\"admission_most_waiting\":{},\"admission_load_avg_ms\":{},\
         \"header_pool_on\":{},\"header_pool_reuses\":{},\"header_pool_offers_kept\":{},\
         \"entity_index_on\":{},\"entity_index_removals\":{},\"entity_index_live\":{},\
         \"save_wake_on\":{},\"save_wake_woken\":{},\"save_wake_adds\":{},\
         \"id_guard_on\":{},\"id_guard_allocs\":{},\"id_guard_collisions_prevented\":{},\
         \"los_index_calls\":{},\"los_index_hits\":{},\
         \"net_zombie_calls\":{},\"net_zombie_hits\":{},\
         \"list_index_calls\":{},\"list_index_hits\":{},\
         \"near_vehicle_calls\":{},\"sound_filter_calls\":{},\
         \"fast_save_on\":{},\"fast_save_threads\":{},\"fast_save_parallel\":{},\"fast_save_cells\":{},\"fast_save_worst_ms\":{},\
         \"parallel_packer_on\":{},\"parallel_packer_workers\":{},\"parallel_packer_ticks\":{},\"parallel_packer_conns\":{},\"parallel_packer_arena_hits\":{},\"parallel_packer_arena_saved_kb\":{},\
         \"fast_zombie_ingest_on\":{},\"fast_zombie_ingest_flag_calls\":{},\"fast_zombie_ingest_sit_bypassed\":{},\"fast_zombie_ingest_speed_hits\":{}\
         }},\"world_horde\":{{\
         \"on\":{},\"zombies_total\":{},\"horde_groups\":{},\"step_us\":{},\
         \"sounds_heard\":{},\"orders_emitted\":{},\"materialized_total\":{},\"tps_throttled\":{},\"megas\":[",
        p.chunk_cache_on,
        p.chunk_cache_hits,
        p.chunk_cache_misses,
        p.chunk_cache_bytes_saved,
        p.chunk_cache_clears,
        p.admission_on,
        p.admission_slots,
        p.admission_max_slots,
        p.admission_admitted,
        p.admission_waited,
        p.admission_waiting,
        p.admission_most_waiting,
        p.admission_load_avg_ms,
        p.header_pool_on,
        p.header_pool_reuses,
        p.header_pool_offers_kept,
        p.entity_index_on,
        p.entity_index_removals,
        p.entity_index_live,
        p.save_wake_on,
        p.save_wake_woken,
        p.save_wake_adds,
        p.id_guard_on,
        p.id_guard_allocs,
        p.id_guard_collisions_prevented,
        p.los_index_calls,
        p.los_index_hits,
        p.net_zombie_calls,
        p.net_zombie_hits,
        p.list_index_calls,
        p.list_index_hits,
        p.near_vehicle_calls,
        p.sound_filter_calls,
        p.fast_save_on,
        p.fast_save_threads,
        p.fast_save_parallel,
        p.fast_save_cells,
        p.fast_save_worst_ms,
        p.parallel_packer_on,
        p.parallel_packer_workers,
        p.parallel_packer_ticks,
        p.parallel_packer_conns,
        p.parallel_packer_arena_hits,
        p.parallel_packer_arena_saved_kb,
        p.fast_zombie_ingest_on,
        p.fast_zombie_ingest_flag_calls,
        p.fast_zombie_ingest_sit_bypassed,
        p.fast_zombie_ingest_speed_hits,
        s.world_horde.on,
        s.world_horde.zombies_total,
        s.world_horde.horde_groups,
        s.world_horde.step_us,
        s.world_horde.sounds_heard,
        s.world_horde.orders_emitted,
        s.world_horde.materialized_total,
        s.world_horde.tps_throttled,
    );
    for (i, &(mx, my, mc)) in s.world_horde.megas.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        let _ = write!(out, "{{\"x\":{mx:.1},\"y\":{my:.1},\"count\":{mc}}}");
    }
    out.push_str("]},\"players\":[");
    for (i, pl) in s.players.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        let _ = write!(out, "{{\"id\":{},\"name\":", pl.id);
        push_json_str(&mut out, &pl.name);
        let _ = write!(out, ",\"x\":{:.1},\"y\":{:.1},\"z\":{}}}", pl.x, pl.y, pl.z);
    }
    out.push_str("],\"sounds\":[");
    for (i, snd) in s.sounds.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        let _ = write!(
            out,
            "{{\"unix_ms\":{},\"x\":{},\"y\":{},\"radius\":{}}}",
            snd.unix_ms, snd.x, snd.y, snd.radius
        );
    }
    out.push_str("]}\n");
    out
}

fn writer_loop(path: PathBuf, slot: Arc<(Mutex<WriterSlot>, Condvar)>) {
    let tmp = path.with_extension("json.tmp");
    loop {
        let snap = {
            let mut g = slot.0.lock().unwrap_or_else(|e| e.into_inner());
            while g.pending.is_none() && !g.quit {
                g = slot.1.wait(g).unwrap_or_else(|e| e.into_inner());
            }
            if g.pending.is_none() && g.quit {
                return;
            }
            g.pending.take()
        };
        if let Some(s) = snap {
            let json = format_snapshot_json(&s);
            if let Some(parent) = path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            if std::fs::write(&tmp, json.as_bytes()).is_ok() {
                let _ = std::fs::rename(&tmp, &path);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_escapes_usernames_and_writes_atomically() {
        let dir = std::env::temp_dir().join(format!("knox-live-telem-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("live.json");
        init(path.clone(), "node-0".into(), 10);
        record_sound(10650, 9900, 120);
        // Feed 12 ticks (including one slow tick) and verify file is written cleanly.
        for i in 0..12u64 {
            let upd = if i == 5 { 92_000 } else { 12_000 + i * 500 };
            let per = if i == 5 { 135_000 } else { 100_000 };
            unsafe { record_tick(upd, per, None) };
        }
        // Wait briefly for background writer thread.
        for _ in 0..40 {
            if path.exists() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        shutdown();
        let body = std::fs::read_to_string(&path).expect("live.json written");
        assert!(body.contains("\"node\":\"node-0\""));
        assert!(body.contains("\"target_hz\":10"));
        assert!(body.contains("\"patches\":{"));
        assert!(body.contains("\"sounds\":[{\"unix_ms\":"));
        assert!(body.contains("\"x\":10650,\"y\":9900,\"radius\":120"));

        // Verify JSON string escaping for control characters & quotes.
        let mut s = String::new();
        push_json_str(&mut s, "a\"b\\c\nd");
        assert_eq!(s, "\"a\\\"b\\\\c\\nd\"");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
