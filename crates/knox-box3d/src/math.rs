//! SIMD-friendly 3D linear algebra and Erin Catto's `SoftStep` (`TGS_Soft`) mass-independent
//! soft constraint coefficient generator.

use knox_world::math::sin_cos_det;
use std::ops::{Add, Mul, Sub};

#[repr(align(16))]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Vec3 {
    pub x: f32,
    pub y: f32,
    pub z: f32,
    pub _pad: f32,
}

impl Vec3 {
    pub const ZERO: Self = Self::new(0.0, 0.0, 0.0);
    pub const UP: Self = Self::new(0.0, 0.0, 1.0);

    #[inline]
    pub const fn new(x: f32, y: f32, z: f32) -> Self {
        Self { x, y, z, _pad: 0.0 }
    }

    #[inline]
    pub fn scale(self, s: f32) -> Self {
        Self::new(self.x * s, self.y * s, self.z * s)
    }

    #[inline]
    pub fn dot(self, o: Self) -> f32 {
        self.x * o.x + self.y * o.y + self.z * o.z
    }

    #[inline]
    pub fn cross(self, o: Self) -> Self {
        Self::new(
            self.y * o.z - self.z * o.y,
            self.z * o.x - self.x * o.z,
            self.x * o.y - self.y * o.x,
        )
    }

    #[inline]
    pub fn len_sq(self) -> f32 {
        self.dot(self)
    }

    #[inline]
    pub fn len(self) -> f32 {
        self.len_sq().sqrt()
    }

    #[inline]
    pub fn normalized_or(self, fallback: Self) -> Self {
        let l2 = self.len_sq();
        if l2 > 1e-12 {
            self.scale(1.0 / l2.sqrt())
        } else {
            fallback
        }
    }

    #[inline]
    pub fn abs(self) -> Self {
        Self::new(self.x.abs(), self.y.abs(), self.z.abs())
    }

    #[inline]
    pub fn is_finite(self) -> bool {
        self.x.is_finite() && self.y.is_finite() && self.z.is_finite()
    }

    #[inline]
    pub fn min(self, o: Self) -> Self {
        Self::new(self.x.min(o.x), self.y.min(o.y), self.z.min(o.z))
    }

    #[inline]
    pub fn max(self, o: Self) -> Self {
        Self::new(self.x.max(o.x), self.y.max(o.y), self.z.max(o.z))
    }
}

impl std::ops::Add for Vec3 {
    type Output = Self;

    #[inline]
    fn add(self, o: Self) -> Self {
        Self::new(self.x + o.x, self.y + o.y, self.z + o.z)
    }
}

impl std::ops::Sub for Vec3 {
    type Output = Self;

    #[inline]
    fn sub(self, o: Self) -> Self {
        Self::new(self.x - o.x, self.y - o.y, self.z - o.z)
    }
}

impl std::ops::Neg for Vec3 {
    type Output = Self;

    #[inline]
    fn neg(self) -> Self {
        Self::new(-self.x, -self.y, -self.z)
    }
}

#[repr(align(16))]
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Quat {
    pub x: f32,
    pub y: f32,
    pub z: f32,
    pub w: f32,
}

impl Default for Quat {
    fn default() -> Self {
        Self::IDENTITY
    }
}

impl Quat {
    pub const IDENTITY: Self = Self {
        x: 0.0,
        y: 0.0,
        z: 0.0,
        w: 1.0,
    };

    #[inline]
    pub fn from_yaw(yaw_rad: f32) -> Self {
        let (s, c) = sin_cos_det(yaw_rad * 0.5);
        Self {
            x: 0.0,
            y: 0.0,
            z: s,
            w: c,
        }
        .normalize()
    }

    /// Rotation of `angle_rad` about `axis` (normalised here).
    #[inline]
    pub fn from_axis_angle(axis: Vec3, angle_rad: f32) -> Self {
        let a = axis.normalized_or(Vec3::UP);
        let (s, c) = sin_cos_det(angle_rad * 0.5);
        Self {
            x: a.x * s,
            y: a.y * s,
            z: a.z * s,
            w: c,
        }
        .normalize()
    }

    #[inline]
    pub fn normalize(self) -> Self {
        let n2 = self.x * self.x + self.y * self.y + self.z * self.z + self.w * self.w;
        if n2 > 1e-12 {
            let inv = 1.0 / n2.sqrt();
            Self {
                x: self.x * inv,
                y: self.y * inv,
                z: self.z * inv,
                w: self.w * inv,
            }
        } else {
            Self::IDENTITY
        }
    }

    #[inline]
    pub fn conjugate(self) -> Self {
        Self {
            x: -self.x,
            y: -self.y,
            z: -self.z,
            w: self.w,
        }
    }

    #[inline]
    pub fn rotate_vec(self, v: Vec3) -> Vec3 {
        let qv = Vec3::new(self.x, self.y, self.z);
        let t = qv.cross(v).scale(2.0);
        v.add(t.scale(self.w)).add(qv.cross(t))
    }

    /// First-order symplectic orientation integration `q' = normalize(q + 0.5 * dt * omega * q)`.
    #[inline]
    pub fn integrate_angular(self, ang_vel: Vec3, dt: f32) -> Self {
        let half_dt = 0.5 * dt;
        let dq = Self {
            x: ang_vel.x * half_dt,
            y: ang_vel.y * half_dt,
            z: ang_vel.z * half_dt,
            w: 0.0,
        }
        .mul(self);
        Self {
            x: self.x + dq.x,
            y: self.y + dq.y,
            z: self.z + dq.z,
            w: self.w + dq.w,
        }
        .normalize()
    }
}

impl std::ops::Mul for Quat {
    type Output = Self;

    #[inline]
    fn mul(self, r: Self) -> Self {
        Self {
            x: self.w * r.x + self.x * r.w + self.y * r.z - self.z * r.y,
            y: self.w * r.y - self.x * r.z + self.y * r.w + self.z * r.x,
            z: self.w * r.z + self.x * r.y - self.y * r.x + self.z * r.w,
            w: self.w * r.w - self.x * r.x - self.y * r.y - self.z * r.z,
        }
    }
}

/// Row-major 3x3 matrix (rotation matrices and world-space inverse inertia tensors).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Mat3 {
    pub r0: Vec3,
    pub r1: Vec3,
    pub r2: Vec3,
}

impl Default for Mat3 {
    fn default() -> Self {
        Self::ZERO
    }
}

impl Mat3 {
    pub const ZERO: Self = Self {
        r0: Vec3::ZERO,
        r1: Vec3::ZERO,
        r2: Vec3::ZERO,
    };
    pub const IDENTITY: Self = Self {
        r0: Vec3::new(1.0, 0.0, 0.0),
        r1: Vec3::new(0.0, 1.0, 0.0),
        r2: Vec3::new(0.0, 0.0, 1.0),
    };

    /// Rotation matrix of a unit quaternion; its columns are the rotated local axes.
    #[inline]
    pub fn from_quat(q: Quat) -> Self {
        let (x, y, z, w) = (q.x, q.y, q.z, q.w);
        let (xx, yy, zz) = (x * x, y * y, z * z);
        let (xy, xz, yz) = (x * y, x * z, y * z);
        let (wx, wy, wz) = (w * x, w * y, w * z);
        Self {
            r0: Vec3::new(1.0 - 2.0 * (yy + zz), 2.0 * (xy - wz), 2.0 * (xz + wy)),
            r1: Vec3::new(2.0 * (xy + wz), 1.0 - 2.0 * (xx + zz), 2.0 * (yz - wx)),
            r2: Vec3::new(2.0 * (xz - wy), 2.0 * (yz + wx), 1.0 - 2.0 * (xx + yy)),
        }
    }

    #[inline]
    pub fn col(&self, i: usize) -> Vec3 {
        match i {
            0 => Vec3::new(self.r0.x, self.r1.x, self.r2.x),
            1 => Vec3::new(self.r0.y, self.r1.y, self.r2.y),
            _ => Vec3::new(self.r0.z, self.r1.z, self.r2.z),
        }
    }

    #[inline]
    pub fn mul_vec(&self, v: Vec3) -> Vec3 {
        Vec3::new(self.r0.dot(v), self.r1.dot(v), self.r2.dot(v))
    }

    #[inline]
    pub fn transpose(&self) -> Self {
        Self {
            r0: self.col(0),
            r1: self.col(1),
            r2: self.col(2),
        }
    }

    /// `R * diag(d) * R^T`: a body-frame diagonal tensor expressed in world space.
    #[inline]
    pub fn rotate_diagonal(rot: &Self, d: Vec3) -> Self {
        let c0 = rot.col(0);
        let c1 = rot.col(1);
        let c2 = rot.col(2);
        let e = |a: usize, b: usize| -> f32 {
            let pick = |c: Vec3, k: usize| match k {
                0 => c.x,
                1 => c.y,
                _ => c.z,
            };
            pick(c0, a) * pick(c0, b) * d.x + pick(c1, a) * pick(c1, b) * d.y + pick(c2, a) * pick(c2, b) * d.z
        };
        Self {
            r0: Vec3::new(e(0, 0), e(0, 1), e(0, 2)),
            r1: Vec3::new(e(1, 0), e(1, 1), e(1, 2)),
            r2: Vec3::new(e(2, 0), e(2, 1), e(2, 2)),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Aabb3 {
    pub min: Vec3,
    pub max: Vec3,
}

impl Aabb3 {
    #[inline]
    pub fn new(min: Vec3, max: Vec3) -> Self {
        Self { min, max }
    }

    #[inline]
    pub fn union(self, o: Self) -> Self {
        Self {
            min: self.min.min(o.min),
            max: self.max.max(o.max),
        }
    }

    #[inline]
    pub fn fatten(self, margin: f32) -> Self {
        let m = Vec3::new(margin, margin, margin);
        Self {
            min: self.min.sub(m),
            max: self.max.add(m),
        }
    }

    #[inline]
    pub fn contains(self, inner: Self) -> bool {
        inner.min.x >= self.min.x
            && inner.min.y >= self.min.y
            && inner.min.z >= self.min.z
            && inner.max.x <= self.max.x
            && inner.max.y <= self.max.y
            && inner.max.z <= self.max.z
    }

    #[inline]
    pub fn overlaps(self, o: Self) -> bool {
        self.min.x <= o.max.x
            && self.max.x >= o.min.x
            && self.min.y <= o.max.y
            && self.max.y >= o.min.y
            && self.min.z <= o.max.z
            && self.max.z >= o.min.z
    }

    /// Half surface area (`dx*dy + dy*dz + dz*dx`) used as the Box3D SAH cost metric.
    #[inline]
    pub fn half_area(self) -> f32 {
        let d = self.max.sub(self.min);
        let dx = d.x.max(0.0);
        let dy = d.y.max(0.0);
        let dz = d.z.max(0.0);
        dx * dy + dy * dz + dz * dx
    }
}

/// Erin Catto / Ross Nordby's exact **Box3D `SoftStep` (`TGS_Soft`)** mass-independent soft
/// constraint parameters derived from natural frequency `hertz` ($h$) and damping ratio `zeta` ($\zeta$).
///
/// Incremental impulse law:
/// $$\Delta \lambda = -\text{mass\_coeff} \cdot m_{\text{eff}} \cdot (v_n + \text{bias\_rate} \cdot C) - \text{impulse\_coeff} \cdot \lambda_{\text{acc}}$$
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SoftStep {
    pub bias_rate: f32,
    pub mass_coeff: f32,
    pub impulse_coeff: f32,
}

impl SoftStep {
    #[inline]
    pub fn new(hertz: f32, zeta: f32, dt: f32) -> Self {
        if hertz <= 0.0 || dt <= 0.0 {
            return Self {
                bias_rate: 0.0,
                mass_coeff: 0.0,
                impulse_coeff: 0.0,
            };
        }
        let omega = core::f32::consts::TAU * hertz;
        let a1 = 2.0 * zeta + omega * dt;
        let a2 = dt * omega * a1;
        let a3 = 1.0 / (1.0 + a2);
        Self {
            bias_rate: omega / a1,
            mass_coeff: a2 * a3,
            impulse_coeff: a3,
        }
    }

    /// Evaluates the incremental `SoftStep` scalar impulse for constraint violation `c_err` and relative speed `v_rel`.
    #[inline]
    pub fn solve_scalar(self, eff_mass: f32, v_rel: f32, c_err: f32, accum_impulse: f32) -> f32 {
        -self.mass_coeff * eff_mass * (v_rel + self.bias_rate * c_err)
            - self.impulse_coeff * accum_impulse
    }
}
