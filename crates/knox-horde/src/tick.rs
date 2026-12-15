//! One tick, in three parts: [`Core::begin`] (index, hearing), the per-horde part
//! ([`Core::compute`] then [`Core::apply`], which may be shared among threads because each
//! horde's result depends on nothing another horde does in the same tick), and [`Core::end`]
//! (merging, mega-hordes, splitting, newcomers, the census of places, hand-over to players).

use crate::ground;
use crate::world::{nibble, GOAL, NO_POI, UNREACHABLE};
use crate::{split_kinds, unit24, Core, TickCache, TickStats, FLAG_MEGA, FLAG_SHED, HOLD, IDLE, INVESTIGATE, KINDS, MAX_ORDERS, MAX_POIS, MIGRATE, M_ENTRY, M_NOSPAWN, M_PLAYER, M_SIEGE, ROAM, SIEGE, ZONE_BESIEGE, ZONE_NO_ENTRY, ZONE_NO_SPAWN};

/// What the per-horde part of a tick may change about a horde.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct H {
    pub x: f32,
    pub y: f32,
    pub hx: f32,
    pub hy: f32,
    pub tx: f32,
    pub ty: f32,
    pub timer: f32,
    pub stuck: u16,
    pub state: u8,
    pub flags: u8,
    pub dest: u8,
    pub home: u8,
    /// The ground under it, see `Core::gcode`.
    pub gc: u8,
    /// Which of the above differ from before: see `CH_*`. A horde that stood still is not
    /// written back at all.
    pub changed: u8,
}

const CH_POS: u8 = 1; // x, y, hx, hy, gc
const CH_META: u8 = 2; // everything else
const CH_TIMER: u8 = 4; // the timer alone

/// Counters the per-horde part adds up; summed across threads, so only sums.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Tally {
    pub blocked: u32,
    pub arrivals: u32,
    pub departures: u32,
    pub gave_up: u32,
}

impl Tally {
    pub fn add(&mut self, o: &Tally) {
        self.blocked += o.blocked;
        self.arrivals += o.arrivals;
        self.departures += o.departures;
        self.gave_up += o.gave_up;
    }
}

// the wanted heading, then 45 and 90 degrees to either side
const TURNS: [(f32, f32); 5] = [(1.0, 0.0), (0.707_106_77, 0.707_106_77), (0.707_106_77, -0.707_106_77), (0.0, 1.0), (0.0, -1.0)];

impl Core {
    pub(crate) fn index(&mut self) {
        self.bucket_fill.fill(0);
        for i in 0..self.n {
            let b = self.bucket_of(self.x[i], self.y[i]);
            self.bucket_fill[b] += 1;
        }
        let mut at = 0u32;
        for b in 0..self.bw * self.bh {
            self.bucket_start[b] = at;
            at += self.bucket_fill[b];
            self.bucket_fill[b] = 0;
        }
        self.bucket_start[self.bw * self.bh] = at;
        for i in 0..self.n {
            let b = self.bucket_of(self.x[i], self.y[i]);
            self.order[(self.bucket_start[b] + self.bucket_fill[b]) as usize] = i as u32;
            self.bucket_fill[b] += 1;
        }
    }

    /// The buckets a rectangle grown by `margin` touches: inclusive ranges.
    fn buckets(&self, x0: f32, y0: f32, x1: f32, y1: f32, margin: f32) -> (usize, usize, usize, usize) {
        let g = &self.world.ground;
        let bx = |x: f32| (((x - g.x0 as f32) / self.bucket).floor() as isize).clamp(0, self.bw as isize - 1) as usize;
        let by = |y: f32| (((y - g.y0 as f32) / self.bucket).floor() as isize).clamp(0, self.bh as isize - 1) as usize;
        (bx(x0 - margin), bx(x1 + margin), by(y0 - margin), by(y1 + margin))
    }

    /// Marks which buckets a zone or a player concerns, so that the rest need no test at all.
    fn rebuild_masks(&mut self) {
        self.mask.fill(0);
        self.coarse = [0; 64];
        let s = self.settings;
        let (bw, bh) = (self.bw, self.bh);
        // every coarse cell any part of these buckets lies in, and one more on each side so
        // that rounding at a cell's edge can never look at an unmarked neighbour
        let glance = |coarse: &mut [u64; 64], bx0: usize, bx1: usize, by0: usize, by1: usize| {
            let (cy0, cy1) = ((by0 * 64 / bh).saturating_sub(1), ((((by1 + 1) * 64 - 1) / bh) + 1).min(63));
            for row in coarse.iter_mut().take(cy1 + 1).skip(cy0) {
                for cx in (bx0 * 64 / bw).saturating_sub(1)..=((((bx1 + 1) * 64 - 1) / bw) + 1).min(63) {
                    *row |= 1 << cx;
                }
            }
        };
        let mut besieged = false;
        for k in 0..self.nzones {
            let z = self.zones[k];
            for (bit, mode, margin) in [(M_ENTRY, ZONE_NO_ENTRY, 0.0), (M_NOSPAWN, ZONE_NO_SPAWN, 0.0), (M_SIEGE, ZONE_BESIEGE, s.siege_radius)] {
                if z.mode & mode == 0 {
                    continue;
                }
                besieged |= mode == ZONE_BESIEGE;
                let (bx0, bx1, by0, by1) = self.buckets(z.x0, z.y0, z.x1, z.y1, margin);
                glance(&mut self.coarse, bx0, bx1, by0, by1);
                for by in by0..=by1 {
                    for b in &mut self.mask[by * self.bw + bx0..=by * self.bw + bx1] {
                        *b |= bit;
                    }
                }
            }
        }
        for &b in &self.p_touched {
            self.p_bucket_head[b as usize] = u32::MAX;
        }
        self.p_touched.clear();
        for k in 0..self.nplayers {
            let p = self.players[k];
            let pb = self.bucket_of(p.x, p.y);
            if self.p_bucket_head[pb] == u32::MAX {
                self.p_touched.push(pb as u32);
            }
            self.p_next[k] = self.p_bucket_head[pb];
            self.p_bucket_head[pb] = k as u32;
            let rad = if p.budget > 0 {
                s.spawn_max.max(s.spawn_min)
            } else {
                s.spawn_min
            };
            let (bx0, bx1, by0, by1) = self.buckets(p.x, p.y, p.x, p.y, rad + 2.0);
            glance(&mut self.coarse, bx0, bx1, by0, by1);
            for by in by0..=by1 {
                for b in &mut self.mask[by * self.bw + bx0..=by * self.bw + bx1] {
                    *b |= M_PLAYER;
                }
            }
        }
        let night = self.night();
        let lively = 1.0 + (s.night_activity - 1.0) * night;
        for j in 0..MAX_POIS {
            self.poi_fill[j] = match self.poi(j as u8) {
                Some(p) => self.poi_occ[j] as f32 / self.poi_capacity(&p),
                None => 0.0,
            };
        }
        self.tc = TickCache {
            inv_coarse_x: 64.0 / (self.bw as f32 * self.bucket),
            inv_coarse_y: 64.0 / (self.bh as f32 * self.bucket),
            inv_bucket: 1.0 / self.bucket,
            key: self.tick_key(),
            restless: s.restlessness * lively,
            settle: s.restlessness / lively,
            roam_speed: s.roam_speed * (1.0 + (s.night_speed - 1.0) * night),
            migrate_p: s.migrate_chance_per_hour * lively * s.dt / 3600.0,
            hear: 1.0 - s.rain_mask * self.rain,
            siege_p: if besieged { s.siege_chance_per_minute * s.dt / 60.0 } else { 0.0 },
            spawn_min2: s.spawn_min * s.spawn_min,
        };
    }

    /// The serial start of a tick: marks, index, hearing.
    pub(crate) fn begin(&mut self) -> TickStats {
        let mut stats = TickStats::default();
        self.rec.step();
        self.orders.clear();
        self.rebuild_masks();
        self.index();
        let (p, g) = (self.settings, &self.world.ground);
        let (gx0, gy0) = (g.x0 as f32, g.y0 as f32);
        // each sound reaches the hordes in the buckets its radius covers
        for s in 0..self.nsounds {
            let snd = self.sounds[s];
            let clampx = |v: f32| ((v / self.bucket).floor() as isize).clamp(0, self.bw as isize - 1) as usize;
            let clampy = |v: f32| ((v / self.bucket).floor() as isize).clamp(0, self.bh as isize - 1) as usize;
            let (x0, x1) = (clampx(snd.x - snd.radius - gx0), clampx(snd.x + snd.radius - gx0));
            let (y0, y1) = (clampy(snd.y - snd.radius - gy0), clampy(snd.y + snd.radius - gy0));
            for by in y0..=y1 {
                for bx in x0..=x1 {
                    let b = by * self.bw + bx;
                    for k in self.bucket_start[b]..self.bucket_start[b + 1] {
                        let i = self.order[k as usize] as usize;
                        let (dx, dy) = (snd.x - self.x[i], snd.y - self.y[i]);
                        let d2 = dx * dx + dy * dy;
                        if d2 > snd.radius * snd.radius || self.flags[i] & FLAG_MEGA != 0 {
                            continue;
                        }
                        let db = self.world.terrain.occlusion(snd.x, snd.y, self.x[i], self.y[i]) * p.db_per_built_cell;
                        // radius * 10^(-dB/20), as a power of two
                        let reach = snd.radius * self.tc.hear * crate::math::exp2(-db * 0.166_096_4);
                        // certain inside half the reach, falling to never at the full reach
                        if d2.sqrt() < reach * (0.5 + 0.5 * Core::rnd(self.base(self.id[i]), 100 + s as u64)) {
                            self.state[i] = INVESTIGATE;
                            self.tx[i] = snd.x;
                            self.ty[i] = snd.y;
                            self.timer[i] = p.linger;
                            self.stuck[i] = 0;
                            stats.heard += 1;
                        }
                    }
                }
            }
        }
        self.nsounds = 0;
        stats
    }

    /// One whole tick on the calling thread.
    pub(crate) fn step_serial(&mut self) -> TickStats {
        let stats = self.begin();
        let mut tally = Tally::default();
        for i in 0..self.n {
            let h = self.compute(i, &mut tally);
            self.apply(i, &h);
        }
        self.end(stats, tally)
    }

    #[inline]
    pub(crate) fn apply(&mut self, i: usize, h: &H) {
        if h.changed & CH_POS != 0 {
            self.x[i] = h.x;
            self.y[i] = h.y;
            self.hx[i] = h.hx;
            self.hy[i] = h.hy;
            self.gcode[i] = h.gc;
        }
        if h.changed & CH_META != 0 {
            self.tx[i] = h.tx;
            self.ty[i] = h.ty;
            self.timer[i] = h.timer;
            self.stuck[i] = h.stuck;
            self.state[i] = h.state;
            self.flags[i] = h.flags;
            self.dest[i] = h.dest;
            self.home[i] = h.home;
        } else if h.changed & CH_TIMER != 0 {
            self.timer[i] = h.timer;
        }
    }

    /// How full a place is: 1 at capacity.
    #[inline]
    fn fill(&self, j: u8) -> f32 {
        if (j as usize) < MAX_POIS { self.poi_fill[j as usize] } else { 0.0 }
    }

    /// Seconds a horde stays at a place: fixed per horde and visit.
    #[inline]
    fn stay(&self, base: u64) -> f32 {
        let s = &self.settings;
        (s.stay_min_hours + (s.stay_max_hours - s.stay_min_hours).max(0.0) * Core::rnd(base, 11)) * 3600.0
    }

    /// Draws a destination: a place in use, not `not`, weighted by its pull, by how lively and
    /// not yet full it is, and by whether it is a sensible distance away. `on_road`, if given,
    /// restricts the draw to places that can be reached from that road patch.
    fn pick_dest(&self, x: f32, y: f32, not: u8, far: f32, base: u64, on_road: Option<usize>) -> u8 {
        let s = &self.settings;
        let mut w = [0f32; MAX_POIS];
        let mut total = 0.0;
        for j in 0..MAX_POIS as u8 {
            let Some(p) = self.poi(j) else { continue };
            if j == not || on_road.is_some_and(|r| nibble(self.route(j), r) == UNREACHABLE) {
                continue;
            }
            let d = crate::math::length(p.x - x, p.y - y);
            let band = if d < s.dest_min {
                0.15
            } else if d <= s.dest_max * far {
                1.0
            } else {
                0.15 * s.dest_max * far / d
            };
            let fill = self.fill(j);
            // liveliest at three quarters full; a full place draws little
            let lively = if fill < 0.75 { 0.4 + 0.8 * fill } else if fill < 1.0 { 1.0 - (fill - 0.75) * 3.4 } else { 0.15 / fill };
            w[j as usize] = p.weight * band * lively;
            total += w[j as usize];
        }
        if total <= 0.0 {
            return NO_POI;
        }
        let mut r = Core::rnd(base, 8) * total;
        let mut last = NO_POI;
        for (j, &wj) in w.iter().enumerate() {
            if wj > 0.0 {
                last = j as u8;
                r -= wj;
                if r < 0.0 {
                    break;
                }
            }
        }
        last
    }

    fn depart(&self, h: &mut H, base: u64, tally: &mut Tally) -> bool {
        let far = if h.flags & FLAG_MEGA != 0 { 3.0 } else { 1.0 };
        let j = self.pick_dest(h.x, h.y, h.home, far, base, None);
        if j == NO_POI {
            return false;
        }
        h.dest = j;
        h.home = NO_POI;
        h.state = MIGRATE;
        h.stuck = 0;
        h.tx = f32::NAN; // no next step worked out yet
        if h.flags & FLAG_MEGA == 0 && Core::rnd(base, 12) < self.settings.shed_chance {
            h.flags |= FLAG_SHED;
        }
        tally.departures += 1;
        true
    }

    /// Whether a horde in ground patch `from` (of ground code `code`) at `(ox, oy)` may be at
    /// `(nx, ny)` next: if so, the ground code of where it would be.
    #[inline]
    fn free(&self, from: usize, code: u8, ox: f32, oy: f32, nx: f32, ny: f32) -> Option<u8> {
        let g = &self.world.ground;
        let to = g.cell_of(nx, ny)?;
        let mut code = code;
        if to != from {
            if !self.world.step_ok(from, to) {
                return None;
            }
            code = self.world.walk(to);
        }
        // zones and players: a glance at 64 x 64 bits says "none near" for most of the map
        let (cx, cy) = ((((nx - g.x0 as f32) * self.tc.inv_coarse_x) as usize).min(63), (((ny - g.y0 as f32) * self.tc.inv_coarse_y) as usize).min(63));
        if self.coarse[cy] >> cx & 1 != 0 {
            let m = self.mask[self.bucket_of(nx, ny)];
            if m & (M_ENTRY | M_PLAYER) != 0 && !self.free_of_zones_and_players(ox, oy, nx, ny, m) {
                return None;
            }
        }
        Some(code)
    }

    #[inline(never)]
    fn free_of_zones_and_players(&self, ox: f32, oy: f32, nx: f32, ny: f32, m: u8) -> bool {
        if m & M_ENTRY != 0 && self.in_zone(nx, ny, ZONE_NO_ENTRY) {
            return false;
        }
        if m & M_PLAYER != 0 {
            // never nearer to a player than the spawn ring, unless it is moving away from them
            let (bx0, bx1, by0, by1) = self.buckets(nx, ny, nx, ny, self.settings.spawn_min + 2.0);
            for by in by0..=by1 {
                for bx in bx0..=bx1 {
                    let mut cur = self.p_bucket_head[by * self.bw + bx];
                    while cur != u32::MAX {
                        let p = self.players[cur as usize];
                        cur = self.p_next[cur as usize];
                        let d2 = (nx - p.x) * (nx - p.x) + (ny - p.y) * (ny - p.y);
                        if d2 < self.tc.spawn_min2 && d2 < (ox - p.x) * (ox - p.x) + (oy - p.y) * (oy - p.y) {
                            return false;
                        }
                    }
                }
            }
        }
        true
    }

    /// Turns a horde towards the edge of the nearest besieged zone within reach, if any.
    fn besiege(&self, h: &mut H) {
        let s = &self.settings;
        let mut best: Option<(f32, f32, f32)> = None;
        for z in &self.zones[..self.nzones] {
            if z.mode & ZONE_BESIEGE == 0 {
                continue;
            }
            let d = z.distance(h.x, h.y);
            if d > s.siege_radius || best.is_some_and(|b| b.0 <= d) {
                continue;
            }
            // the nearest point of the edge, then three tiles further out
            let (px, py) = (h.x.clamp(z.x0, z.x1), h.y.clamp(z.y0, z.y1));
            let (ox, oy) = (h.x - px, h.y - py);
            let l = (ox * ox + oy * oy).sqrt();
            if l < 1e-3 {
                continue;
            }
            best = Some((d, px + ox / l * 3.0, py + oy / l * 3.0));
        }
        if let Some((_, tx, ty)) = best {
            h.state = SIEGE;
            h.tx = tx;
            h.ty = ty;
            h.timer = s.siege_seconds;
        }
    }

    /// What one horde does this tick. Reads nothing that another horde's result changes.
    #[inline]
    pub(crate) fn compute(&self, i: usize, tally: &mut Tally) -> H {
        let (s, tc) = (&self.settings, &self.tc);
        let base = crate::mix(tc.key ^ (self.id[i] as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15));
        // two draws from the one hash; rarer decisions take further ones
        let (ra, rb) = (unit24(base), unit24(base << 24));
        let (state, flags) = (self.state[i], self.flags[i]);
        // most hordes, most ticks, stand where they are: decide that from as little as possible
        if tc.siege_p == 0.0 && flags == 0 {
            if state == IDLE && ra >= tc.restless && rb >= tc.migrate_p {
                return H { changed: 0, ..H::default() };
            }
            if state == HOLD && ra >= tc.restless * 0.25 {
                let timer = self.timer[i] - s.dt * (0.25 + 0.75 * self.fill(self.home[i]).min(4.0));
                if timer > 0.0 {
                    return H { timer, changed: CH_TIMER, ..H::default() };
                }
            }
        }
        let mut h = H { x: self.x[i], y: self.y[i], hx: self.hx[i], hy: self.hy[i], tx: self.tx[i], ty: self.ty[i], timer: self.timer[i], stuck: self.stuck[i], state, flags, dest: self.dest[i], home: self.home[i], gc: self.gcode[i], changed: CH_POS };
        let was = h;
        self.decide_and_move(i, base, ra, rb, &mut h, tally);
        // a horde that only walked on needs only its place and heading written back
        if h.tx.to_bits() != was.tx.to_bits() || h.ty.to_bits() != was.ty.to_bits() || h.timer.to_bits() != was.timer.to_bits() || h.stuck != was.stuck || h.state != was.state || h.flags != was.flags || h.dest != was.dest || h.home != was.home {
            h.changed |= CH_META;
        }
        h
    }

    #[inline(always)]
    fn decide_and_move(&self, i: usize, base: u64, ra: f32, rb: f32, h: &mut H, tally: &mut Tally) {
        let (s, tc, g) = (&self.settings, &self.tc, &self.world.ground);
        let mega = h.flags & FLAG_MEGA != 0;
        if mega {
            // a mega-horde's clock: when it runs out it is an ordinary, oversized horde again
            h.timer -= s.dt;
            if h.timer <= 0.0 {
                h.flags &= !FLAG_MEGA;
                h.state = ROAM;
                h.dest = NO_POI;
                h.timer = 0.0;
                return;
            }
        }
        let mut speed = 0.0f32;
        // where a migrant wants to be next, if it moves by route rather than by heading
        let mut aim: Option<f32> = None;
        match h.state {
            IDLE => {
                if ra < tc.restless {
                    h.state = ROAM;
                } else if rb < tc.migrate_p {
                    self.depart(h, base, tally);
                }
            }
            HOLD => {
                let fill = self.fill(h.home);
                // the fuller the place, the sooner a horde tires of it
                h.timer -= s.dt * (0.25 + 0.75 * fill.min(4.0));
                if h.timer <= 0.0 {
                    if (fill >= 1.0 || Core::rnd(base, 7) < 0.5) && self.depart(h, base, tally) {
                    } else {
                        h.timer = self.stay(base);
                        h.state = ROAM;
                    }
                } else if ra < tc.restless * 0.25 {
                    h.state = ROAM;
                }
            }
            ROAM => {
                if ra < tc.settle {
                    if h.home != NO_POI {
                        h.state = HOLD;
                        if h.timer <= 0.0 {
                            h.timer = self.stay(base);
                        }
                    } else {
                        h.state = IDLE;
                    }
                }
                // drift: a small random turn each tick
                let turn = (rb - 0.5) * 0.6;
                let (c, sn) = crate::math::small_rot(turn);
                (h.hx, h.hy) = crate::math::toward_unit(h.hx * c - h.hy * sn, h.hx * sn + h.hy * c);
                if let Some(p) = self.poi(h.home) {
                    // strayed out of its neighbourhood: head back
                    let (dx, dy) = (p.x - h.x, p.y - h.y);
                    let d = (dx * dx + dy * dy).sqrt();
                    if d > p.radius {
                        (h.hx, h.hy) = (dx / d, dy / d);
                    }
                }
                speed = tc.roam_speed;
            }
            INVESTIGATE | SIEGE => {
                let (dx, dy) = (h.tx - h.x, h.ty - h.y);
                let d = (dx * dx + dy * dy).sqrt();
                if d < 2.0 {
                    h.timer -= s.dt;
                    if h.timer <= 0.0 {
                        h.timer = 0.0;
                        h.state = if h.dest != NO_POI { MIGRATE } else { ROAM };
                        h.tx = if h.state == MIGRATE { f32::NAN } else { h.tx };
                    }
                } else {
                    (h.hx, h.hy) = (dx / d, dy / d);
                    speed = s.investigate_speed.min(d / s.dt);
                    if h.state == SIEGE {
                        h.timer -= s.dt;
                        if h.timer <= 0.0 {
                            h.timer = 0.0;
                            h.state = ROAM;
                        }
                    }
                }
            }
            _ => {
                // MIGRATE: along the road if on one, else to the nearest road. The next step is
                // the middle of a neighbouring patch, kept in (tx, ty) until it is reached, so
                // the route is looked up once per patch and not once per tick.
                let (dx, dy) = (h.tx - h.x, h.ty - h.y);
                let there = h.tx.is_nan() || dx * dx + dy * dy < 1e-6;
                if self.poi(h.dest).is_none() {
                    h.dest = NO_POI;
                    h.state = ROAM;
                } else if there {
                    h.tx = f32::NAN;
                    let cell = g.cell_of(h.x, h.y);
                    let mut dir = ground::NO_DIR;
                    if let (Some(c), true) = (cell, h.gc == 3) {
                        let r = self.world.net.index(c).expect("a road patch has a number");
                        let step = nibble(self.route(h.dest), r);
                        if step == GOAL {
                            tally.arrivals += 1;
                            if mega {
                                // a mega-horde never settles: on to the next place
                                let j = self.pick_dest(h.x, h.y, h.dest, 3.0, base, Some(r));
                                if j == NO_POI {
                                    h.flags &= !FLAG_MEGA;
                                    h.state = ROAM;
                                    h.dest = NO_POI;
                                    h.timer = 0.0;
                                } else {
                                    h.dest = j;
                                }
                            } else {
                                h.home = h.dest;
                                h.dest = NO_POI;
                                h.state = ROAM;
                                h.timer = self.stay(base);
                                if Core::rnd(base, 12) < s.shed_chance {
                                    h.flags |= FLAG_SHED;
                                }
                            }
                        } else if step == UNREACHABLE && g.to_road(c) < ground::NO_DIR {
                            // a stretch of road joined to nothing: on to the real network
                            dir = g.to_road(c);
                        } else if step == UNREACHABLE {
                            // no road leads there from here: somewhere that can be reached, or give up
                            let j = self.pick_dest(h.x, h.y, h.dest, if mega { 3.0 } else { 1.0 }, base, Some(r));
                            if j == NO_POI {
                                tally.gave_up += 1;
                                h.dest = NO_POI;
                                h.state = ROAM;
                                if mega {
                                    h.flags &= !FLAG_MEGA;
                                    h.timer = 0.0;
                                }
                            } else {
                                h.dest = j;
                            }
                        } else {
                            dir = step;
                        }
                    } else {
                        dir = cell.map_or(ground::NO_DIR, |c| g.to_road(c));
                        if dir >= ground::NO_DIR {
                            // no road can be reached from here on foot
                            tally.gave_up += 1;
                            h.dest = NO_POI;
                            h.state = ROAM;
                            if mega {
                                h.flags &= !FLAG_MEGA;
                                h.timer = 0.0;
                            }
                        }
                    }
                    if dir < ground::NO_DIR {
                        if let Some(next) = g.neighbour(cell.unwrap(), dir as usize) {
                            // straight to the middle of the next patch never leaves the two
                            // patches (or, on a diagonal, the four round the corner)
                            (h.tx, h.ty) = g.centre(next);
                        }
                    }
                }
                if h.state == MIGRATE && !h.tx.is_nan() {
                    let (dx, dy) = (h.tx - h.x, h.ty - h.y);
                    let d = (dx * dx + dy * dy).sqrt().max(1e-6);
                    (h.hx, h.hy) = (dx / d, dy / d);
                    let personal = 0.8 + 0.4 * crate::unit24(crate::mix(self.seed ^ (self.id[i] as u64) << 20 ^ 0xACE));
                    speed = s.migrate_speed * personal * if mega { s.mega_speed } else { 1.0 };
                    aim = Some(d);
                }
            }
        }
        if tc.siege_p > 0.0 && (h.state == IDLE || h.state == ROAM || h.state == HOLD) && !mega && self.mask[self.bucket_of(h.x, h.y)] & M_SIEGE != 0 && Core::rnd(base, 9) < tc.siege_p {
            self.besiege(h);
        }
        if speed == 0.0 {
            return;
        }
        let Some(from) = g.cell_of(h.x, h.y) else { return };
        // never more than most of a patch in one tick, so a step cannot jump over anything
        const PACE: [f32; 4] = [0.5, 0.75, 0.9, 1.0];
        let mut dist = (speed * s.dt * PACE[(h.gc & 3) as usize]).min(g.cell * 0.85);
        if let Some(to_centre) = aim {
            dist = dist.min(to_centre);
        }
        let (hx, hy) = (h.hx, h.hy);
        let (mut moved, mut aside) = (false, false);
        for (k, (c, sn)) in TURNS.into_iter().enumerate() {
            let (ux, uy) = (hx * c - hy * sn, hx * sn + hy * c);
            let (nx, ny) = (h.x + ux * dist, h.y + uy * dist);
            if let Some(code) = self.free(from, h.gc, h.x, h.y, nx, ny) {
                h.x = nx;
                h.y = ny;
                h.gc = code;
                if h.state == ROAM {
                    h.hx = ux;
                    h.hy = uy;
                }
                moved = true;
                aside = k > 0;
                break;
            }
        }
        if !moved {
            tally.blocked += 1;
        }
        if h.state == ROAM {
            if !moved {
                h.hx = -hx; // boxed in: turn round
                h.hy = -hy;
            }
        } else if moved && !aside {
            h.stuck = h.stuck.saturating_sub(1);
        } else {
            // a horde with somewhere to be that cannot go straight there: it tries for a while
            // (a step aside counts as trying), then gives the idea up
            if h.state == MIGRATE {
                h.tx = f32::NAN; // work out the way afresh from wherever this leaves it
            }
            h.stuck = h.stuck.saturating_add(2);
            if h.stuck as f32 > (2.0 * s.stuck_limit).min(65_000.0) {
                h.stuck = 0;
                if h.state == MIGRATE {
                    tally.gave_up += 1;
                    h.dest = NO_POI;
                    h.state = ROAM;
                    if h.flags & FLAG_MEGA != 0 {
                        h.flags &= !FLAG_MEGA;
                        h.timer = 0.0;
                    }
                } else {
                    // after a noise, or pressing on a base: back to what it was doing
                    h.timer = 0.0;
                    h.state = if h.dest != NO_POI { MIGRATE } else { ROAM };
                    h.tx = if h.state == MIGRATE { f32::NAN } else { h.tx };
                }
            }
        }
    }

    /// Counts the zombies settled at each place. Part of the end of a tick; also needed once
    /// after seeding and after loading.
    pub(crate) fn recount_places(&mut self) {
        self.poi_occ = [0; MAX_POIS];
        self.megas = 0;
        for i in 0..self.n {
            if self.home[i] != NO_POI && (self.state[i] == HOLD || self.state[i] == ROAM) {
                let occ = &mut self.poi_occ[self.home[i] as usize];
                *occ = occ.saturating_add(self.count[i]);
            }
            self.megas += (self.flags[i] & FLAG_MEGA != 0) as u32;
        }
    }

    /// The serial end of a tick.
    pub(crate) fn end(&mut self, mut stats: TickStats, tally: Tally) -> TickStats {
        let p = self.settings;
        stats.blocked_moves = tally.blocked;
        stats.arrivals = tally.arrivals;
        stats.departures = tally.departures;
        stats.gave_up = tally.gave_up;
        let max_horde = p.max_horde as u32;

        // 1. hordes that meet while doing the same thing become one; the larger keeps its name.
        //    A mega-horde takes in whatever it meets. Neighbours are found through the index
        //    made at the start of the tick: no horde has been added or removed since, and none
        //    has moved a whole patch.
        let r2 = p.merge_radius * p.merge_radius;
        for b in 0..self.bw * self.bh {
            let (from, to) = (self.bucket_start[b] as usize, self.bucket_start[b + 1] as usize);
            if to - from < 2 {
                continue;
            }
            for ka in from..to {
                let a = self.order[ka] as usize;
                if self.count[a] == 0 {
                    continue;
                }
                for kb in ka + 1..to {
                    let c = self.order[kb] as usize;
                    if self.count[c] == 0 {
                        continue;
                    }
                    let (ma, mc) = (self.flags[a] & FLAG_MEGA != 0, self.flags[c] & FLAG_MEGA != 0);
                    let sum = self.count[a] as u64 + self.count[c] as u64;
                    let (ok, reach2) = if ma || mc { (sum <= u32::MAX as u64, r2 * 9.0) } else { (self.state[a] == self.state[c] && (self.state[a] != MIGRATE || self.dest[a] == self.dest[c]) && sum <= max_horde as u64, r2) };
                    if !ok {
                        continue;
                    }
                    let (dx, dy) = (self.x[a] - self.x[c], self.y[a] - self.y[c]);
                    if dx * dx + dy * dy <= reach2 {
                        let keep_a = if ma != mc { ma } else { self.count[a] >= self.count[c] };
                        let (keep, gone) = if keep_a { (a, c) } else { (c, a) };
                        // the one that would keep its name takes no more than its own size allows
                        if !(ma || mc) && sum > self.own_cap(self.id[keep]) as u64 {
                            continue;
                        }
                        self.count[keep] += self.count[gone];
                        for j in 0..KINDS {
                            self.kinds[keep][j] += self.kinds[gone][j];
                        }
                        self.count[gone] = 0;
                        self.kinds[gone] = [0; KINDS];
                        stats.merges += 1;
                        if gone == a {
                            break;
                        }
                    }
                }
            }
        }

        // 2. once an hour: where enough migrants are passing through one cell, they weld into a
        //    mega-horde
        let hour_ticks = (3600.0 / p.dt).round().max(1.0) as u64;
        if self.tick % hour_ticks == hour_ticks - 1 && (self.megas as f32) < p.mega_max && self.time().0 as f32 >= p.mega_first_day {
            stats.welded = self.weld(max_horde);
        }
        // 3. one sweep: empty rows go, the census of places and sieges is taken, and hordes near
        //    a player are handed over
        self.poi_occ = [0; MAX_POIS];
        self.megas = 0;
        for z in &mut self.zones[..self.nzones] {
            z.pressure = 0;
        }
        for k in 0..self.nplayers {
            self.player_budget[k] = self.players[k].budget.min(self.players[k].cap.saturating_sub(self.players[k].present));
        }
        let (watch, besieged) = (self.nplayers > 0, self.tc.siege_p > 0.0);
        let mut i = 0;
        while i < self.n {
            if self.count[i] == 0 {
                self.remove(i);
                continue;
            }
            let st = self.state[i];
            if self.home[i] != NO_POI && (st == HOLD || st == ROAM) {
                let occ = &mut self.poi_occ[self.home[i] as usize];
                *occ = occ.saturating_add(self.count[i]);
            }
            self.megas += (self.flags[i] & FLAG_MEGA != 0) as u32;
            if watch || (besieged && (st == SIEGE || st == INVESTIGATE)) {
                let m = self.mask[self.bucket_of(self.x[i], self.y[i])];
                if m & M_SIEGE != 0 && (st == SIEGE || st == INVESTIGATE) {
                    // pressing on a besieged zone's edge, whether drawn by the siege or by a noise
                    let (x, y, c) = (self.x[i], self.y[i], self.count[i]);
                    if let Some(z) = self.zones[..self.nzones].iter_mut().find(|z| z.mode & ZONE_BESIEGE != 0 && z.distance(x, y) < 8.0) {
                        z.pressure = z.pressure.saturating_add(c);
                    }
                }
                if m & M_PLAYER != 0 && self.hand_over(i, &mut stats) {
                    continue; // the horde is gone and another sits in its row
                }
            }
            i += 1;
        }

        // 4. a horde that has grown too large divides, if there is room for another
        let before = self.n;
        for i in 0..before {
            if self.flags[i] & FLAG_SHED != 0 {
                // setting off or arriving, it leaves a tenth to two fifths of itself behind
                self.flags[i] &= !FLAG_SHED;
                if self.count[i] >= 16 && self.n < self.capacity {
                    let share = 0.1 + 0.3 * Core::rnd(self.base(self.id[i]), 13);
                    let left = ((self.count[i] as f32 * share) as u32).max(1);
                    let part = split_kinds(self.kinds[i], left);
                    self.count[i] -= left;
                    for (k, p) in self.kinds[i].iter_mut().zip(part) {
                        *k -= p;
                    }
                    let j = self.n;
                    self.copy_row(j, i);
                    self.count[j] = left;
                    self.kinds[j] = part;
                    self.state[j] = IDLE;
                    self.dest[j] = NO_POI;
                    self.home[j] = NO_POI;
                    self.stuck[j] = 0;
                    self.flags[j] = 0;
                    self.timer[j] = 0.0;
                    self.id[j] = self.next_id;
                    self.next_id = self.next_id.wrapping_add(1);
                    self.n += 1;
                    stats.sheds += 1;
                }
            }
            if self.count[i] > max_horde && self.flags[i] & FLAG_MEGA == 0 && self.n < self.capacity {
                let half = self.count[i] / 2;
                let part = split_kinds(self.kinds[i], half);
                self.count[i] -= half;
                for (k, p) in self.kinds[i].iter_mut().zip(part) {
                    *k -= p;
                }
                let j = self.n;
                self.copy_row(j, i);
                self.hx[j] = -self.hy[i];
                self.hy[j] = self.hx[i];
                self.count[j] = half;
                self.kinds[j] = part;
                self.state[j] = ROAM;
                self.dest[j] = NO_POI;
                self.stuck[j] = 0;
                self.flags[j] = 0;
                self.id[j] = self.next_id;
                self.next_id = self.next_id.wrapping_add(1);
                self.n += 1;
                stats.splits += 1;
            }
        }

        // 5. newcomers walk in where roads enter the map, fewer the nearer the target
        if p.replenish_per_hour > 0.0 && !self.world.entries.is_empty() && (self.total as f32) < p.replenish_target {
            self.repl_acc += p.replenish_per_hour / 3600.0 * p.dt * (1.0 - self.total as f32 / p.replenish_target);
            let group = p.replenish_group as u32;
            let mut k = 0u64;
            while self.repl_acc >= group as f32 && self.n < self.capacity {
                self.repl_acc -= group as f32;
                let e = self.world.entries[(self.world_draw(0x100 + k) * self.world.entries.len() as f32) as usize % self.world.entries.len()];
                k += 1;
                if !self.standable(e.0, e.1) {
                    continue;
                }
                let mut kinds = [0; KINDS];
                kinds[0] = group;
                let i = self.push_horde(e.0, e.1, kinds, IDLE, NO_POI, NO_POI);
                let dest = self.pick_dest(e.0, e.1, NO_POI, 3.0, self.base(self.id[i]), None);
                if dest != NO_POI {
                    self.dest[i] = dest;
                    self.state[i] = MIGRATE;
                    self.tx[i] = f32::NAN;
                }
                self.ledger.replenished += group as u64;
                stats.replenished += group;
            }
        }

        self.tick += 1;
        self.time_s += p.dt as f64;
        self.last = stats;
        stats
    }

    /// Welds the migrants of the busiest 256-tile cell into one mega-horde, if they are enough
    /// and the roll allows. Returns how many hordes were welded.
    fn weld(&mut self, max_horde: u32) -> u32 {
        let p = self.settings;
        let g = &self.world.ground;
        let (gx0, gy0, cw) = (g.x0 as f32, g.y0 as f32, self.cw);
        let ch = self.cell_sum.len() / cw;
        let cell_of = |x: f32, y: f32| -> usize { (((y - gy0) / 256.0) as usize).min(ch - 1) * cw + (((x - gx0) / 256.0) as usize).min(cw - 1) };
        self.cell_sum.fill(0);
        for i in 0..self.n {
            if self.state[i] == MIGRATE && self.flags[i] & FLAG_MEGA == 0 && self.count[i] > 0 {
                let c = cell_of(self.x[i], self.y[i]);
                self.cell_sum[c] = self.cell_sum[c].saturating_add(self.count[i]);
            }
        }
        let (mut best, mut most) = (0, 0u32);
        for (c, v) in self.cell_sum.iter().enumerate() {
            if *v > most {
                (best, most) = (c, *v);
            }
        }
        if (most as f32) < p.mega_convoy * max_horde as f32 || self.world_draw(0x200) >= p.mega_chance {
            return 0;
        }
        let mut keep = usize::MAX;
        for i in 0..self.n {
            if self.state[i] == MIGRATE && self.flags[i] & FLAG_MEGA == 0 && self.count[i] > 0 && cell_of(self.x[i], self.y[i]) == best && (keep == usize::MAX || self.count[i] > self.count[keep]) {
                keep = i;
            }
        }
        let mut welded = 0;
        for i in 0..self.n {
            if i != keep && self.state[i] == MIGRATE && self.flags[i] & FLAG_MEGA == 0 && self.count[i] > 0 && cell_of(self.x[i], self.y[i]) == best {
                if self.count[keep] as u64 + self.count[i] as u64 > u32::MAX as u64 {
                    continue; // more than one horde can count
                }
                self.count[keep] += self.count[i];
                for j in 0..KINDS {
                    self.kinds[keep][j] += self.kinds[i][j];
                }
                self.count[i] = 0;
                self.kinds[i] = [0; KINDS];
                welded += 1;
            }
        }
        self.flags[keep] |= FLAG_MEGA;
        self.timer[keep] = p.mega_lifetime_hours * 3600.0;
        self.stuck[keep] = 0;
        welded + 1
    }

    /// Hands horde `i`, or as much of it as a player's budget allows, to the game. A horde a
    /// player has come too close to is first moved back to the spawn ring. Returns `true` if
    /// the whole horde went and its row now holds another.
    fn hand_over(&mut self, i: usize, stats: &mut TickStats) -> bool {
        let p = self.settings;
        let (mut x, mut y) = (self.x[i], self.y[i]);
        let min2 = p.spawn_min * p.spawn_min;
        let (nbx0, nbx1, nby0, nby1) = self.buckets(x, y, x, y, p.spawn_min + 2.0);
        let mut near_player: Option<crate::Player> = None;
        'find_near: for by in nby0..=nby1 {
            for bx in nbx0..=nbx1 {
                let mut cur = self.p_bucket_head[by * self.bw + bx];
                while cur != u32::MAX {
                    let q = self.players[cur as usize];
                    cur = self.p_next[cur as usize];
                    if (x - q.x) * (x - q.x) + (y - q.y) * (y - q.y) < min2 {
                        near_player = Some(q);
                        break 'find_near;
                    }
                }
            }
        }
        if let Some(near) = near_player {
            let (dx, dy) = (x - near.x, y - near.y);
            let d = (dx * dx + dy * dy).sqrt();
            let (ux, uy) = if d > 1e-3 { (dx / d, dy / d) } else { (self.hx[i], self.hy[i]) };
            let (rx, ry) = (near.x + ux * (p.spawn_min + 1.0), near.y + uy * (p.spawn_min + 1.0));
            let mut clear = self.standable(rx, ry);
            if clear {
                let (cbx0, cbx1, cby0, cby1) = self.buckets(rx, ry, rx, ry, p.spawn_min + 2.0);
                'check_clear: for by in cby0..=cby1 {
                    for bx in cbx0..=cbx1 {
                        let mut cur = self.p_bucket_head[by * self.bw + bx];
                        while cur != u32::MAX {
                            let q = self.players[cur as usize];
                            cur = self.p_next[cur as usize];
                            if (rx - q.x) * (rx - q.x) + (ry - q.y) * (ry - q.y) < min2 {
                                clear = false;
                                break 'check_clear;
                            }
                        }
                    }
                }
            }
            if !clear {
                return false; // stays unseen where it is; it may not come nearer
            }
            (x, y) = (rx, ry);
            self.x[i] = rx;
            self.y[i] = ry;
            self.gcode[i] = self.world.ground.cell_of(rx, ry).map_or(0, |c| self.world.walk(c));
            if self.state[i] == MIGRATE {
                self.tx[i] = f32::NAN;
            }
            stats.displaced += 1;
        }
        let m = self.mask[self.bucket_of(x, y)];
        if m & (M_NOSPAWN | M_ENTRY) != 0 && self.in_zone(x, y, ZONE_NO_SPAWN | ZONE_NO_ENTRY) {
            return false;
        }
        let max2 = p.spawn_max * p.spawn_max;
        let (hbx0, hbx1, hby0, hby1) = self.buckets(x, y, x, y, p.spawn_max + 2.0);
        for by in hby0..=hby1 {
            for bx in hbx0..=hbx1 {
                let mut cur = self.p_bucket_head[by * self.bw + bx];
                while cur != u32::MAX {
                    let k = cur as usize;
                    cur = self.p_next[k];
                    let q = self.players[k];
                    if self.player_budget[k] == 0 || (x - q.x) * (x - q.x) + (y - q.y) * (y - q.y) > max2 {
                        continue;
                    }
                    if self.orders.len() == MAX_ORDERS {
                        self.orders_dropped += 1;
                        return false;
                    }
                    let take = self.count[i].min(self.player_budget[k]);
                    let part = split_kinds(self.kinds[i], take);
                    let order = self.order_for(i, q.id, take, part);
                    self.orders.push(order);
                    self.player_budget[k] -= take;
                    self.players[k].present = self.players[k].present.saturating_add(take);
                    self.ledger.emerged += take as u64;
                    self.total -= take as u64;
                    stats.handed += take;
                    stats.orders += 1;
                    if take == self.count[i] {
                        self.remove(i);
                        return true;
                    }
                    self.count[i] -= take;
                    for (k, p) in self.kinds[i].iter_mut().zip(part) {
                        *k -= p;
                    }
                    return false;
                }
            }
        }
        false
    }
}
