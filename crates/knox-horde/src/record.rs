//! Recording and replaying inputs. A recording is a save of the starting state followed by
//! every call that reached the simulation, in order. Playing it back makes the same calls, so
//! the same state results: the proof that a server could own the simulation and that a bug
//! report can carry its own reproduction.
//!
//! The buffer is reserved when recording starts, so recording does not allocate during ticks;
//! when it is full the recording stops and says it is incomplete.

use std::sync::Arc;

use crate::save::{R, W};
use crate::{Player, Settings, Sim, Sound, World, KINDS};

const MAGIC: &[u8] = b"KNOXHORDEREC\n";

#[derive(Default)]
pub(crate) struct Recorder {
    on: bool,
    complete: bool,
    max: usize,
    buf: Vec<u8>,
}

impl Recorder {
    pub fn start(&mut self, save: Vec<u8>, max_bytes: usize) {
        let mut buf = Vec::with_capacity(MAGIC.len() + 8 + save.len() + max_bytes);
        buf.extend(MAGIC);
        buf.extend((save.len() as u64).to_le_bytes());
        buf.extend(save);
        self.max = buf.len() + max_bytes;
        self.buf = buf;
        self.on = true;
        self.complete = true;
    }

    pub fn bytes(&self) -> (&[u8], bool) {
        (&self.buf, self.complete)
    }

    #[inline]
    fn event(&mut self, tag: u8, size: usize, write: impl FnOnce(&mut W)) {
        if !self.on {
            return;
        }
        if self.buf.len() + 1 + size > self.max {
            self.on = false;
            self.complete = false;
            return;
        }
        self.buf.push(tag);
        write(&mut W(&mut self.buf));
    }

    pub fn step(&mut self) {
        self.event(1, 0, |_| {});
    }
    pub fn sound(&mut self, s: Sound) {
        self.event(2, 12, |w| {
            w.f32(s.x);
            w.f32(s.y);
            w.f32(s.radius);
        });
    }
    pub fn absorb(&mut self, x: f32, y: f32, kinds: [u32; KINDS]) {
        self.event(3, 8 + 4 * KINDS, |w| {
            w.f32(x);
            w.f32(y);
            for k in kinds {
                w.u32(k);
            }
        });
    }
    pub fn time(&mut self, day: u32, hour: f32) {
        self.event(4, 8, |w| {
            w.u32(day);
            w.f32(hour);
        });
    }
    pub fn weather(&mut self, rain: f32, fog: f32) {
        self.event(5, 8, |w| {
            w.f32(rain);
            w.f32(fog);
        });
    }
    pub fn settings(&mut self, s: &Settings) {
        self.event(6, 4 * Settings::KEYS.len(), |w| {
            for v in s.values() {
                w.f32(v);
            }
        });
    }
    pub fn player(&mut self, p: &Player) {
        self.event(7, 24, |w| {
            w.u32(p.id);
            w.f32(p.x);
            w.f32(p.y);
            w.u32(p.present);
            w.u32(p.cap);
            w.u32(p.budget);
        });
    }
    pub fn player_remove(&mut self, id: u32) {
        self.event(8, 4, |w| w.u32(id));
    }
    pub fn zone(&mut self, id: u32, x0: f32, y0: f32, x1: f32, y1: f32, mode: u8) {
        self.event(9, 21, |w| {
            w.u32(id);
            for v in [x0, y0, x1, y1] {
                w.f32(v);
            }
            w.u8(mode);
        });
    }
    pub fn zone_remove(&mut self, id: u32) {
        self.event(10, 4, |w| w.u32(id));
    }
    pub fn poi_add(&mut self, x: f32, y: f32, weight: f32, radius: f32, kind: u8) {
        self.event(11, 17, |w| {
            for v in [x, y, weight, radius] {
                w.f32(v);
            }
            w.u8(kind);
        });
    }
    pub fn poi_remove(&mut self, index: u8) {
        self.event(12, 1, |w| w.u8(index));
    }
    pub fn seed_population(&mut self, total: u64, mix: [f32; KINDS]) {
        self.event(13, 8 + 4 * KINDS, |w| {
            w.u64(total);
            for m in mix {
                w.f32(m);
            }
        });
    }
    pub fn emerge(&mut self, x: f32, y: f32, radius: f32) {
        self.event(14, 12, |w| {
            w.f32(x);
            w.f32(y);
            w.f32(radius);
        });
    }
    pub fn dispatch(&mut self, x: f32, y: f32, radius: f32, place: u8) {
        self.event(15, 13, |w| {
            w.f32(x);
            w.f32(y);
            w.f32(radius);
            w.u8(place);
        });
    }
}

pub(crate) fn replay(world: Arc<World>, rec: &[u8], mut each_tick: impl FnMut(&Sim)) -> Result<Sim, String> {
    if rec.len() < MAGIC.len() + 8 || &rec[..MAGIC.len()] != MAGIC {
        return Err("not a horde recording".into());
    }
    let mut r = R { b: rec, p: MAGIC.len() };
    let len = r.u64()? as usize;
    let save = rec.get(r.p..r.p + len).ok_or("the recording's starting state is cut short")?;
    r.p += len;
    let mut sim = Sim::load(world, save)?;
    let mut scratch = Vec::new();
    while r.p < rec.len() {
        match r.u8()? {
            1 => {
                sim.step();
                each_tick(&sim);
            }
            2 => {
                sim.hear(Sound { x: r.f32()?, y: r.f32()?, radius: r.f32()? });
            }
            3 => {
                let (x, y) = (r.f32()?, r.f32()?);
                let mut k = [0u32; KINDS];
                for v in &mut k {
                    *v = r.u32()?;
                }
                sim.absorb_kinds(x, y, k);
            }
            4 => {
                let (day, hour) = (r.u32()?, r.f32()?);
                sim.set_time(day, hour);
            }
            5 => {
                let (rain, fog) = (r.f32()?, r.f32()?);
                sim.set_weather(rain, fog);
            }
            6 => {
                let mut v = Vec::with_capacity(Settings::KEYS.len());
                for _ in 0..Settings::KEYS.len() {
                    v.push(r.f32()?);
                }
                sim.set_settings(Settings::from_values(&v)?)?;
            }
            7 => {
                sim.player_set(Player { id: r.u32()?, x: r.f32()?, y: r.f32()?, present: r.u32()?, cap: r.u32()?, budget: r.u32()? });
            }
            8 => {
                let id = r.u32()?;
                sim.player_remove(id);
            }
            9 => {
                let (id, x0, y0, x1, y1, mode) = (r.u32()?, r.f32()?, r.f32()?, r.f32()?, r.f32()?, r.u8()?);
                let _ = sim.zone_set(id, x0, y0, x1, y1, mode);
            }
            10 => {
                let id = r.u32()?;
                sim.zone_remove(id);
            }
            11 => {
                let (x, y, weight, radius, kind) = (r.f32()?, r.f32()?, r.f32()?, r.f32()?, r.u8()?);
                sim.poi_add(x, y, weight, radius, kind);
            }
            12 => {
                let index = r.u8()?;
                sim.poi_remove(index);
            }
            13 => {
                let total = r.u64()?;
                let mut m = [0f32; KINDS];
                for v in &mut m {
                    *v = r.f32()?;
                }
                sim.seed_population(total, m);
            }
            14 => {
                let (x, y, radius) = (r.f32()?, r.f32()?, r.f32()?);
                scratch.clear();
                sim.emerge(x, y, radius, &mut scratch);
            }
            15 => {
                let (x, y, radius, place) = (r.f32()?, r.f32()?, r.f32()?, r.u8()?);
                sim.dispatch(x, y, radius, place);
            }
            other => return Err(format!("unknown event {other} in the recording")),
        }
    }
    Ok(sim)
}
