//! The map-wide horde tier, stepped on its own thread while the 60 Hz ticks go on.
//!
//! `knox-horde` moves at 10 Hz (`horde_stride` ticks per step) and most of its step is serial
//! (merging, the hand-over sweep). Run inside one tick, that step is the tick's p99 spike. Here a
//! step is *launched* on a stride tick and its result *taken* on the next stride tick: the step
//! overlaps the ticks between and its orders arrive one stride later.
//!
//! Determinism does not depend on thread timing:
//! - between `launch` and `take` nothing but this thread touches the horde state (every other
//!   access waits for the step to finish first);
//! - while a step is pending, sounds are buffered here and offered in their original order at
//!   `take`, before the next step. Whether a sound is buffered depends only on `pending`, which
//!   the tick schedule sets, never on whether the worker has already finished.
//!
//! With `background == false` the step runs inside `launch` on the calling thread; the results
//! are identical.

use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;

use knox_horde::{MegaInfo, Sim as HordeSim, Sound as HordeSound, TickStats};

/// Mega-horde warnings cached for the network side.
pub const MEGA_CACHE: usize = 8;

/// Sounds kept while a step is pending (the horde tier itself keeps 64 per step).
pub const SOUND_BUFFER: usize = 256;

#[derive(Default)]
struct Ctl {
    go: bool,
    quit: bool,
    stats: TickStats,
    /// Serialise the horde state into `snap_buf` before stepping (set with `go`).
    snap: bool,
    /// `snap_buf` holds the state as it was at the launch that asked for it.
    snap_done: bool,
}

struct Shared {
    sim: Mutex<HordeSim>,
    snap_buf: Mutex<Vec<u8>>,
    ctl: Mutex<Ctl>,
    cv: Condvar,
}

pub struct HordeTier {
    shared: Arc<Shared>,
    worker: Option<JoinHandle<()>>,
    /// A step was launched and its result not yet taken (set by the schedule only).
    pending: bool,
    sounds: Vec<HordeSound>,
    /// Sounds lost because the buffer was full while a step was pending.
    pub sounds_dropped: u64,
    megas: [MegaInfo; MEGA_CACHE],
    nmegas: usize,
    counts: (u32, u64),
    snap_requested: bool,
    /// Set by the launch that took a snapshot; cleared by `take_snapshot_launch`.
    snap_launched: bool,
}

impl HordeTier {
    pub fn new(sim: HordeSim, background: bool) -> Self {
        let shared = Arc::new(Shared {
            sim: Mutex::new(sim),
            snap_buf: Mutex::new(Vec::new()),
            ctl: Mutex::new(Ctl::default()),
            cv: Condvar::new(),
        });
        let worker = background.then(|| {
            let sh = Arc::clone(&shared);
            std::thread::Builder::new()
                .name("knox-horde-tier".into())
                .spawn(move || worker_loop(&sh))
                .expect("failed to spawn the horde-tier thread")
        });
        Self {
            shared,
            worker,
            pending: false,
            sounds: Vec::with_capacity(SOUND_BUFFER),
            sounds_dropped: 0,
            megas: [MegaInfo::default(); MEGA_CACHE],
            nmegas: 0,
            counts: (0, 0),
            snap_requested: false,
            snap_launched: false,
        }
    }

    fn wait_idle(&self) {
        let mut c = self.shared.ctl.lock().expect("horde ctl");
        while c.go {
            c = self.shared.cv.wait(c).expect("horde ctl");
        }
    }

    /// Read access; waits for a running step to finish. Buffered sounds are not in it yet.
    pub fn view(&self) -> MutexGuard<'_, HordeSim> {
        self.wait_idle();
        self.shared.sim.lock().expect("horde sim")
    }

    /// Write access; waits for a running step to finish.
    pub fn get_mut(&mut self) -> MutexGuard<'_, HordeSim> {
        self.view()
    }

    /// Offers a sound to the next step (buffered while one is pending).
    pub fn hear(&mut self, s: HordeSound) {
        if self.pending {
            if self.sounds.len() < self.sounds.capacity() {
                self.sounds.push(s);
            } else {
                self.sounds_dropped += 1;
            }
        } else {
            let _ = self.get_mut().hear(s);
        }
    }

    /// Sounds held for the next step.
    #[inline]
    pub fn buffered_sounds(&self) -> usize {
        self.sounds.len()
    }

    #[inline]
    pub fn pending(&self) -> bool {
        self.pending
    }

    /// Finishes the pending step (waiting if needed), offers the buffered sounds, and returns
    /// the step's counters (zero when nothing was pending).
    pub fn take(&mut self) -> TickStats {
        if !self.pending {
            return TickStats::default();
        }
        self.wait_idle();
        let stats = self.shared.ctl.lock().expect("horde ctl").stats;
        let mut sim = self.shared.sim.lock().expect("horde sim");
        for s in self.sounds.drain(..) {
            let _ = sim.hear(s);
        }
        drop(sim);
        self.pending = false;
        stats
    }

    /// Horde count and horde zombies as of the last launch (for per-tick metrics).
    #[inline]
    pub fn counts(&self) -> (u32, u64) {
        self.counts
    }

    /// The mega-hordes as of the last launch (the network side reads these, so packing never
    /// waits for a running step). Same contract as `knox_horde::Sim::megas`.
    pub fn megas(&self, out: &mut [MegaInfo]) -> usize {
        let n = self.nmegas.min(MEGA_CACHE);
        let k = n.min(out.len());
        out[..k].copy_from_slice(&self.megas[..k]);
        self.nmegas
    }

    /// Counters of a finished step whose result has not been taken (zero when none is pending).
    pub fn pending_stats(&self) -> TickStats {
        if !self.pending {
            return TickStats::default();
        }
        self.wait_idle();
        self.shared.ctl.lock().expect("horde ctl").stats
    }

    /// Zombies a finished, not yet taken step has handed over: they left the horde tier and
    /// are not active yet (they become active at `take`). Zero when nothing is pending.
    pub fn in_transit_by_kind(&self) -> [u64; knox_horde::KINDS] {
        let mut out = [0u64; knox_horde::KINDS];
        if self.pending {
            let sim = self.view();
            for o in sim.orders() {
                for (k, v) in o.kinds.iter().enumerate() {
                    out[k] += *v as u64;
                }
            }
        }
        out
    }

    /// Digest of the schedule state (pending flag and buffered sounds) for `state_hash`.
    pub fn schedule_hash(&self) -> u64 {
        let mut h = knox_world::math::mix64(self.pending as u64 ^ ((self.sounds.len() as u64) << 8));
        for s in &self.sounds {
            h = knox_world::math::mix64(h ^ s.x.to_bits() as u64 ^ ((s.y.to_bits() as u64) << 32) ^ (s.radius.to_bits() as u64).rotate_left(17));
        }
        h
    }

    /// Starts one step of the horde tier.
    pub fn launch(&mut self) {
        debug_assert!(!self.pending, "take the previous step first");
        {
            let sim = self.shared.sim.lock().expect("horde sim");
            self.nmegas = sim.megas(&mut self.megas);
            self.counts = (sim.hordes() as u32, sim.zombies());
        }
        self.pending = true;
        let snap = core::mem::take(&mut self.snap_requested);
        self.snap_launched = snap;
        if self.worker.is_some() {
            let mut c = self.shared.ctl.lock().expect("horde ctl");
            c.snap = snap;
            c.snap_done = false;
            c.go = true;
            drop(c);
            self.shared.cv.notify_all();
        } else {
            let mut sim = self.shared.sim.lock().expect("horde sim");
            if snap {
                let mut buf = self.shared.snap_buf.lock().expect("horde snap");
                buf.clear();
                sim.save(&mut buf);
            }
            let stats = sim.step();
            drop(sim);
            let mut c = self.shared.ctl.lock().expect("horde ctl");
            c.stats = stats;
            c.snap_done = snap;
        }
    }

    /// Asks the next `launch` to serialise the horde state (as it is at that launch) on the
    /// horde-tier thread before stepping. The tick thread then captures only the rest of the
    /// world at the end of that tick; see `knox_save::ZeroStallSaver`.
    pub fn request_snapshot(&mut self) {
        self.snap_requested = true;
    }

    /// True once, right after the stride tick whose launch took the snapshot.
    pub fn take_snapshot_launch(&mut self) -> bool {
        core::mem::take(&mut self.snap_launched)
    }

    /// The serialised horde state, once the tier thread has written it (non-blocking). The
    /// buffer is swapped with `spare` (no copy); returns `None` if it is not ready yet.
    pub fn take_snapshot_bytes(&mut self, spare: Vec<u8>) -> Result<Vec<u8>, Vec<u8>> {
        let mut c = self.shared.ctl.lock().expect("horde ctl");
        if !c.snap_done {
            return Err(spare);
        }
        c.snap_done = false;
        drop(c);
        let mut buf = self.shared.snap_buf.lock().expect("horde snap");
        Ok(core::mem::replace(&mut *buf, spare))
    }

    /// Schedule state for a snapshot taken at a launch (`request_snapshot`): the horde state
    /// saved with it is the one the step started from, so loading it launches that step again.
    pub fn encode_launch_state(&self, out: &mut Vec<u8>) {
        out.push(2);
        out.extend_from_slice(&[0u8; 13 * 4]);
        out.extend_from_slice(&(self.sounds.len() as u32).to_le_bytes());
        for s in &self.sounds {
            for v in [s.x, s.y, s.radius] {
                out.extend_from_slice(&v.to_le_bytes());
            }
        }
        out.extend_from_slice(&self.sounds_dropped.to_le_bytes());
        out.extend_from_slice(&self.counts.0.to_le_bytes());
        out.extend_from_slice(&self.counts.1.to_le_bytes());
    }

    /// Replaces the horde state (snapshot load). Nothing may be pending.
    pub fn replace(&mut self, sim: HordeSim) {
        self.wait_idle();
        *self.shared.sim.lock().expect("horde sim") = sim;
        self.nmegas = self.shared.sim.lock().expect("horde sim").megas(&mut self.megas);
    }

    /// Schedule state for a snapshot: whether a step is pending and the sounds buffered for
    /// the next one. Waits for a running step first, so the horde state it pairs with is final.
    pub fn encode_state(&self, out: &mut Vec<u8>) {
        self.wait_idle();
        let stats = self.shared.ctl.lock().expect("horde ctl").stats;
        out.push(self.pending as u8);
        for v in stats_fields(&stats) {
            out.extend_from_slice(&v.to_le_bytes());
        }
        out.extend_from_slice(&(self.sounds.len() as u32).to_le_bytes());
        for s in &self.sounds {
            for v in [s.x, s.y, s.radius] {
                out.extend_from_slice(&v.to_le_bytes());
            }
        }
        out.extend_from_slice(&self.sounds_dropped.to_le_bytes());
        out.extend_from_slice(&self.counts.0.to_le_bytes());
        out.extend_from_slice(&self.counts.1.to_le_bytes());
    }

    /// Reads `encode_state` output. Returns the bytes consumed.
    pub fn decode_state(&mut self, b: &[u8]) -> Result<usize, String> {
        self.wait_idle();
        let need = |n: usize| if b.len() < n { Err("truncated horde-tier section".to_string()) } else { Ok(()) };
        let u32_at = |p: usize| u32::from_le_bytes([b[p], b[p + 1], b[p + 2], b[p + 3]]);
        need(1 + 13 * 4 + 4)?;
        let pending = b[0] != 0;
        let mut p = 1;
        let mut f = [0u32; 13];
        for v in &mut f {
            *v = u32_at(p);
            p += 4;
        }
        let n = u32_at(p) as usize;
        p += 4;
        if n > SOUND_BUFFER {
            return Err(format!("{n} buffered horde sounds, at most {SOUND_BUFFER}"));
        }
        need(p + n * 12 + 8 + 12)?;
        self.sounds.clear();
        for _ in 0..n {
            let rd = |q: usize| f32::from_le_bytes([b[q], b[q + 1], b[q + 2], b[q + 3]]);
            self.sounds.push(HordeSound { x: rd(p), y: rd(p + 4), radius: rd(p + 8) });
            p += 12;
        }
        self.sounds_dropped = u64::from_le_bytes(b[p..p + 8].try_into().expect("8 bytes"));
        p += 8;
        self.counts = (u32_at(p), u64::from_le_bytes(b[p + 4..p + 12].try_into().expect("8 bytes")));
        p += 12;
        self.shared.ctl.lock().expect("horde ctl").stats = stats_from(f);
        if b[0] == 2 {
            // Saved at a launch: the horde state is the step's starting point; run it again.
            self.pending = false;
            let counts = self.counts;
            self.launch();
            self.counts = counts;
            self.snap_launched = false;
        } else {
            self.pending = pending;
            self.nmegas = self.shared.sim.lock().expect("horde sim").megas(&mut self.megas);
        }
        Ok(p)
    }
}

fn stats_fields(t: &TickStats) -> [u32; 13] {
    [
        t.heard,
        t.merges,
        t.splits,
        t.blocked_moves,
        t.sheds,
        t.arrivals,
        t.departures,
        t.gave_up,
        t.handed,
        t.orders,
        t.displaced,
        t.replenished,
        t.welded,
    ]
}

fn stats_from(f: [u32; 13]) -> TickStats {
    TickStats {
        heard: f[0],
        merges: f[1],
        splits: f[2],
        blocked_moves: f[3],
        sheds: f[4],
        arrivals: f[5],
        departures: f[6],
        gave_up: f[7],
        handed: f[8],
        orders: f[9],
        displaced: f[10],
        replenished: f[11],
        welded: f[12],
    }
}

fn worker_loop(sh: &Shared) {
    loop {
        {
            let mut c = sh.ctl.lock().expect("horde ctl");
            while !c.go && !c.quit {
                c = sh.cv.wait(c).expect("horde ctl");
            }
            if c.quit {
                return;
            }
        }
        let snap = sh.ctl.lock().expect("horde ctl").snap;
        let mut sim = sh.sim.lock().expect("horde sim");
        if snap {
            let mut buf = sh.snap_buf.lock().expect("horde snap");
            buf.clear();
            sim.save(&mut buf);
            drop(buf);
            let mut c = sh.ctl.lock().expect("horde ctl");
            c.snap = false;
            c.snap_done = true;
        }
        let stats = sim.step();
        drop(sim);
        let mut c = sh.ctl.lock().expect("horde ctl");
        c.stats = stats;
        c.go = false;
        drop(c);
        sh.cv.notify_all();
    }
}

impl Drop for HordeTier {
    fn drop(&mut self) {
        if let Some(h) = self.worker.take() {
            self.wait_idle();
            self.shared.ctl.lock().expect("horde ctl").quit = true;
            self.shared.cv.notify_all();
            let _ = h.join();
        }
    }
}
