//! Four-wheel raycast vehicle (the role `zombie.core.physics.Bullet` / `libPZBullet` plays for the
//! game's cars), stepped inside `Box3dWorld`'s substeps.
//!
//! Per wheel and substep:
//! - **Suspension**: a vertical ray from the strut mount to the ground under it
//!   (`Terrain::surface_below`: heightfield or building floor). The strut is a spring-damper
//!   tuned by natural frequency and damping ratio on a quarter of the chassis mass
//!   (`k = m/4 * w^2`, `c = 2 * zeta * m/4 * w`), so its bounce frequency does not depend on the
//!   car's mass. It pushes only (no pull) along the ground normal.
//! - **Steering**: Ackermann geometry. `steer_rad` is the angle of a virtual centre wheel; each
//!   front wheel points perpendicular to the line from the common turn centre on the rear axle.
//! - **Tyre**: drive, brake and rolling resistance along the wheel, slip cancellation across it,
//!   both limited together by a friction circle `mu * N` (a flat tyre has less grip and more drag).
//!
//! Tyre forces are applied at the contact patch with the patch height pulled toward the centre of
//! mass by `roll_influence` (a standard raycast-vehicle device that keeps a box-shaped chassis from
//! rolling over in ordinary cornering).

use knox_world::ChunkStore;
use knox_world::math::sin_cos_det;

use crate::math::{Mat3, Quat, Vec3};
use crate::terrain::Terrain;
use std::ops::{Add, Sub};

pub const NUM_WHEELS: usize = 4;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WheelSpec {
    /// Strut mount in chassis coordinates `(x forward, y left, z up)`, metres.
    pub mount_local: Vec3,
    pub rest_length: f32,
    pub wheel_radius: f32,
    pub suspension_hertz: f32,
    pub suspension_zeta: f32,
    pub steerable: bool,
    pub driven: bool,
    /// Bullet's raycast-vehicle suspension in place of knox's corner spring (`None`: knox's).
    pub bullet: Option<BulletSuspension>,
}

/// Bullet's raycast-vehicle suspension (`btRaycastVehicle::updateSuspension` and `rayCast`, bullet3,
/// zlib licence, read in place, no code taken; `<notes>/NOTE-box3d-vs-game.md`): per wheel in contact,
/// `F = (stiffness x (rest - length) - damping x v_up) x chassis mass`, the WHOLE mass on each wheel,
/// pushing only, with `damping` the compression coefficient while the strut shortens and the
/// relaxation one while it lengthens; the length clamped to rest +- `max_travel_m` (so at the stop the
/// spring saturates and the wheel stays in contact: the chassis may sink further); the force capped at
/// `max_force_n` (Bullet's `m_maxSuspensionForce`, 6000 by default).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BulletSuspension {
    pub stiffness: f32,
    pub damping_compression: f32,
    pub damping_relaxation: f32,
    pub max_travel_m: f32,
    pub max_force_n: f32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RaycastVehicle {
    pub id: u32,
    pub body_idx: u32,
    pub active: bool,
    pub throttle: f32,  // -1.0..=1.0
    pub steer_rad: f32, // virtual centre-wheel angle, -0.62..=0.62
    pub brake: f32,     // 0.0..=1.0
    pub engine_force_n: f32,
    pub brake_force_n: f32,
    pub max_speed_mps: f32,
    pub tire_mu: f32,
    pub rolling_resistance: f32,
    pub roll_influence: f32,
    pub wheels: [WheelSpec; NUM_WHEELS],
    /// 1.0 = full, 0.0 = flat (`Bullet.setTireInflation`).
    pub tire_inflation: [f32; NUM_WHEELS],
    pub wheel_contact: [bool; NUM_WHEELS],
    pub compression_m: [f32; NUM_WHEELS],
    pub normal_force_n: [f32; NUM_WHEELS],
    /// World-space unit heading of each wheel at the last substep (diagnostics, tests).
    pub wheel_heading: [Vec3; NUM_WHEELS],
}

impl RaycastVehicle {
    /// A Project Zomboid-sized sedan: about 1,450 kg, 4.4 m x 1.85 m, rear-wheel drive.
    pub fn sedan(id: u32, body_idx: u32) -> Self {
        let mk = |fx: f32, ly: f32, steerable: bool, driven: bool| WheelSpec {
            mount_local: Vec3::new(fx, ly, -0.15),
            rest_length: 0.42,
            wheel_radius: 0.34,
            suspension_hertz: 1.6,
            suspension_zeta: 0.55,
            steerable,
            driven,
            bullet: None,
        };
        Self {
            id,
            body_idx,
            active: true,
            throttle: 0.0,
            steer_rad: 0.0,
            brake: 0.0,
            engine_force_n: 8_200.0,
            brake_force_n: 14_000.0,
            max_speed_mps: 33.5, // ~120 km/h
            tire_mu: 0.95,
            rolling_resistance: 0.015,
            roll_influence: 0.25,
            wheels: [
                mk(1.42, 0.82, true, false),   // FL
                mk(1.42, -0.82, true, false),  // FR
                mk(-1.38, 0.82, false, true),  // RL
                mk(-1.38, -0.82, false, true), // RR
            ],
            tire_inflation: [1.0; NUM_WHEELS],
            wheel_contact: [false; NUM_WHEELS],
            compression_m: [0.0; NUM_WHEELS],
            normal_force_n: [0.0; NUM_WHEELS],
            wheel_heading: [Vec3::new(1.0, 0.0, 0.0); NUM_WHEELS],
        }
    }

    pub fn control(&mut self, throttle: f32, steer_rad: f32, brake: f32) {
        if throttle.is_finite() && steer_rad.is_finite() && brake.is_finite() {
            self.throttle = throttle.clamp(-1.0, 1.0);
            self.steer_rad = steer_rad.clamp(-0.62, 0.62);
            self.brake = brake.clamp(0.0, 1.0);
        }
    }

    #[inline]
    pub fn has_input(&self) -> bool {
        self.throttle.abs() > 1e-3 || self.steer_rad.abs() > 1e-3 || self.brake > 1e-3
    }

    pub fn set_tire_inflation(&mut self, wheel: usize, inflation: f32) {
        if wheel < NUM_WHEELS && inflation.is_finite() {
            self.tire_inflation[wheel] = inflation.clamp(0.0, 1.0);
        }
    }

    /// Chassis-frame heading of wheel `w` under Ackermann steering.
    fn local_heading(&self, w: usize) -> Vec3 {
        let spec = self.wheels[w];
        if !spec.steerable || self.steer_rad.abs() < 1e-4 {
            return Vec3::new(1.0, 0.0, 0.0);
        }
        let rear_x = self
            .wheels
            .iter()
            .filter(|s| !s.steerable)
            .map(|s| s.mount_local.x)
            .sum::<f32>()
            / self.wheels.iter().filter(|s| !s.steerable).count().max(1) as f32;
        let wheelbase = (spec.mount_local.x - rear_x).max(0.5);
        let (s, c) = sin_cos_det(self.steer_rad);
        let turn_r = wheelbase * c / s; // signed: > 0 turning left (+y)
        let sign = if turn_r > 0.0 { 1.0 } else { -1.0 };
        Vec3::new(sign * (turn_r - spec.mount_local.y), sign * wheelbase, 0.0)
            .normalized_or(Vec3::new(1.0, 0.0, 0.0))
    }

    /// One substep of suspension and tyre impulses on the chassis velocity (no allocation).
    /// `swap_sides` alternates the order in which left and right wheels act (pass the substep parity).
    #[allow(clippy::too_many_arguments)]
    pub fn step_wheels(
        &mut self,
        h: f32,
        terrain: &Terrain,
        chunks: &ChunkStore,
        chassis_pos: Vec3,
        chassis_rot: Quat,
        inv_mass: f32,
        inv_inertia_world: &Mat3,
        lin_vel: &mut Vec3,
        ang_vel: &mut Vec3,
        swap_sides: bool,
    ) {
        if !self.active || inv_mass <= 0.0 || h <= 0.0 {
            return;
        }
        let corner_mass = 0.25 / inv_mass;
        let apply = |lv: &mut Vec3, av: &mut Vec3, r: Vec3, p: Vec3| {
            *lv = lv.add(p.scale(inv_mass));
            *av = av.add(inv_inertia_world.mul_vec(r.cross(p)));
        };
        let eff_mass = |r: Vec3, dir: Vec3| -> f32 {
            let rc = r.cross(dir);
            1.0 / (inv_mass + rc.dot(inv_inertia_world.mul_vec(rc))).max(1e-9)
        };

        // Impulses are applied wheel after wheel; alternating the left/right order every substep
        // keeps a left turn the mirror image of a right turn (no side always goes first).
        const ORDER: [[usize; NUM_WHEELS]; 2] = [[0, 1, 2, 3], [1, 0, 3, 2]];
        for &w in &ORDER[swap_sides as usize] {
            let spec = self.wheels[w];
            let inflation = self.tire_inflation[w];
            let radius = spec.wheel_radius * (0.65 + 0.35 * inflation);
            let mount = chassis_pos.add(chassis_rot.rotate_vec(spec.mount_local));
            let (gz, gn) = terrain.surface_below(chunks, mount.x, mount.y, mount.z);
            let dist = mount.z - gz;
            let max_len = spec.rest_length + radius;
            if dist >= max_len || dist < -0.5 {
                self.wheel_contact[w] = false;
                self.compression_m[w] = 0.0;
                self.normal_force_n[w] = 0.0;
                continue;
            }
            self.wheel_contact[w] = true;
            let comp = match spec.bullet {
                // Bullet's length is clamped to rest +- travel: past the stop the spring stays
                // saturated (the chassis may sink further; the wheel keeps its contact).
                Some(b) => (max_len - dist).min(b.max_travel_m),
                None => (max_len - dist).min(spec.rest_length + 0.05),
            };
            self.compression_m[w] = comp;

            let patch = Vec3::new(mount.x, mount.y, gz);
            let r = patch.sub(chassis_pos);
            // Tyre forces act at the patch raised toward the centre of mass (roll influence).
            let r_tyre = Vec3::new(r.x, r.y, r.z * self.roll_influence);

            // Suspension spring-damper along the ground normal.
            let v_patch = lin_vel.add(ang_vel.cross(r));
            let closing = -v_patch.dot(gn);
            let force = match spec.bullet {
                Some(b) => {
                    let mass = 1.0 / inv_mass;
                    let damping = if closing > 0.0 { b.damping_compression } else { b.damping_relaxation };
                    ((b.stiffness * comp + damping * closing) * mass).clamp(0.0, b.max_force_n)
                }
                None => {
                    let omega = core::f32::consts::TAU * spec.suspension_hertz;
                    let k = corner_mass * omega * omega;
                    let c = 2.0 * spec.suspension_zeta * corner_mass * omega;
                    (k * comp + c * closing).max(0.0)
                }
            };
            self.normal_force_n[w] = force;
            apply(lin_vel, ang_vel, r, gn.scale(force * h));

            // Wheel axes on the ground plane.
            let heading = chassis_rot.rotate_vec(self.local_heading(w));
            let fwd = heading.sub(gn.scale(heading.dot(gn))).normalized_or(Vec3::new(1.0, 0.0, 0.0));
            let lat = gn.cross(fwd).normalized_or(Vec3::new(0.0, 1.0, 0.0));
            self.wheel_heading[w] = fwd;

            let v_patch = lin_vel.add(ang_vel.cross(r_tyre));
            let v_fwd = v_patch.dot(fwd);
            let v_lat = v_patch.dot(lat);
            let m_fwd = eff_mass(r_tyre, fwd);
            let m_lat = eff_mass(r_tyre, lat);

            let mut j_fwd = 0.0f32;
            if spec.driven && (v_fwd * self.throttle.signum() < self.max_speed_mps) {
                let driven = self.wheels.iter().filter(|s| s.driven).count().max(1) as f32;
                j_fwd += self.throttle * self.engine_force_n / driven * h;
            }
            let rolling = self.rolling_resistance * (1.0 + 9.0 * (1.0 - inflation)) * force * h;
            let brake = self.brake * self.brake_force_n * 0.25 * h;
            // Brake and rolling drag oppose the patch's forward speed but never reverse it.
            let stop = m_fwd * v_fwd.abs();
            j_fwd -= v_fwd.signum() * (brake + rolling).min(stop);
            let j_lat = -v_lat * m_lat;

            // Friction circle.
            let limit = self.tire_mu * (0.55 + 0.45 * inflation) * force * h;
            let mag = (j_fwd * j_fwd + j_lat * j_lat).sqrt();
            let scale = if mag > limit && mag > 0.0 { limit / mag } else { 1.0 };
            apply(lin_vel, ang_vel, r_tyre, fwd.scale(j_fwd * scale).add(lat.scale(j_lat * scale)));
        }
    }
}
