//! `knox-box3d`: safe Rust (`#![forbid(unsafe_code)]`) rigid bodies and raycast vehicles for the
//! server, no heap allocation inside `step` once the world is built.
//!
//! What a step does (the design follows the "soft step" solver Erin Catto describes for Box2D
//! v3 / Box3D; no code is copied):
//!
//! 1. **Broadphase**: a dynamic AABB tree (`bvh`) with fat boxes, queried once per step.
//! 2. **Narrowphase** (`collide`): sphere/sphere, sphere/box and true oriented box/box (SAT over
//!    15 axes, up to 4 clipped points). Ground contacts against `Terrain` (heightfield at storey 0,
//!    building floors above) and wall contacts against blocking tile edges in `ChunkStore`.
//!    Contacts are kept from step to step and warm-started.
//! 3. **Graph colouring** (`color`): contacts are split into colours in which no two share a
//!    dynamic body. Colours are solved one after another on one thread (the colouring is what a
//!    parallel solver needs; this crate does not run one).
//! 4. **Substeps** (default 4 per 60 Hz tick): integrate velocities (gravity, damping, vehicle
//!    suspension and tyres), warm start, solve with a soft constraint (`SoftStep`: frequency and
//!    damping ratio, mass-independent), integrate positions, relax without bias.
//! 5. **Islands and sleeping**: bodies joined by touching contacts form an island (union-find);
//!    an island sleeps only when every body in it has been slow for `time_to_sleep`. A sleeping
//!    body costs nothing; a contact from an awake body wakes it.
//!
//! Limits, stated plainly: no restitution between rigid bodies, no true continuous collision
//! (speculative contacts reach as far as a body moves in the tick, so a fast body meets a thin
//! wall; a body that turns sharply within one tick can still miss one), walls are
//! thin vertical planes tested against a body's support points (wall end posts are not), and
//! the solver is single-threaded.

#![forbid(unsafe_code)]

pub mod bvh;
pub mod collide;
pub mod color;
pub mod math;
pub mod terrain;
pub mod vehicle;

use knox_world::ChunkStore;
use knox_world::chunk::{edge_blocks_move_n, edge_blocks_move_w};

pub use bvh::{DynamicBvh, FAT_MARGIN, NULL_NODE};
pub use collide::{Manifold, ManifoldPoint, Obb, collide_boxes, collide_sphere_box, collide_spheres};
pub use color::{
    ConstraintGraphColorer, MAX_PARALLEL_COLORS, OVERFLOW_COLOR, STATIC_BODY_SENTINEL,
    TOTAL_COLOR_BINS,
};
pub use math::{Aabb3, Mat3, Quat, SoftStep, Vec3};
pub use terrain::{Heightfield, STOREY_HEIGHT_M, Terrain};
pub use vehicle::{BulletSuspension, NUM_WHEELS, RaycastVehicle, WheelSpec};
use std::ops::{Add, Mul, Neg, Sub};

pub const GRAVITY_Z: f32 = -9.81;
/// Widest tile span (per axis) a body's AABB may cover for wall contacts to be generated.
pub const MAX_WALL_SCAN_TILES: i32 = 8;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Shape3d {
    Box { half_extents: Vec3 },
    Sphere { radius: f32 },
}

impl Default for Shape3d {
    fn default() -> Self {
        Self::Sphere { radius: 0.5 }
    }
}

impl Shape3d {
    #[inline]
    pub fn world_aabb(self, pos: Vec3, rot: Quat) -> Aabb3 {
        match self {
            Self::Sphere { radius } => {
                let r = Vec3::new(radius, radius, radius);
                Aabb3::new(pos.sub(r), pos.add(r))
            }
            Self::Box { half_extents: h } => {
                let m = Mat3::from_quat(rot);
                let ext = Vec3::new(
                    m.r0.abs().dot(h),
                    m.r1.abs().dot(h),
                    m.r2.abs().dot(h),
                );
                Aabb3::new(pos.sub(ext), pos.add(ext))
            }
        }
    }

    /// Principal moments of inertia of a solid shape of mass `m` (body frame).
    #[inline]
    pub fn inertia(self, m: f32) -> Vec3 {
        match self {
            Self::Sphere { radius } => {
                let i = 0.4 * m * radius * radius;
                Vec3::new(i, i, i)
            }
            Self::Box { half_extents: h } => {
                let (x2, y2, z2) = (4.0 * h.x * h.x, 4.0 * h.y * h.y, 4.0 * h.z * h.z);
                Vec3::new(m / 12.0 * (y2 + z2), m / 12.0 * (x2 + z2), m / 12.0 * (x2 + y2))
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct ContactPoint {
    /// Anchors from each body's centre at the start of the step (world frame). For a static
    /// `b`, `rb` is the world contact point itself.
    ra: Vec3,
    rb: Vec3,
    /// Anchor in A's body frame: matches points between steps for warm starting.
    local_a: Vec3,
    base_separation: f32,
    normal_mass: f32,
    tangent_mass: [f32; 2],
    normal_impulse: f32,
    tangent_impulse: [f32; 2],
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Contact {
    key: u64,
    a: u32,
    /// `STATIC_BODY_SENTINEL` for terrain/floor/wall contacts.
    b: u32,
    /// From A toward B (for ground: downward into the ground).
    normal: Vec3,
    tangents: [Vec3; 2],
    friction: f32,
    count: u8,
    points: [ContactPoint; 4],
}

const KEY_GROUND: u32 = 0xFFFF_FFFF;
const KEY_WALL_BIT: u32 = 0x8000_0000;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Box3dMetrics {
    pub active_bodies: u32,
    pub sleeping_bodies: u32,
    pub islands: u32,
    pub contacts: u32,
    pub contact_points: u32,
    pub warm_started_points: u32,
    pub color_batches_used: u32,
    pub overflow_constraints: u32,
    pub active_vehicles: u32,
    /// Contacts dropped because a pre-sized buffer was full (should stay 0; non-zero = undersized world).
    pub dropped_contacts: u32,
    pub wall_scans_skipped: u32,
}

/// Result of a rigid body hitting a kinematic agent (a zombie or player capsule).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AgentImpact {
    /// Impulse delivered to the agent (N s). The body received exactly the opposite.
    pub impulse: Vec3,
    pub agent_vel_after: Vec3,
    /// Unit normal from the body toward the agent.
    pub normal: Vec3,
    /// Closing speed along the normal before the hit (m/s, >= 0).
    pub closing_speed: f32,
    /// How far the agent is inside the body; the caller moves it out by this much.
    pub penetration: f32,
    pub point: Vec3,
}

/// Rigid-body and vehicle world (struct of arrays; `step` does not allocate).
pub struct Box3dWorld {
    pub capacity: usize,
    pub n: usize,
    pub id: Vec<u32>,
    pub pos: Vec<Vec3>,
    pub rot: Vec<Quat>,
    pub lin_vel: Vec<Vec3>,
    pub ang_vel: Vec<Vec3>,
    pub inv_mass: Vec<f32>,
    pub inv_inertia_local: Vec<Vec3>,
    pub inv_inertia_world: Vec<Mat3>,
    pub shape: Vec<Shape3d>,
    pub friction: Vec<f32>,
    pub sleep_time: Vec<f32>,
    pub awake: Vec<bool>,
    pub proxy: Vec<u32>,
    start_pos: Vec<Vec3>,
    start_rot: Vec<Quat>,
    island_parent: Vec<u32>,
    island_min_sleep: Vec<f32>,

    pub vehicles: Vec<RaycastVehicle>,
    pub bvh: DynamicBvh,
    pub colorer: ConstraintGraphColorer,
    pub terrain: Terrain,

    query_hits: Vec<u32>,
    contacts: Vec<Contact>,
    prev_contacts: Vec<Contact>,
    constraint_pairs: Vec<(u32, u32)>,
    next_id: u32,

    pub substeps: usize,
    pub contact_hertz: f32,
    pub contact_zeta: f32,
    /// Fastest a soft contact may push overlapping bodies apart (m/s).
    pub max_push_out: f32,
    /// Contacts are created this far before touching (speculative), metres.
    pub speculative_distance: f32,
    /// Speculative contacts reach as far as a body can move toward a surface in the tick, as well as
    /// `speculative_distance` (2026-11-30): a fast body meets a thin wall instead of passing it.
    /// On by default; off only as a test's control.
    pub speculative_motion: bool,
    pub linear_damping: f32,
    pub angular_damping: f32,
    /// Optional linear damping override for vehicle chassis bodies (`Some(0.0)` matches Bullet's
    /// undamped vehicle chassis acceleration, while keeping `linear_damping` on regular bodies).
    pub vehicle_linear_damping: Option<f32>,
    pub sleep_linear: f32,
    pub sleep_angular: f32,
    pub time_to_sleep: f32,
    pub max_linear_speed: f32,
}

#[inline]
fn tangent_basis(n: Vec3) -> [Vec3; 2] {
    let t1 = if n.x.abs() >= 0.577 {
        Vec3::new(n.y, -n.x, 0.0)
    } else {
        Vec3::new(0.0, n.z, -n.y)
    }
    .normalized_or(Vec3::new(1.0, 0.0, 0.0));
    [t1, n.cross(t1)]
}

impl Box3dWorld {
    pub fn with_capacity(max_bodies: usize, max_vehicles: usize) -> Self {
        Self::with_terrain(max_bodies, max_vehicles, Terrain::flat(0.0))
    }

    pub fn with_terrain(max_bodies: usize, max_vehicles: usize, terrain: Terrain) -> Self {
        let cap = max_bodies.max(32);
        // Each body may touch the ground, a few walls and several neighbours.
        let max_contacts = cap * 8;
        Self {
            capacity: cap,
            n: 0,
            id: vec![0; cap],
            pos: vec![Vec3::ZERO; cap],
            rot: vec![Quat::IDENTITY; cap],
            lin_vel: vec![Vec3::ZERO; cap],
            ang_vel: vec![Vec3::ZERO; cap],
            inv_mass: vec![0.0; cap],
            inv_inertia_local: vec![Vec3::ZERO; cap],
            inv_inertia_world: vec![Mat3::ZERO; cap],
            shape: vec![Shape3d::default(); cap],
            friction: vec![0.6; cap],
            sleep_time: vec![0.0; cap],
            awake: vec![false; cap],
            proxy: vec![NULL_NODE; cap],
            start_pos: vec![Vec3::ZERO; cap],
            start_rot: vec![Quat::IDENTITY; cap],
            island_parent: vec![0; cap],
            island_min_sleep: vec![0.0; cap],

            vehicles: Vec::with_capacity(max_vehicles.max(1)),
            bvh: DynamicBvh::with_capacity(cap),
            colorer: ConstraintGraphColorer::with_capacity(cap, max_contacts),
            terrain,

            query_hits: Vec::with_capacity(cap),
            contacts: Vec::with_capacity(max_contacts),
            prev_contacts: Vec::with_capacity(max_contacts),
            constraint_pairs: Vec::with_capacity(max_contacts),
            next_id: 1,

            substeps: 4,
            contact_hertz: 30.0,
            contact_zeta: 10.0,
            max_push_out: 3.0,
            speculative_distance: 0.08,
            speculative_motion: true,
            linear_damping: 0.05,
            angular_damping: 0.4,
            vehicle_linear_damping: None,
            sleep_linear: 0.05,
            sleep_angular: 0.05,
            time_to_sleep: 0.5,
            max_linear_speed: 120.0,
        }
    }

    /// Adds a body; `mass_kg <= 0` makes it static. Returns its index, or `None` when full or invalid.
    pub fn spawn_body(&mut self, pos: Vec3, rot: Quat, mass_kg: f32, shape: Shape3d) -> Option<u32> {
        if self.n >= self.capacity || !pos.is_finite() || !mass_kg.is_finite() {
            return None;
        }
        match shape {
            Shape3d::Sphere { radius } if !(radius > 0.0 && radius.is_finite()) => return None,
            Shape3d::Box { half_extents: h } if !(h.x > 0.0 && h.y > 0.0 && h.z > 0.0 && h.is_finite()) => return None,
            _ => {}
        }
        let i = self.n;
        let rot = rot.normalize();
        let p = self.bvh.insert_proxy(shape.world_aabb(pos, rot), i as u32)?;
        let inv_m = if mass_kg > 0.0 { 1.0 / mass_kg } else { 0.0 };
        let inv_i = if inv_m > 0.0 {
            let ii = shape.inertia(mass_kg);
            Vec3::new(1.0 / ii.x, 1.0 / ii.y, 1.0 / ii.z)
        } else {
            Vec3::ZERO
        };
        self.id[i] = self.next_id;
        self.next_id = self.next_id.wrapping_add(1).max(1);
        self.pos[i] = pos;
        self.rot[i] = rot;
        self.lin_vel[i] = Vec3::ZERO;
        self.ang_vel[i] = Vec3::ZERO;
        self.inv_mass[i] = inv_m;
        self.inv_inertia_local[i] = inv_i;
        self.inv_inertia_world[i] = Mat3::rotate_diagonal(&Mat3::from_quat(rot), inv_i);
        self.shape[i] = shape;
        self.friction[i] = 0.6;
        self.sleep_time[i] = 0.0;
        self.awake[i] = inv_m > 0.0;
        self.proxy[i] = p;
        self.n += 1;
        Some(i as u32)
    }

    /// Spawns a sedan whose wheels stand on the ground under `(x, y)` (`z` = a height at or above it).
    pub fn spawn_sedan(&mut self, x: f32, y: f32, z: f32, yaw_rad: f32) -> Option<usize> {
        if self.vehicles.len() >= self.vehicles.capacity() {
            return None;
        }
        let empty: ChunkStore = ChunkStore::new(true);
        let gz = self.terrain.surface_below(&empty, x, y, z).0.max(z.min(self.terrain.ground_level(x, y).0));
        let body = self.spawn_body(
            Vec3::new(x, y, gz + 0.86),
            Quat::from_yaw(yaw_rad),
            1_450.0,
            Shape3d::Box {
                half_extents: Vec3::new(2.20, 0.92, 0.55),
            },
        )?;
        self.friction[body as usize] = 0.4;
        let slot = self.vehicles.len();
        self.vehicles.push(RaycastVehicle::sedan(slot as u32 + 1, body));
        Some(slot)
    }

    #[inline]
    pub fn wake(&mut self, i: usize) {
        if i < self.n && self.inv_mass[i] > 0.0 {
            self.awake[i] = true;
            self.sleep_time[i] = 0.0;
        }
    }

    /// Sets a body's velocity and wakes it.
    pub fn set_velocity(&mut self, i: usize, lin: Vec3, ang: Vec3) {
        if i < self.n && lin.is_finite() && ang.is_finite() {
            self.lin_vel[i] = lin;
            self.ang_vel[i] = ang;
            self.wake(i);
        }
    }

    pub fn total_linear_momentum(&self) -> Vec3 {
        let mut p = Vec3::ZERO;
        for i in 0..self.n {
            if self.inv_mass[i] > 0.0 {
                p = p.add(self.lin_vel[i].scale(1.0 / self.inv_mass[i]));
            }
        }
        p
    }

    /// Advances the world by `dt` against `chunks` (floors and walls). No allocation.
    pub fn step(&mut self, dt: f32, chunks: &ChunkStore) -> Box3dMetrics {
        let mut m = Box3dMetrics::default();
        if self.n == 0 || !(dt > 0.0 && dt.is_finite()) {
            return m;
        }
        let nsub = self.substeps.max(1);
        let h = dt / nsub as f32;

        // Vehicles with input wake their chassis.
        for v in &self.vehicles {
            if v.active && v.has_input() {
                let b = v.body_idx as usize;
                if b < self.n && self.inv_mass[b] > 0.0 {
                    self.awake[b] = true;
                    self.sleep_time[b] = 0.0;
                }
            }
        }

        for i in 0..self.n {
            self.start_pos[i] = self.pos[i];
            self.start_rot[i] = self.rot[i];
        }

        // Contacts (persistent: last step's are in `prev_contacts` for warm starting).
        core::mem::swap(&mut self.contacts, &mut self.prev_contacts);
        self.contacts.clear();
        self.find_contacts(chunks, dt, &mut m);
        self.contacts.sort_unstable_by_key(|c| c.key);
        self.prepare_contacts(h, &mut m);

        self.constraint_pairs.clear();
        for c in &self.contacts {
            self.constraint_pairs.push((c.a, c.b));
        }
        self.colorer.color_constraints(self.n, &self.constraint_pairs);
        m.overflow_constraints = self.colorer.bins[OVERFLOW_COLOR].len() as u32;
        m.dropped_contacts += self.colorer.dropped;

        let soft = SoftStep::new(self.contact_hertz, self.contact_zeta, h);
        let lin_damp = 1.0 / (1.0 + h * self.linear_damping);
        let veh_lin_damp = self.vehicle_linear_damping.map(|d| 1.0 / (1.0 + h * d));
        let ang_damp = 1.0 / (1.0 + h * self.angular_damping);

        for sub in 0..nsub {
            // Integrate velocities.
            for i in 0..self.n {
                if self.inv_mass[i] <= 0.0 || !self.awake[i] {
                    continue;
                }
                let ld = if let Some(vd) = veh_lin_damp
                    && self.vehicles.iter().any(|v| v.active && v.body_idx as usize == i)
                {
                    vd
                } else {
                    lin_damp
                };
                let v = self.lin_vel[i];
                self.lin_vel[i] = Vec3::new(v.x, v.y, v.z + GRAVITY_Z * h).scale(ld);
                self.ang_vel[i] = self.ang_vel[i].scale(ang_damp);
            }
            for vi in 0..self.vehicles.len() {
                let b = self.vehicles[vi].body_idx as usize;
                if b >= self.n || !self.awake[b] {
                    continue;
                }
                let (mut lv, mut av) = (self.lin_vel[b], self.ang_vel[b]);
                let (p, q, im, ii) = (self.pos[b], self.rot[b], self.inv_mass[b], self.inv_inertia_world[b]);
                self.vehicles[vi].step_wheels(h, &self.terrain, chunks, p, q, im, &ii, &mut lv, &mut av, sub % 2 == 1);
                self.lin_vel[b] = lv;
                self.ang_vel[b] = av;
            }

            self.warm_start();
            self.solve_contacts(h, soft, true);

            // Integrate positions.
            for i in 0..self.n {
                if self.inv_mass[i] <= 0.0 || !self.awake[i] {
                    continue;
                }
                let speed2 = self.lin_vel[i].len_sq();
                if speed2 > self.max_linear_speed * self.max_linear_speed {
                    self.lin_vel[i] = self.lin_vel[i].scale(self.max_linear_speed / speed2.sqrt());
                }
                self.pos[i] = self.pos[i].add(self.lin_vel[i].scale(h));
                self.rot[i] = self.rot[i].integrate_angular(self.ang_vel[i], h);
                self.inv_inertia_world[i] =
                    Mat3::rotate_diagonal(&Mat3::from_quat(self.rot[i]), self.inv_inertia_local[i]);
            }

            self.solve_contacts(h, soft, false);
        }

        // Broadphase upkeep.
        for i in 0..self.n {
            if self.inv_mass[i] > 0.0 && self.awake[i] {
                let disp = self.pos[i].sub(self.start_pos[i]);
                let aabb = self.shape[i].world_aabb(self.pos[i], self.rot[i]);
                self.bvh.move_proxy(self.proxy[i], aabb, disp);
            }
        }

        self.update_sleep(dt, &mut m);

        m.contacts = self.contacts.len() as u32;
        m.contact_points = self.contacts.iter().map(|c| c.count as u32).sum();
        m.color_batches_used = self.colorer.bins.iter().filter(|b| !b.is_empty()).count() as u32;
        m.active_vehicles = self.vehicles.iter().filter(|v| v.active).count() as u32;
        m
    }

    fn push_contact(&mut self, c: Contact, m: &mut Box3dMetrics) {
        if self.contacts.len() < self.contacts.capacity() {
            self.contacts.push(c);
        } else {
            m.dropped_contacts += 1;
        }
    }

    fn manifold_to_contact(&self, a: usize, b: u32, sub: u32, man: &Manifold, friction: f32) -> Contact {
        let mut c = Contact {
            key: ((a as u64) << 32) | sub as u64,
            a: a as u32,
            b,
            normal: man.normal,
            tangents: tangent_basis(man.normal),
            friction,
            count: man.count as u8,
            points: [ContactPoint::default(); 4],
        };
        let qa_inv = self.rot[a].conjugate();
        for k in 0..man.count {
            let p = man.points[k].point;
            let ra = p.sub(self.pos[a]);
            let rb = if b == STATIC_BODY_SENTINEL {
                p
            } else {
                p.sub(self.pos[b as usize])
            };
            c.points[k] = ContactPoint {
                ra,
                rb,
                local_a: qa_inv.rotate_vec(ra),
                base_separation: man.points[k].separation,
                ..ContactPoint::default()
            };
        }
        c
    }

    /// How far body `i`'s points can move in `dt`, toward `dir` (any direction when `None`): its
    /// centre's speed (along `dir`, closing only) plus its spin times its reach. Zero with
    /// `speculative_motion` off, or for a static or sleeping body.
    fn reach(&self, i: usize, dt: f32, dir: Option<Vec3>) -> f32 {
        if !self.speculative_motion || self.inv_mass[i] <= 0.0 || !self.awake[i] {
            return 0.0;
        }
        let r = match self.shape[i] {
            Shape3d::Box { half_extents } => half_extents.len(),
            Shape3d::Sphere { radius } => radius,
        };
        let v = self.lin_vel[i];
        let lin = match dir {
            Some(d) => v.dot(d).max(0.0),
            None => v.len(),
        };
        (lin + self.ang_vel[i].len() * r) * dt
    }

    fn find_contacts(&mut self, chunks: &ChunkStore, dt: f32, m: &mut Box3dMetrics) {
        let margin = self.speculative_distance;
        for i in 0..self.n {
            let dynamic_i = self.inv_mass[i] > 0.0;
            if !dynamic_i || !self.awake[i] {
                continue; // static and sleeping bodies start no contacts of their own
            }
            let reach_i = self.reach(i, dt, None);
            let aabb = self.shape[i].world_aabb(self.pos[i], self.rot[i]).fatten(margin + reach_i);

            // Body-body: every overlapping proxy; pairs with an awake dynamic partner are
            // generated once (from the lower index); sleeping or static partners from here.
            self.query_hits.clear();
            let complete = self.bvh.query_aabb(aabb, &mut self.query_hits);
            if !complete {
                m.dropped_contacts += 1;
            }
            self.query_hits.sort_unstable();
            for hk in 0..self.query_hits.len() {
                let j = self.query_hits[hk] as usize;
                if j == i || j >= self.n {
                    continue;
                }
                let j_awake_dynamic = self.inv_mass[j] > 0.0 && self.awake[j];
                if j_awake_dynamic && j < i {
                    continue;
                }
                let man = self.collide_bodies(i, j, margin + reach_i + self.reach(j, dt, None));
                if man.is_empty() {
                    continue;
                }
                if self.inv_mass[j] > 0.0 && !self.awake[j] && man.min_separation() < 0.01 {
                    self.awake[j] = true; // a touch from an awake body wakes a sleeper
                    self.sleep_time[j] = 0.0;
                }
                let fr = (self.friction[i] * self.friction[j]).sqrt();
                // Store with the lower index as A so keys are stable whichever body found it.
                let c = if i < j {
                    self.manifold_to_contact(i, j as u32, j as u32, &man, fr)
                } else {
                    self.manifold_to_contact(j, i as u32, i as u32, &man.flipped(), fr)
                };
                self.push_contact(c, m);
            }

            // Ground: support points against the surface under each of them.
            let down = self.reach(i, dt, Some(Vec3::new(0.0, 0.0, -1.0)));
            let man = self.ground_manifold(i, chunks, margin + down);
            if !man.is_empty() {
                let c = self.manifold_to_contact(i, STATIC_BODY_SENTINEL, KEY_GROUND, &man, self.friction[i]);
                self.push_contact(c, m);
            }

            // Walls on the body's storey.
            self.wall_contacts(i, chunks, aabb, margin, dt, m);
        }
    }

    fn obb_of(&self, i: usize) -> Option<Obb> {
        match self.shape[i] {
            Shape3d::Box { half_extents } => Some(Obb::new(self.pos[i], &Mat3::from_quat(self.rot[i]), half_extents)),
            Shape3d::Sphere { .. } => None,
        }
    }

    /// Manifold with normal from `i` to `j`.
    fn collide_bodies(&self, i: usize, j: usize, margin: f32) -> Manifold {
        match (self.shape[i], self.shape[j]) {
            (Shape3d::Sphere { radius: ra }, Shape3d::Sphere { radius: rb }) => {
                collide_spheres(self.pos[i], ra, self.pos[j], rb, margin)
            }
            (Shape3d::Sphere { radius }, Shape3d::Box { .. }) => {
                collide_sphere_box(self.pos[i], radius, &self.obb_of(j).expect("box"), margin)
            }
            (Shape3d::Box { .. }, Shape3d::Sphere { radius }) => {
                collide_sphere_box(self.pos[j], radius, &self.obb_of(i).expect("box"), margin).flipped()
            }
            (Shape3d::Box { .. }, Shape3d::Box { .. }) => {
                collide_boxes(&self.obb_of(i).expect("box"), &self.obb_of(j).expect("box"), margin)
            }
        }
    }

    /// Support points of body `i` toward `-dir_out` (the points that would touch a surface whose
    /// outward normal is `dir_out`), deepest first. Returns how many of `out` are filled.
    fn support_points(&self, i: usize, dir_out: Vec3, out: &mut [Vec3; 8]) -> usize {
        match self.shape[i] {
            Shape3d::Sphere { radius } => {
                out[0] = self.pos[i].sub(dir_out.scale(radius));
                1
            }
            Shape3d::Box { .. } => {
                let verts = self.obb_of(i).expect("box").vertices();
                // keep the 4 lowest along dir_out (a box resting flat touches with 4)
                let mut idx = [0usize, 1, 2, 3, 4, 5, 6, 7];
                idx.sort_unstable_by(|&p, &q| {
                    verts[p].dot(dir_out).partial_cmp(&verts[q].dot(dir_out)).unwrap_or(core::cmp::Ordering::Equal)
                });
                for k in 0..4 {
                    out[k] = verts[idx[k]];
                }
                4
            }
        }
    }

    fn ground_manifold(&self, i: usize, chunks: &ChunkStore, margin: f32) -> Manifold {
        let mut man = Manifold::default();
        let mut pts = [Vec3::ZERO; 8];
        let (_, n_c) = self.terrain.surface_below(chunks, self.pos[i].x, self.pos[i].y, self.pos[i].z);
        let count = self.support_points(i, n_c, &mut pts);
        let mut nsum = Vec3::ZERO;
        let mut k_out = 0;
        let mut found = [(Vec3::ZERO, 0.0f32); 4];
        for p in pts.iter().take(count) {
            let (gz, gn) = self.terrain.surface_below(chunks, p.x, p.y, p.z);
            let sep = (p.z - gz) * gn.z;
            if sep <= margin && k_out < 4 {
                found[k_out] = (Vec3::new(p.x, p.y, p.z - 0.5 * (p.z - gz)), sep);
                nsum = nsum.add(gn);
                k_out += 1;
            }
        }
        if k_out == 0 {
            return man;
        }
        // A -> B normal: from the body down into the ground.
        man.normal = nsum.normalized_or(Vec3::UP).neg();
        for (k, &(p, s)) in found.iter().take(k_out).enumerate() {
            man.points[k] = ManifoldPoint {
                point: p,
                separation: s,
                id: k as u32,
            };
        }
        man.count = k_out;
        man
    }

    fn wall_contacts(&mut self, i: usize, chunks: &ChunkStore, aabb: Aabb3, margin: f32, dt: f32, m: &mut Box3dMetrics) {
        let tx0 = aabb.min.x.floor() as i32;
        let tx1 = aabb.max.x.floor() as i32 + 1;
        let ty0 = aabb.min.y.floor() as i32;
        let ty1 = aabb.max.y.floor() as i32 + 1;
        if tx1 - tx0 > MAX_WALL_SCAN_TILES || ty1 - ty0 > MAX_WALL_SCAN_TILES {
            m.wall_scans_skipped += 1;
            return;
        }
        let storey = self.terrain.storey_of(self.pos[i].z);
        let z_lo = self.terrain.floor_height(storey);
        let z_hi = z_lo + self.terrain.storey_height;
        let c = self.pos[i];
        for ty in ty0..=ty1 {
            for tx in tx0..=tx1 {
                let f = chunks.tile_flags(tx, ty, storey);
                for north in [false, true] {
                    let blocks = if north { edge_blocks_move_n(f) } else { edge_blocks_move_w(f) };
                    if !blocks {
                        continue;
                    }
                    // West edge: plane x = tx over y in [ty, ty+1]. North edge: plane y = ty over x in [tx, tx+1].
                    let (plane, lo, hi, axis_x) = if north {
                        (ty as f32, tx as f32, tx as f32 + 1.0, false)
                    } else {
                        (tx as f32, ty as f32, ty as f32 + 1.0, true)
                    };
                    let cc = if axis_x { c.x } else { c.y };
                    let side = if cc >= plane { 1.0 } else { -1.0 };
                    let out_n = if axis_x { Vec3::new(side, 0.0, 0.0) } else { Vec3::new(0.0, side, 0.0) };
                    let margin = margin + self.reach(i, dt, Some(out_n.neg()));
                    let mut pts = [Vec3::ZERO; 8];
                    let count = self.support_points(i, out_n, &mut pts);
                    let mut man = Manifold {
                        normal: out_n.neg(),
                        ..Manifold::default()
                    };
                    for p in pts.iter().take(count) {
                        let (along, across) = if axis_x { (p.y, p.x) } else { (p.x, p.y) };
                        if along < lo || along > hi || p.z < z_lo || p.z > z_hi {
                            continue;
                        }
                        let sep = (across - plane) * side;
                        if sep <= margin && man.count < 4 {
                            let mid = p.sub(out_n.scale(0.5 * sep));
                            man.points[man.count] = ManifoldPoint {
                                point: mid,
                                separation: sep,
                                id: man.count as u32,
                            };
                            man.count += 1;
                        }
                    }
                    if man.count > 0 {
                        let tile_key = (knox_world::math::mix64(
                            ((tx as u32 as u64) << 33) | ((ty as u32 as u64) << 1) | north as u64,
                        ) as u32)
                            & !KEY_WALL_BIT;
                        let sub = KEY_WALL_BIT | (tile_key & 0x7FFF_FFFE);
                        let ct = self.manifold_to_contact(i, STATIC_BODY_SENTINEL, sub, &man, self.friction[i]);
                        self.push_contact(ct, m);
                    }
                }
            }
        }
    }

    /// Masses, and warm starting from the previous step's matching contact (merge join on `key`).
    fn prepare_contacts(&mut self, _h: f32, m: &mut Box3dMetrics) {
        let mut pj = 0usize;
        for ci in 0..self.contacts.len() {
            let mut c = self.contacts[ci];
            while pj < self.prev_contacts.len() && self.prev_contacts[pj].key < c.key {
                pj += 1;
            }
            let prev = if pj < self.prev_contacts.len() && self.prev_contacts[pj].key == c.key {
                Some(self.prev_contacts[pj])
            } else {
                None
            };
            let a = c.a as usize;
            let (ima, iia) = (self.inv_mass[a], self.inv_inertia_world[a]);
            let (imb, iib) = if c.b == STATIC_BODY_SENTINEL {
                (0.0, Mat3::ZERO)
            } else {
                (self.inv_mass[c.b as usize], self.inv_inertia_world[c.b as usize])
            };
            let static_b = c.b == STATIC_BODY_SENTINEL;
            for k in 0..c.count as usize {
                let p = &mut c.points[k];
                let rb = if static_b { Vec3::ZERO } else { p.rb };
                let eff = |dir: Vec3| -> f32 {
                    let rna = p.ra.cross(dir);
                    let rnb = rb.cross(dir);
                    let kk = ima + imb + rna.dot(iia.mul_vec(rna)) + rnb.dot(iib.mul_vec(rnb));
                    if kk > 0.0 { 1.0 / kk } else { 0.0 }
                };
                p.normal_mass = eff(c.normal);
                p.tangent_mass = [eff(c.tangents[0]), eff(c.tangents[1])];
                if let Some(pc) = prev {
                    // Nearest previous point in A's frame within 5 cm.
                    let mut best = (0.05f32 * 0.05, usize::MAX);
                    for (q, prev_pt) in pc.points.iter().enumerate().take(pc.count as usize) {
                        let d2 = prev_pt.local_a.sub(p.local_a).len_sq();
                        if d2 < best.0 {
                            best = (d2, q);
                        }
                    }
                    if best.1 != usize::MAX {
                        let q = pc.points[best.1];
                        p.normal_impulse = q.normal_impulse;
                        // tangent bases agree when the normal has not turned much
                        if pc.normal.dot(c.normal) > 0.99 {
                            p.tangent_impulse = q.tangent_impulse;
                        }
                        m.warm_started_points += 1;
                    }
                }
            }
            self.contacts[ci] = c;
        }
    }

    #[inline]
    fn anchors_now(&self, c: &Contact, k: usize) -> (Vec3, Vec3, f32) {
        let p = &c.points[k];
        let a = c.a as usize;
        let dqa = self.rot[a].mul(self.start_rot[a].conjugate());
        let ra = dqa.rotate_vec(p.ra);
        let wa = self.pos[a].add(ra);
        let (rb, wb) = if c.b == STATIC_BODY_SENTINEL {
            (Vec3::ZERO, p.rb)
        } else {
            let b = c.b as usize;
            let dqb = self.rot[b].mul(self.start_rot[b].conjugate());
            let rb = dqb.rotate_vec(p.rb);
            (rb, self.pos[b].add(rb))
        };
        // Separation now = initial separation + how far the anchors moved along the normal.
        let wa0 = self.start_pos[a].add(p.ra);
        let wb0 = if c.b == STATIC_BODY_SENTINEL {
            p.rb
        } else {
            self.start_pos[c.b as usize].add(p.rb)
        };
        let s = p.base_separation + wb.sub(wa).sub(wb0.sub(wa0)).dot(c.normal);
        (ra, rb, s)
    }

    #[inline]
    fn apply_pair_impulse(&mut self, a: usize, b: u32, ra: Vec3, rb: Vec3, imp: Vec3) {
        if self.inv_mass[a] > 0.0 {
            self.lin_vel[a] = self.lin_vel[a].sub(imp.scale(self.inv_mass[a]));
            self.ang_vel[a] = self.ang_vel[a].sub(self.inv_inertia_world[a].mul_vec(ra.cross(imp)));
        }
        if b != STATIC_BODY_SENTINEL {
            let b = b as usize;
            if self.inv_mass[b] > 0.0 {
                self.lin_vel[b] = self.lin_vel[b].add(imp.scale(self.inv_mass[b]));
                self.ang_vel[b] = self.ang_vel[b].add(self.inv_inertia_world[b].mul_vec(rb.cross(imp)));
            }
        }
    }

    fn warm_start(&mut self) {
        for color in 0..TOTAL_COLOR_BINS {
            for bi in 0..self.colorer.bins[color].len() {
                let ci = self.colorer.bins[color][bi] as usize;
                let c = self.contacts[ci];
                for k in 0..c.count as usize {
                    let p = c.points[k];
                    if p.normal_impulse == 0.0 && p.tangent_impulse == [0.0, 0.0] {
                        continue;
                    }
                    let (ra, rb, _) = self.anchors_now(&c, k);
                    let imp = c
                        .normal
                        .scale(p.normal_impulse)
                        .add(c.tangents[0].scale(p.tangent_impulse[0]))
                        .add(c.tangents[1].scale(p.tangent_impulse[1]));
                    self.apply_pair_impulse(c.a as usize, c.b, ra, rb, imp);
                }
            }
        }
    }

    #[inline]
    fn rel_vel(&self, c: &Contact, ra: Vec3, rb: Vec3) -> Vec3 {
        let a = c.a as usize;
        let va = self.lin_vel[a].add(self.ang_vel[a].cross(ra));
        let vb = if c.b == STATIC_BODY_SENTINEL {
            Vec3::ZERO
        } else {
            let b = c.b as usize;
            self.lin_vel[b].add(self.ang_vel[b].cross(rb))
        };
        vb.sub(va)
    }

    fn solve_contacts(&mut self, h: f32, soft: SoftStep, use_bias: bool) {
        let inv_h = 1.0 / h;
        for color in 0..TOTAL_COLOR_BINS {
            for bi in 0..self.colorer.bins[color].len() {
                let ci = self.colorer.bins[color][bi] as usize;
                let mut c = self.contacts[ci];
                let a = c.a as usize;
                if !self.awake[a] && (c.b == STATIC_BODY_SENTINEL || !self.awake[c.b as usize]) {
                    continue;
                }
                for k in 0..c.count as usize {
                    let (ra, rb, s) = self.anchors_now(&c, k);
                    let (bias, mass_scale, impulse_scale) = if s > 0.0 {
                        (s * inv_h, 1.0, 0.0) // speculative: allow closing exactly the gap
                    } else if use_bias {
                        ((soft.bias_rate * s).max(-self.max_push_out), soft.mass_coeff, soft.impulse_coeff)
                    } else {
                        (0.0, 1.0, 0.0)
                    };
                    // n points A -> B; vn < 0 means closing. A positive impulse pushes B along +n.
                    let vn = self.rel_vel(&c, ra, rb).dot(c.normal);
                    let p = &mut c.points[k];
                    let imp = -p.normal_mass * mass_scale * (vn + bias) - impulse_scale * p.normal_impulse;
                    let new_total = (p.normal_impulse + imp).max(0.0);
                    let applied = new_total - p.normal_impulse;
                    p.normal_impulse = new_total;
                    let (ra_k, rb_k) = (ra, rb);
                    let (aa, bb) = (c.a as usize, c.b);
                    self.apply_pair_impulse(aa, bb, ra_k, rb_k, c.normal.scale(applied));

                    // Friction (Coulomb, clamped by the current normal impulse).
                    let max_f = c.friction * c.points[k].normal_impulse;
                    for t in 0..2 {
                        let dir = c.tangents[t];
                        let vt = self.rel_vel(&c, ra_k, rb_k).dot(dir);
                        let p = &mut c.points[k];
                        let lam = p.tangent_mass[t] * vt; // impulse on B along -dir to stop sliding
                        let old = p.tangent_impulse[t];
                        let new_t = (old - lam).clamp(-max_f, max_f);
                        p.tangent_impulse[t] = new_t;
                        let d = new_t - old;
                        self.apply_pair_impulse(aa, bb, ra_k, rb_k, dir.scale(d));
                    }
                }
                self.contacts[ci] = c;
            }
        }
    }

    fn find_root(parent: &mut [u32], mut i: u32) -> u32 {
        while parent[i as usize] != i {
            let p = parent[i as usize];
            parent[i as usize] = parent[p as usize];
            i = p;
        }
        i
    }

    fn update_sleep(&mut self, dt: f32, m: &mut Box3dMetrics) {
        let n = self.n;
        for i in 0..n {
            self.island_parent[i] = i as u32;
            self.island_min_sleep[i] = f32::INFINITY;
        }
        for c in &self.contacts {
            if c.b == STATIC_BODY_SENTINEL {
                continue;
            }
            let (a, b) = (c.a as usize, c.b as usize);
            if self.inv_mass[a] <= 0.0 || self.inv_mass[b] <= 0.0 {
                continue;
            }
            let touching = c.points[..c.count as usize].iter().any(|p| p.base_separation < 0.01);
            if !touching {
                continue;
            }
            let ra = Self::find_root(&mut self.island_parent, a as u32);
            let rb = Self::find_root(&mut self.island_parent, b as u32);
            if ra != rb {
                let (lo, hi) = if ra < rb { (ra, rb) } else { (rb, ra) };
                self.island_parent[hi as usize] = lo;
            }
        }
        let sl2 = self.sleep_linear * self.sleep_linear;
        let sa2 = self.sleep_angular * self.sleep_angular;
        for i in 0..n {
            if self.inv_mass[i] <= 0.0 {
                continue;
            }
            if self.awake[i] {
                if self.lin_vel[i].len_sq() < sl2 && self.ang_vel[i].len_sq() < sa2 {
                    self.sleep_time[i] += dt;
                } else {
                    self.sleep_time[i] = 0.0;
                }
            }
            let r = Self::find_root(&mut self.island_parent, i as u32) as usize;
            let t = if self.awake[i] { self.sleep_time[i] } else { f32::INFINITY };
            if t < self.island_min_sleep[r] {
                self.island_min_sleep[r] = t;
            }
        }
        // Vehicles under input never sleep.
        for v in &self.vehicles {
            let b = v.body_idx as usize;
            if v.active && v.has_input() && b < n {
                let r = Self::find_root(&mut self.island_parent, b as u32) as usize;
                self.island_min_sleep[r] = 0.0;
            }
        }
        for i in 0..n {
            if self.inv_mass[i] <= 0.0 {
                continue;
            }
            let r = Self::find_root(&mut self.island_parent, i as u32) as usize;
            if r == i {
                m.islands += 1;
            }
            if self.awake[i] && self.island_min_sleep[r] >= self.time_to_sleep {
                self.awake[i] = false;
                self.lin_vel[i] = Vec3::ZERO;
                self.ang_vel[i] = Vec3::ZERO;
            }
            if self.awake[i] {
                m.active_bodies += 1;
            } else {
                m.sleeping_bodies += 1;
            }
        }
    }

    /// Resolves a hit between body `body` and an agent standing at `feet` (vertical capsule of
    /// `radius` and `height`, mass `agent_mass`, velocity `agent_vel`), with restitution `e`.
    /// The impulse is applied to the body here; the caller applies `impulse` / `agent_vel_after`
    /// to the agent. Linear momentum of body + agent is conserved exactly by construction.
    #[allow(clippy::too_many_arguments)]
    pub fn impact_agent(
        &mut self,
        body: usize,
        feet: Vec3,
        radius: f32,
        height: f32,
        agent_mass: f32,
        agent_vel: Vec3,
        restitution: f32,
    ) -> Option<AgentImpact> {
        if body >= self.n || agent_mass.is_nan() || agent_mass <= 0.0 || !feet.is_finite() || !agent_vel.is_finite() {
            return None;
        }
        let z_lo = feet.z + radius;
        let z_hi = (feet.z + height - radius).max(z_lo);
        // Closest points between the agent's axis segment and the body (two refinement passes).
        let mut axis_pt = Vec3::new(feet.x, feet.y, self.pos[body].z.clamp(z_lo, z_hi));
        let (mut q, mut inside);
        let obb = self.obb_of(body);
        let closest = |p: Vec3| -> (Vec3, bool) {
            match (&obb, self.shape[body]) {
                (Some(o), _) => o.closest_point(p),
                (None, Shape3d::Sphere { radius: r }) => {
                    let d = p.sub(self.pos[body]);
                    let l = d.len();
                    if l <= r {
                        (p, true)
                    } else {
                        (self.pos[body].add(d.scale(r / l)), false)
                    }
                }
                _ => (p, false),
            }
        };
        (q, inside) = closest(axis_pt);
        for _ in 0..2 {
            axis_pt.z = q.z.clamp(z_lo, z_hi);
            (q, inside) = closest(axis_pt);
        }
        let (normal, penetration) = if !inside {
            let d = axis_pt.sub(q);
            let dist = d.len();
            if dist >= radius || dist < 1e-7 {
                return None;
            }
            (d.scale(1.0 / dist), radius - dist)
        } else {
            // Axis inside the body: leave horizontally through the nearest side face.
            let d = axis_pt.sub(self.pos[body]);
            let mut n = Vec3::new(d.x, d.y, 0.0).normalized_or(Vec3::new(1.0, 0.0, 0.0));
            let mut depth = radius;
            if let Some(o) = &obb {
                let mut best = f32::INFINITY;
                for k in 0..3 {
                    let ax = o.axes[k];
                    let horiz = Vec3::new(ax.x, ax.y, 0.0);
                    if horiz.len_sq() < 0.25 {
                        continue; // mostly vertical axis: not a side face
                    }
                    let l = d.dot(ax);
                    let pen = o.half[k] - l.abs();
                    if pen < best {
                        best = pen;
                        n = ax.scale(if l >= 0.0 { 1.0 } else { -1.0 });
                    }
                }
                depth = best + radius;
            }
            (n, depth)
        };
        let r_arm = q.sub(self.pos[body]);
        let v_pt = self.lin_vel[body].add(self.ang_vel[body].cross(r_arm));
        let vn = agent_vel.sub(v_pt).dot(normal); // < 0: closing
        let inv_ma = 1.0 / agent_mass;
        let rn = r_arm.cross(normal);
        let k = inv_ma + self.inv_mass[body] + rn.dot(self.inv_inertia_world[body].mul_vec(rn));
        let j = if vn < 0.0 && k > 0.0 {
            -(1.0 + restitution.clamp(0.0, 1.0)) * vn / k
        } else {
            0.0
        };
        let imp = normal.scale(j);
        if j > 0.0 && self.inv_mass[body] > 0.0 {
            self.lin_vel[body] = self.lin_vel[body].sub(imp.scale(self.inv_mass[body]));
            self.ang_vel[body] = self.ang_vel[body].sub(self.inv_inertia_world[body].mul_vec(r_arm.cross(imp)));
            self.wake(body);
        }
        Some(AgentImpact {
            impulse: imp,
            agent_vel_after: agent_vel.add(imp.scale(inv_ma)),
            normal,
            closing_speed: (-vn).max(0.0),
            penetration,
            point: q,
        })
    }

    /// Appends the complete dynamic state: bodies, vehicles, and the contacts with their
    /// accumulated impulses (they warm-start the next step, so a bit-exact resume needs them).
    /// The broadphase tree, colouring and islands are rebuilt from this on load.
    pub fn encode_state(&self, out: &mut Vec<u8>) {
        fn f(out: &mut Vec<u8>, v: f32) {
            out.extend_from_slice(&v.to_bits().to_le_bytes());
        }
        fn v3(out: &mut Vec<u8>, v: Vec3) {
            f(out, v.x);
            f(out, v.y);
            f(out, v.z);
        }
        fn u(out: &mut Vec<u8>, v: u32) {
            out.extend_from_slice(&v.to_le_bytes());
        }
        u(out, self.n as u32);
        u(out, self.next_id);
        for i in 0..self.n {
            u(out, self.id[i]);
            v3(out, self.pos[i]);
            let q = self.rot[i];
            for c in [q.x, q.y, q.z, q.w] {
                f(out, c);
            }
            v3(out, self.lin_vel[i]);
            v3(out, self.ang_vel[i]);
            f(out, self.inv_mass[i]);
            v3(out, self.inv_inertia_local[i]);
            match self.shape[i] {
                Shape3d::Sphere { radius } => {
                    out.push(0);
                    v3(out, Vec3::new(radius, 0.0, 0.0));
                }
                Shape3d::Box { half_extents } => {
                    out.push(1);
                    v3(out, half_extents);
                }
            }
            f(out, self.friction[i]);
            f(out, self.sleep_time[i]);
            out.push(self.awake[i] as u8);
        }
        u(out, self.vehicles.len() as u32);
        for v in &self.vehicles {
            u(out, v.id);
            u(out, v.body_idx);
            out.push(v.active as u8);
            for x in [v.throttle, v.steer_rad, v.brake, v.engine_force_n, v.brake_force_n, v.max_speed_mps, v.tire_mu, v.rolling_resistance, v.roll_influence] {
                f(out, x);
            }
            for w in 0..NUM_WHEELS {
                let ws = v.wheels[w];
                v3(out, ws.mount_local);
                for x in [ws.rest_length, ws.wheel_radius, ws.suspension_hertz, ws.suspension_zeta, v.tire_inflation[w]] {
                    f(out, x);
                }
                out.push(ws.steerable as u8 | ((ws.driven as u8) << 1));
            }
        }
        u(out, self.contacts.len() as u32);
        for c in &self.contacts {
            out.extend_from_slice(&c.key.to_le_bytes());
            u(out, c.a);
            u(out, c.b);
            v3(out, c.normal);
            f(out, c.friction);
            out.push(c.count);
            for p in &c.points[..c.count as usize] {
                v3(out, p.ra);
                v3(out, p.rb);
                v3(out, p.local_a);
                for x in [p.base_separation, p.normal_mass, p.tangent_mass[0], p.tangent_mass[1], p.normal_impulse, p.tangent_impulse[0], p.tangent_impulse[1]] {
                    f(out, x);
                }
            }
        }
    }

    /// Restores `encode_state` output into this world (same or larger capacity; terrain and
    /// tuning are kept). Returns the number of bytes consumed. Allocates (load time only).
    pub fn decode_state(&mut self, bytes: &[u8]) -> Result<usize, String> {
        struct R<'a> {
            b: &'a [u8],
            p: usize,
        }
        impl R<'_> {
            fn u(&mut self) -> Result<u32, String> {
                let s = self.b.get(self.p..self.p + 4).ok_or("truncated physics section")?;
                self.p += 4;
                Ok(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
            }
            fn u64(&mut self) -> Result<u64, String> {
                Ok(self.u()? as u64 | ((self.u()? as u64) << 32))
            }
            fn f(&mut self) -> Result<f32, String> {
                Ok(f32::from_bits(self.u()?))
            }
            fn v3(&mut self) -> Result<Vec3, String> {
                Ok(Vec3::new(self.f()?, self.f()?, self.f()?))
            }
            fn b(&mut self) -> Result<u8, String> {
                let v = *self.b.get(self.p).ok_or("truncated physics section")?;
                self.p += 1;
                Ok(v)
            }
        }
        let mut r = R { b: bytes, p: 0 };
        let n = r.u()? as usize;
        if n > self.capacity {
            return Err(format!("snapshot has {n} bodies, world capacity is {}", self.capacity));
        }
        self.next_id = r.u()?;
        self.bvh = DynamicBvh::with_capacity(self.capacity);
        self.n = 0;
        for i in 0..n {
            self.id[i] = r.u()?;
            self.pos[i] = r.v3()?;
            self.rot[i] = Quat { x: r.f()?, y: r.f()?, z: r.f()?, w: r.f()? };
            self.lin_vel[i] = r.v3()?;
            self.ang_vel[i] = r.v3()?;
            self.inv_mass[i] = r.f()?;
            self.inv_inertia_local[i] = r.v3()?;
            let tag = r.b()?;
            let e = r.v3()?;
            self.shape[i] = match tag {
                0 => Shape3d::Sphere { radius: e.x },
                1 => Shape3d::Box { half_extents: e },
                _ => return Err("bad shape tag".into()),
            };
            self.friction[i] = r.f()?;
            self.sleep_time[i] = r.f()?;
            self.awake[i] = r.b()? != 0;
            self.inv_inertia_world[i] = Mat3::rotate_diagonal(&Mat3::from_quat(self.rot[i]), self.inv_inertia_local[i]);
            let aabb = self.shape[i].world_aabb(self.pos[i], self.rot[i]);
            self.proxy[i] = self.bvh.insert_proxy(aabb, i as u32).ok_or("broadphase full")?;
            self.n += 1;
        }
        let nv = r.u()? as usize;
        if nv > self.vehicles.capacity() {
            return Err(format!("snapshot has {nv} vehicles, capacity is {}", self.vehicles.capacity()));
        }
        self.vehicles.clear();
        for _ in 0..nv {
            let id = r.u()?;
            let body = r.u()?;
            if body as usize >= n {
                return Err("vehicle body out of range".into());
            }
            let mut v = RaycastVehicle::sedan(id, body);
            v.active = r.b()? != 0;
            v.throttle = r.f()?;
            v.steer_rad = r.f()?;
            v.brake = r.f()?;
            v.engine_force_n = r.f()?;
            v.brake_force_n = r.f()?;
            v.max_speed_mps = r.f()?;
            v.tire_mu = r.f()?;
            v.rolling_resistance = r.f()?;
            v.roll_influence = r.f()?;
            for w in 0..NUM_WHEELS {
                v.wheels[w].mount_local = r.v3()?;
                v.wheels[w].rest_length = r.f()?;
                v.wheels[w].wheel_radius = r.f()?;
                v.wheels[w].suspension_hertz = r.f()?;
                v.wheels[w].suspension_zeta = r.f()?;
                v.tire_inflation[w] = r.f()?;
                let fl = r.b()?;
                v.wheels[w].steerable = fl & 1 != 0;
                v.wheels[w].driven = fl & 2 != 0;
            }
            self.vehicles.push(v);
        }
        let nc = r.u()? as usize;
        if nc > self.contacts.capacity() {
            return Err("too many contacts for this world".into());
        }
        self.contacts.clear();
        self.prev_contacts.clear();
        for _ in 0..nc {
            let key = r.u64()?;
            let a = r.u()?;
            let b = r.u()?;
            let normal = r.v3()?;
            let friction = r.f()?;
            let count = r.b()?.min(4);
            let mut c = Contact {
                key,
                a,
                b,
                normal,
                tangents: tangent_basis(normal),
                friction,
                count,
                points: [ContactPoint::default(); 4],
            };
            for p in &mut c.points[..count as usize] {
                p.ra = r.v3()?;
                p.rb = r.v3()?;
                p.local_a = r.v3()?;
                p.base_separation = r.f()?;
                p.normal_mass = r.f()?;
                p.tangent_mass = [r.f()?, r.f()?];
                p.normal_impulse = r.f()?;
                p.tangent_impulse = [r.f()?, r.f()?];
            }
            self.contacts.push(c);
        }
        Ok(r.p)
    }

    /// Checks the colouring invariant of the current step's contacts (test and debug aid).
    pub fn audit_coloring(&self) -> Result<(), String> {
        self.colorer.audit_coloring(self.n, &self.constraint_pairs)
    }
}

#[cfg(test)]
mod tests;
