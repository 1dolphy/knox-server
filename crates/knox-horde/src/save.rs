//! Saving and loading. Little-endian, versioned, checksummed, tied to the map it was made on.
//!
//! Everything that can influence the future is written, so a loaded simulation continues bit
//! for bit as the saved one would have. What is derived from the map (the ways to places, the
//! spatial index) is rebuilt on load, by the same code that built it the first time.
//!
//! Layout of version 1: magic, version, map signature, settings (count, then values in the
//! order of `Settings::KEYS`), scalars, ledger, last tick's counters, the horde columns, pending
//! sounds, zones, players, the host's places, the census of places, pending orders, and an
//! FNV-1a checksum of all that precedes it.

use std::sync::Arc;

use crate::{Core, Ledger, Order, Player, Poi, Settings, Sound, TickStats, World, Zone, KINDS, MAX_DYNAMIC_POIS, MAX_ORDERS, MAX_PLAYERS, MAX_POIS, MAX_SOUNDS, MAX_STATIC_POIS, MAX_ZONES, SAVE_VERSION};

const MAGIC: &[u8] = b"KNOXHORDESAVE\n";

pub(crate) fn checksum(bytes: &[u8]) -> u64 {
    let mut h = 0xCBF2_9CE4_8422_2325u64;
    for b in bytes {
        h = (h ^ *b as u64).wrapping_mul(0x0000_0100_0000_01B3);
    }
    h
}

pub(crate) struct W<'a>(pub &'a mut Vec<u8>);

impl W<'_> {
    pub fn u8(&mut self, v: u8) {
        self.0.push(v);
    }
    pub fn u16(&mut self, v: u16) {
        self.0.extend(v.to_le_bytes());
    }
    pub fn u32(&mut self, v: u32) {
        self.0.extend(v.to_le_bytes());
    }
    pub fn u64(&mut self, v: u64) {
        self.0.extend(v.to_le_bytes());
    }
    pub fn f32(&mut self, v: f32) {
        self.0.extend(v.to_bits().to_le_bytes());
    }
    pub fn f64(&mut self, v: f64) {
        self.0.extend(v.to_bits().to_le_bytes());
    }
}

pub(crate) struct R<'a> {
    pub b: &'a [u8],
    pub p: usize,
}

impl R<'_> {
    fn take<const N: usize>(&mut self) -> Result<[u8; N], String> {
        let s = self.b.get(self.p..self.p + N).ok_or("the data ends early")?;
        self.p += N;
        Ok(s.try_into().unwrap())
    }
    pub fn u8(&mut self) -> Result<u8, String> {
        Ok(self.take::<1>()?[0])
    }
    pub fn u16(&mut self) -> Result<u16, String> {
        Ok(u16::from_le_bytes(self.take()?))
    }
    pub fn u32(&mut self) -> Result<u32, String> {
        Ok(u32::from_le_bytes(self.take()?))
    }
    pub fn u64(&mut self) -> Result<u64, String> {
        Ok(u64::from_le_bytes(self.take()?))
    }
    pub fn f32(&mut self) -> Result<f32, String> {
        Ok(f32::from_bits(u32::from_le_bytes(self.take()?)))
    }
    pub fn f64(&mut self) -> Result<f64, String> {
        Ok(f64::from_bits(u64::from_le_bytes(self.take()?)))
    }
}

pub(crate) fn save(c: &Core, out: &mut Vec<u8>) {
    out.clear();
    out.extend(MAGIC);
    let mut w = W(out);
    w.u32(SAVE_VERSION);
    w.u64(c.world.signature);
    let values = c.settings.values();
    w.u32(values.len() as u32);
    for v in values {
        w.f32(v);
    }
    w.u64(c.capacity as u64);
    w.u64(c.seed);
    w.u64(c.tick);
    w.f64(c.time_s);
    w.f32(c.rain);
    w.f32(c.fog);
    w.u64(c.n as u64);
    w.u32(c.next_id);
    w.u64(c.total);
    w.f32(c.repl_acc);
    w.u64(c.sounds_dropped);
    w.u64(c.orders_dropped);
    w.u32(c.megas);
    let l = c.ledger;
    for v in [l.seeded, l.absorbed, l.replenished, l.emerged, l.refused] {
        w.u64(v);
    }
    let t = c.last;
    for v in [t.heard, t.merges, t.splits, t.blocked_moves, t.sheds, t.arrivals, t.departures, t.gave_up, t.handed, t.orders, t.displaced, t.replenished, t.welded] {
        w.u32(v);
    }
    let n = c.n;
    for col in [&c.x, &c.y, &c.hx, &c.hy, &c.tx, &c.ty, &c.timer] {
        for v in &col[..n] {
            w.f32(*v);
        }
    }
    for col in [&c.count, &c.id] {
        for v in &col[..n] {
            w.u32(*v);
        }
    }
    for k in &c.kinds[..n] {
        for v in k {
            w.u32(*v);
        }
    }
    for v in &c.stuck[..n] {
        w.u16(*v);
    }
    for col in [&c.state, &c.flags, &c.dest, &c.home, &c.origin] {
        w.0.extend(&col[..n]);
    }
    w.u32(c.nsounds as u32);
    for s in &c.sounds[..c.nsounds] {
        w.f32(s.x);
        w.f32(s.y);
        w.f32(s.radius);
    }
    w.u32(c.nzones as u32);
    for z in &c.zones[..c.nzones] {
        w.u32(z.id);
        for v in [z.x0, z.y0, z.x1, z.y1] {
            w.f32(v);
        }
        w.u8(z.mode);
        w.u32(z.pressure);
    }
    w.u32(c.nplayers as u32);
    for p in &c.players[..c.nplayers] {
        w.u32(p.id);
        w.f32(p.x);
        w.f32(p.y);
        w.u32(p.present);
        w.u32(p.cap);
        w.u32(p.budget);
    }
    for p in &c.dyn_pois {
        for v in [p.x, p.y, p.weight, p.radius] {
            w.f32(v);
        }
        w.u8(p.kind);
    }
    for v in c.poi_occ {
        w.u32(v);
    }
    w.u32(c.orders.len() as u32);
    for o in &c.orders {
        w.u32(o.player);
        w.f32(o.x);
        w.f32(o.y);
        w.u32(o.count);
        for k in o.kinds {
            w.u32(k);
        }
        w.f32(o.heading_x);
        w.f32(o.heading_y);
        w.u8(o.alerted as u8);
        w.u8(o.origin);
    }
    let sum = checksum(w.0);
    w.u64(sum);
}

pub(crate) fn load(world: Arc<World>, bytes: &[u8]) -> Result<Core, String> {
    if bytes.len() < MAGIC.len() + 12 || &bytes[..MAGIC.len()] != MAGIC {
        return Err("not a horde save".into());
    }
    let mut r = R { b: bytes, p: MAGIC.len() };
    let version = r.u32()?;
    if version != SAVE_VERSION {
        return Err(format!("save format version {version}; this build reads version {SAVE_VERSION}"));
    }
    let body = bytes.len() - 8;
    if checksum(&bytes[..body]) != u64::from_le_bytes(bytes[body..].try_into().unwrap()) {
        return Err("the save is damaged: its checksum does not match".into());
    }
    let signature = r.u64()?;
    if signature != world.signature {
        return Err("the save was made on a different map".into());
    }
    let count = r.u32()? as usize;
    if count != Settings::KEYS.len() {
        return Err(format!("the save holds {count} settings; this build has {}", Settings::KEYS.len()));
    }
    let mut values = Vec::with_capacity(count);
    for _ in 0..count {
        values.push(r.f32()?);
    }
    let settings = Settings::from_values(&values)?;
    let capacity = r.u64()? as usize;
    let seed = r.u64()?;
    if capacity > (bytes.len() / 4).max(1 << 24) {
        return Err(format!("the save claims room for {capacity} hordes"));
    }
    let mut c = Core::new(world, capacity, seed, settings);
    c.tick = r.u64()?;
    c.time_s = r.f64()?;
    c.rain = r.f32()?;
    c.fog = r.f32()?;
    let n = r.u64()? as usize;
    if n > capacity {
        return Err(format!("{n} hordes in a simulation with room for {capacity}"));
    }
    c.n = n;
    c.next_id = r.u32()?;
    c.total = r.u64()?;
    c.repl_acc = r.f32()?;
    c.sounds_dropped = r.u64()?;
    c.orders_dropped = r.u64()?;
    c.megas = r.u32()?;
    c.ledger = Ledger { seeded: r.u64()?, absorbed: r.u64()?, replenished: r.u64()?, emerged: r.u64()?, refused: r.u64()? };
    c.last = TickStats { heard: r.u32()?, merges: r.u32()?, splits: r.u32()?, blocked_moves: r.u32()?, sheds: r.u32()?, arrivals: r.u32()?, departures: r.u32()?, gave_up: r.u32()?, handed: r.u32()?, orders: r.u32()?, displaced: r.u32()?, replenished: r.u32()?, welded: r.u32()? };
    for col in [&mut c.x, &mut c.y, &mut c.hx, &mut c.hy, &mut c.tx, &mut c.ty, &mut c.timer] {
        for v in &mut col[..n] {
            *v = r.f32()?;
        }
    }
    for col in [&mut c.count, &mut c.id] {
        for v in &mut col[..n] {
            *v = r.u32()?;
        }
    }
    for k in &mut c.kinds[..n] {
        for v in k.iter_mut() {
            *v = r.u32()?;
        }
    }
    for v in &mut c.stuck[..n] {
        *v = r.u16()?;
    }
    for col in [&mut c.state, &mut c.flags, &mut c.dest, &mut c.home, &mut c.origin] {
        for v in &mut col[..n] {
            *v = r.u8()?;
        }
    }
    let _ = KINDS;
    for i in 0..n {
        c.gcode[i] = c.world.ground.cell_of(c.x[i], c.y[i]).map_or(0, |cell| c.world.walk(cell));
    }
    c.nsounds = (r.u32()? as usize).min(MAX_SOUNDS);
    for k in 0..c.nsounds {
        c.sounds[k] = Sound { x: r.f32()?, y: r.f32()?, radius: r.f32()? };
    }
    c.nzones = r.u32()? as usize;
    if c.nzones > MAX_ZONES {
        return Err(format!("{} zones", c.nzones));
    }
    for k in 0..c.nzones {
        c.zones[k] = Zone { id: r.u32()?, x0: r.f32()?, y0: r.f32()?, x1: r.f32()?, y1: r.f32()?, mode: r.u8()?, pressure: r.u32()? };
    }
    c.nplayers = r.u32()? as usize;
    if c.nplayers > MAX_PLAYERS {
        return Err(format!("{} players", c.nplayers));
    }
    for k in 0..c.nplayers {
        c.players[k] = Player { id: r.u32()?, x: r.f32()?, y: r.f32()?, present: r.u32()?, cap: r.u32()?, budget: r.u32()? };
    }
    let world = c.world.clone();
    let rb = world.net.route_bytes();
    for k in 0..MAX_DYNAMIC_POIS {
        c.dyn_pois[k] = Poi { x: r.f32()?, y: r.f32()?, weight: r.f32()?, radius: r.f32()?, kind: r.u8()? };
        if c.dyn_pois[k].weight > 0.0 {
            world.net.route(&world.ground, c.dyn_pois[k].x, c.dyn_pois[k].y, &mut c.dyn_routes[k * rb..(k + 1) * rb], |_| false);
        }
    }
    for occ in c.poi_occ.iter_mut().take(MAX_POIS) {
        *occ = r.u32()?;
    }
    let orders = r.u32()? as usize;
    if orders > MAX_ORDERS {
        return Err(format!("{orders} pending orders"));
    }
    for _ in 0..orders {
        c.orders.push(Order { player: r.u32()?, x: r.f32()?, y: r.f32()?, count: r.u32()?, kinds: [r.u32()?, r.u32()?, r.u32()?, r.u32()?], heading_x: r.f32()?, heading_y: r.f32()?, alerted: r.u8()? != 0, origin: r.u8()? });
    }
    if r.p != body {
        return Err(format!("{} bytes of the save were not understood", body - r.p));
    }
    // a save that passes its checksum can still have been written by a faulty build
    for i in 0..n {
        let places_ok = |j: u8| j == crate::NO_POI || (j as usize) < MAX_STATIC_POIS + MAX_DYNAMIC_POIS;
        if !places_ok(c.dest[i]) || !places_ok(c.home[i]) || !(c.x[i].is_finite() && c.y[i].is_finite()) {
            return Err(format!("horde {i} of the save is not valid"));
        }
    }
    Ok(c)
}
