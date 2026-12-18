//! Narrowphase contact generation (no heap allocation):
//!
//! - sphere / sphere,
//! - sphere / oriented box (closest point on the box, or the shallowest face when the centre is inside),
//! - oriented box / oriented box: separating-axis test over all 15 axes (3 face normals of each box
//!   and the 9 edge-edge cross products). A face axis produces up to 4 points by clipping the
//!   incident face of one box against the side planes of the reference face of the other
//!   (Sutherland-Hodgman); an edge axis produces one point at the closest points of the two edges.
//!
//! Every manifold normal points from shape A to shape B. Separation is negative when the shapes
//! overlap; a positive separation up to `margin` is reported as a speculative contact.

use crate::math::{Mat3, Vec3};
use std::ops::{Add, Neg, Sub};

pub const MAX_MANIFOLD_POINTS: usize = 4;

/// How much better (larger) an axis' separation must be before it replaces an earlier choice:
/// keeps the chosen axis stable from frame to frame (Box2D's `linearSlop`-style hysteresis).
const AXIS_TOLERANCE: f32 = 0.005;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ManifoldPoint {
    /// World-space point midway between the two surfaces.
    pub point: Vec3,
    pub separation: f32,
    /// Feature key (reference face / incident face / clip vertex), used for diagnostics.
    pub id: u32,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Manifold {
    pub normal: Vec3,
    pub points: [ManifoldPoint; MAX_MANIFOLD_POINTS],
    pub count: usize,
}

impl Manifold {
    #[inline]
    fn push(&mut self, point: Vec3, separation: f32, id: u32) {
        if self.count < MAX_MANIFOLD_POINTS {
            self.points[self.count] = ManifoldPoint {
                point,
                separation,
                id,
            };
            self.count += 1;
        }
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    #[inline]
    pub fn min_separation(&self) -> f32 {
        self.points[..self.count]
            .iter()
            .map(|p| p.separation)
            .fold(f32::INFINITY, f32::min)
    }

    /// The same contact seen from the other shape (normal reversed).
    #[inline]
    pub fn flipped(mut self) -> Self {
        self.normal = self.normal.neg();
        self
    }
}

/// Oriented box: centre, unit axes (columns of its rotation) and half extents.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Obb {
    pub center: Vec3,
    pub axes: [Vec3; 3],
    pub half: [f32; 3],
}

impl Obb {
    #[inline]
    pub fn new(center: Vec3, rot: &Mat3, half_extents: Vec3) -> Self {
        Self {
            center,
            axes: [rot.col(0), rot.col(1), rot.col(2)],
            half: [half_extents.x, half_extents.y, half_extents.z],
        }
    }

    /// Half the length of the box's projection onto unit axis `l`.
    #[inline]
    pub fn project_radius(&self, l: Vec3) -> f32 {
        self.half[0] * self.axes[0].dot(l).abs()
            + self.half[1] * self.axes[1].dot(l).abs()
            + self.half[2] * self.axes[2].dot(l).abs()
    }

    /// The 8 corners, index bit k set meaning `+half[k]` along axis k.
    #[inline]
    pub fn vertices(&self) -> [Vec3; 8] {
        let mut out = [Vec3::ZERO; 8];
        for (v, o) in out.iter_mut().enumerate() {
            let mut p = self.center;
            for k in 0..3 {
                let s = if v & (1 << k) != 0 { 1.0 } else { -1.0 };
                p = p.add(self.axes[k].scale(s * self.half[k]));
            }
            *o = p;
        }
        out
    }

    /// Closest point of the (solid) box to `p`, and whether `p` is inside.
    #[inline]
    pub fn closest_point(&self, p: Vec3) -> (Vec3, bool) {
        let d = p.sub(self.center);
        let mut q = self.center;
        let mut inside = true;
        for k in 0..3 {
            let l = d.dot(self.axes[k]);
            let c = l.clamp(-self.half[k], self.half[k]);
            if c != l {
                inside = false;
            }
            q = q.add(self.axes[k].scale(c));
        }
        (q, inside)
    }
}

/// Sphere `a` against sphere `b`.
pub fn collide_spheres(ca: Vec3, ra: f32, cb: Vec3, rb: f32, margin: f32) -> Manifold {
    let mut m = Manifold::default();
    let d = cb.sub(ca);
    let dist = d.len();
    let sep = dist - ra - rb;
    if sep > margin {
        return m;
    }
    let n = if dist > 1e-6 {
        d.scale(1.0 / dist)
    } else {
        Vec3::UP
    };
    m.normal = n;
    m.push(ca.add(n.scale(ra + 0.5 * sep)), sep, 0);
    m
}

/// Sphere `a` (centre `c`, radius `r`) against oriented box `b`. Normal points sphere -> box.
pub fn collide_sphere_box(c: Vec3, r: f32, b: &Obb, margin: f32) -> Manifold {
    let mut m = Manifold::default();
    let (q, inside) = b.closest_point(c);
    if !inside {
        let v = c.sub(q);
        let dist = v.len();
        let sep = dist - r;
        if sep > margin || dist <= 1e-7 {
            return m;
        }
        let out = v.scale(1.0 / dist); // box -> sphere
        m.normal = out.neg();
        // midway between the sphere's surface point and the box's surface point
        let sphere_pt = c.sub(out.scale(r));
        m.push(sphere_pt.add(q).scale(0.5), sep, 1);
        return m;
    }
    // Centre inside the box: push out through the face with the least penetration.
    let d = c.sub(b.center);
    let mut best_k = 0;
    let mut best_depth = f32::INFINITY;
    for k in 0..3 {
        let depth = b.half[k] - d.dot(b.axes[k]).abs();
        if depth < best_depth {
            best_depth = depth;
            best_k = k;
        }
    }
    let sign = if d.dot(b.axes[best_k]) >= 0.0 { 1.0 } else { -1.0 };
    let out = b.axes[best_k].scale(sign); // box -> sphere
    let sep = -best_depth - r;
    m.normal = out.neg();
    let box_pt = c.add(out.scale(best_depth));
    let sphere_pt = c.sub(out.scale(r));
    m.push(box_pt.add(sphere_pt).scale(0.5), sep, 2);
    m
}

#[derive(Clone, Copy)]
enum Axis {
    FaceA(usize),
    FaceB(usize),
    Edge(usize, usize),
}

/// Oriented box `a` against oriented box `b` (normal A -> B).
pub fn collide_boxes(a: &Obb, b: &Obb, margin: f32) -> Manifold {
    let empty = Manifold::default();
    let d = b.center.sub(a.center);

    let mut sep_a = f32::NEG_INFINITY;
    let mut axis_a = 0;
    for i in 0..3 {
        let l = a.axes[i];
        let s = d.dot(l).abs() - (a.half[i] + b.project_radius(l));
        if s > margin {
            return empty;
        }
        if s > sep_a {
            sep_a = s;
            axis_a = i;
        }
    }
    let mut sep_b = f32::NEG_INFINITY;
    let mut axis_b = 0;
    for j in 0..3 {
        let l = b.axes[j];
        let s = d.dot(l).abs() - (a.project_radius(l) + b.half[j]);
        if s > margin {
            return empty;
        }
        if s > sep_b {
            sep_b = s;
            axis_b = j;
        }
    }
    let mut sep_e = f32::NEG_INFINITY;
    let mut axis_e = (0, 0);
    let mut l_e = Vec3::ZERO;
    for i in 0..3 {
        for j in 0..3 {
            let l = a.axes[i].cross(b.axes[j]);
            let len = l.len();
            if len < 1e-4 {
                continue; // parallel edges: covered by the face axes
            }
            let l = l.scale(1.0 / len);
            let s = d.dot(l).abs() - (a.project_radius(l) + b.project_radius(l));
            if s > margin {
                return empty;
            }
            if s > sep_e {
                sep_e = s;
                axis_e = (i, j);
                l_e = l;
            }
        }
    }

    let mut chosen = Axis::FaceA(axis_a);
    let mut best = sep_a;
    if sep_b > best + AXIS_TOLERANCE {
        chosen = Axis::FaceB(axis_b);
        best = sep_b;
    }
    if sep_e > best + 2.0 * AXIS_TOLERANCE {
        chosen = Axis::Edge(axis_e.0, axis_e.1);
    }

    match chosen {
        Axis::FaceA(k) => face_contact(a, b, k, margin, false),
        Axis::FaceB(k) => face_contact(b, a, k, margin, true).flipped(),
        Axis::Edge(i, j) => {
            let mut l = l_e;
            if d.dot(l) < 0.0 {
                l = l.neg();
            }
            edge_contact(a, b, i, j, l, sep_e)
        }
    }
}

/// Face contact with `r` as reference box (face axis `k`) and `inc` as incident box.
/// The returned normal points from `r` to `inc`.
fn face_contact(r: &Obb, inc: &Obb, k: usize, margin: f32, ref_is_b: bool) -> Manifold {
    let mut m = Manifold::default();
    let d = inc.center.sub(r.center);
    let n = if d.dot(r.axes[k]) >= 0.0 {
        r.axes[k]
    } else {
        r.axes[k].neg()
    };
    m.normal = n;

    // Incident face: the face of `inc` most anti-parallel to `n`.
    let mut im = 0;
    let mut best = -1.0f32;
    for (j, axis) in inc.axes.iter().enumerate() {
        let p = axis.dot(n).abs();
        if p > best {
            best = p;
            im = j;
        }
    }
    let inc_sign = if inc.axes[im].dot(n) > 0.0 { -1.0 } else { 1.0 };
    let fc = inc.center.add(inc.axes[im].scale(inc_sign * inc.half[im]));
    let (u, v) = ((im + 1) % 3, (im + 2) % 3);
    let au = inc.axes[u].scale(inc.half[u]);
    let av = inc.axes[v].scale(inc.half[v]);
    let mut poly = [Vec3::ZERO; 16];
    let mut tmp = [Vec3::ZERO; 16];
    poly[0] = fc.add(au).add(av);
    poly[1] = fc.sub(au).add(av);
    poly[2] = fc.sub(au).sub(av);
    poly[3] = fc.add(au).sub(av);
    let mut count = 4usize;

    // Clip against the 4 side planes of the reference face.
    let (k1, k2) = ((k + 1) % 3, (k + 2) % 3);
    for (axis, ext) in [(k1, r.half[k1]), (k2, r.half[k2])] {
        for sign in [1.0f32, -1.0] {
            let pn = r.axes[axis].scale(sign);
            let off = pn.dot(r.center) + ext;
            count = clip_polygon(&poly[..count], pn, off, &mut tmp);
            poly[..count].copy_from_slice(&tmp[..count]);
            if count == 0 {
                return m;
            }
        }
    }

    // Keep the clipped points that lie below (or within `margin` of) the reference face.
    let rc = r.center.add(n.scale(r.half[k]));
    let mut pts = [(Vec3::ZERO, 0.0f32, 0u32); 16];
    let mut np = 0usize;
    for (idx, p) in poly[..count].iter().enumerate() {
        let sep = n.dot(p.sub(rc));
        if sep <= margin {
            let mid = p.sub(n.scale(0.5 * sep));
            let id = ((ref_is_b as u32) << 15) | ((k as u32) << 12) | ((im as u32) << 9) | idx as u32;
            pts[np] = (mid, sep, id);
            np += 1;
        }
    }
    if np <= MAX_MANIFOLD_POINTS {
        for &(p, s, id) in &pts[..np] {
            m.push(p, s, id);
        }
        return m;
    }

    // Reduce to 4 points spanning the largest area: deepest, farthest from it, then the two
    // points making the largest triangles on either side of that diagonal.
    let mut i0 = 0;
    for i in 1..np {
        if pts[i].1 < pts[i0].1 {
            i0 = i;
        }
    }
    let mut i1 = usize::MAX;
    let mut best_d = -1.0f32;
    for i in 0..np {
        let dd = pts[i].0.sub(pts[i0].0).len_sq();
        if i != i0 && dd > best_d {
            best_d = dd;
            i1 = i;
        }
    }
    let diag = pts[i1].0.sub(pts[i0].0);
    let mut i2 = usize::MAX;
    let mut i3 = usize::MAX;
    let mut amax = 0.0f32;
    let mut amin = 0.0f32;
    for i in 0..np {
        if i == i0 || i == i1 {
            continue;
        }
        let area = diag.cross(pts[i].0.sub(pts[i0].0)).dot(n);
        if area > amax {
            amax = area;
            i2 = i;
        }
        if area < amin {
            amin = area;
            i3 = i;
        }
    }
    for i in [i0, i2, i1, i3] {
        if i != usize::MAX {
            let (p, s, id) = pts[i];
            m.push(p, s, id);
        }
    }
    m
}

/// Sutherland-Hodgman: keeps the part of polygon `input` with `pn . x <= off`.
fn clip_polygon(input: &[Vec3], pn: Vec3, off: f32, out: &mut [Vec3; 16]) -> usize {
    let mut n = 0usize;
    let len = input.len();
    for i in 0..len {
        let a = input[i];
        let b = input[(i + 1) % len];
        let da = pn.dot(a) - off;
        let db = pn.dot(b) - off;
        if da <= 0.0 && n < 16 {
            out[n] = a;
            n += 1;
        }
        if (da <= 0.0) != (db <= 0.0) && n < 16 {
            let t = da / (da - db);
            out[n] = a.add(b.sub(a).scale(t));
            n += 1;
        }
    }
    n
}

/// Edge-edge contact between edge axis `i` of `a` and edge axis `j` of `b` (`l` points A -> B).
fn edge_contact(a: &Obb, b: &Obb, i: usize, j: usize, l: Vec3, sep: f32) -> Manifold {
    let mut m = Manifold { normal: l, ..Default::default() };
    // Supporting edge of A toward B, and of B toward A.
    let mut pa = a.center;
    for k in 0..3 {
        if k != i {
            let s = if a.axes[k].dot(l) >= 0.0 { 1.0 } else { -1.0 };
            pa = pa.add(a.axes[k].scale(s * a.half[k]));
        }
    }
    let mut pb = b.center;
    for k in 0..3 {
        if k != j {
            let s = if b.axes[k].dot(l) >= 0.0 { 1.0 } else { -1.0 };
            pb = pb.sub(b.axes[k].scale(s * b.half[k]));
        }
    }
    let d1 = a.axes[i];
    let d2 = b.axes[j];
    let r = pa.sub(pb);
    let bb = d1.dot(d2);
    let c = d1.dot(r);
    let f = d2.dot(r);
    let denom = 1.0 - bb * bb;
    let mut t = if denom > 1e-6 { (bb * f - c) / denom } else { 0.0 };
    t = t.clamp(-a.half[i], a.half[i]);
    let s = (f + t * bb).clamp(-b.half[j], b.half[j]);
    let ca = pa.add(d1.scale(t));
    let cb = pb.add(d2.scale(s));
    m.push(ca.add(cb).scale(0.5), sep, 0x8000_0000 | ((i as u32) << 4) | j as u32);
    m
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::math::Quat;

    fn obb(c: Vec3, q: Quat, h: Vec3) -> Obb {
        Obb::new(c, &Mat3::from_quat(q), h)
    }

    #[test]
    fn face_face_resting_box_gives_four_points_at_the_right_depth() {
        let a = obb(Vec3::ZERO, Quat::IDENTITY, Vec3::new(1.0, 1.0, 0.5));
        // B sits on A, sunk 0.02 m, rotated 30 degrees about z: still a 4-point face contact.
        let b = obb(Vec3::new(0.1, 0.0, 0.98), Quat::from_yaw(0.52), Vec3::new(0.5, 0.5, 0.5));
        let m = collide_boxes(&a, &b, 0.02);
        assert_eq!(m.count, 4);
        assert!((m.normal.z - 1.0).abs() < 1e-5, "normal {:?}", m.normal);
        for p in &m.points[..m.count] {
            assert!((p.separation + 0.02).abs() < 1e-4, "sep {}", p.separation);
        }
        // Control: lift B 0.1 m clear (beyond the 0.02 m margin) and there is no contact.
        let b_up = obb(Vec3::new(0.1, 0.0, 1.1), Quat::from_yaw(0.52), Vec3::new(0.5, 0.5, 0.5));
        assert!(collide_boxes(&a, &b_up, 0.02).is_empty());
    }

    #[test]
    fn rotated_boxes_edge_contact_and_aabb_overlap_without_touching() {
        // A is rotated 45 degrees about x (a ridge along x on top), B 45 degrees about y (a ridge
        // along y underneath). Their ridges cross: an edge-edge contact, not a face contact.
        let qa = Quat::from_axis_angle(Vec3::new(1.0, 0.0, 0.0), core::f32::consts::FRAC_PI_4);
        let qb = Quat::from_axis_angle(Vec3::new(0.0, 1.0, 0.0), core::f32::consts::FRAC_PI_4);
        let h = Vec3::new(0.5, 0.5, 0.5);
        let a = obb(Vec3::ZERO, qa, h);
        let ridge = 0.5 * core::f32::consts::SQRT_2;
        let b = obb(Vec3::new(0.0, 0.0, 1.35), qb, h);
        let m = collide_boxes(&a, &b, 0.0);
        assert_eq!(m.count, 1, "edge-edge contact has one point");
        let expect = 1.35 - 2.0 * ridge; // -0.0642: the ridges interpenetrate
        assert!((m.points[0].separation - expect).abs() < 1e-3, "sep {}", m.points[0].separation);
        assert!(m.normal.z > 0.999, "edge axis x cross y = +z, got {:?}", m.normal);
        assert!(m.points[0].point.len() < 0.71 && m.points[0].point.z > 0.6);

        // B moved 0.6 m along x: the world AABBs still overlap, but B's sloped face clears A's
        // ridge end by 0.025 m. An AABB-only test (what this crate used before) reports a contact.
        let aabb_overlap = |a: &Obb, b: &Obb| -> bool {
            [Vec3::new(1.0, 0.0, 0.0), Vec3::new(0.0, 1.0, 0.0), Vec3::UP]
                .iter()
                .all(|&ax| b.center.sub(a.center).dot(ax).abs() <= a.project_radius(ax) + b.project_radius(ax))
        };
        let b_side = obb(Vec3::new(0.6, 0.0, 1.35), qb, h);
        assert!(aabb_overlap(&a, &b_side), "control: the AABBs do overlap");
        assert!(collide_boxes(&a, &b_side, 0.0).is_empty(), "true OBB test: no contact");
        assert!(!collide_boxes(&a, &b_side, 0.05).is_empty(), "within a 5 cm margin: speculative contact");
    }

    #[test]
    fn sphere_box_outside_inside_and_sphere_sphere() {
        let b = obb(Vec3::ZERO, Quat::IDENTITY, Vec3::new(1.0, 1.0, 1.0));
        let m = collide_sphere_box(Vec3::new(0.0, 0.0, 1.4), 0.5, &b, 0.0);
        assert_eq!(m.count, 1);
        assert!((m.points[0].separation + 0.1).abs() < 1e-5);
        assert!((m.normal.z + 1.0).abs() < 1e-5, "sphere -> box normal points down");
        let inside = collide_sphere_box(Vec3::new(0.0, 0.0, 0.9), 0.5, &b, 0.0);
        assert!((inside.points[0].separation + 0.6).abs() < 1e-5);
        assert!(collide_sphere_box(Vec3::new(0.0, 0.0, 1.6), 0.5, &b, 0.0).is_empty());
        let s = collide_spheres(Vec3::ZERO, 0.5, Vec3::new(0.9, 0.0, 0.0), 0.5, 0.0);
        assert!((s.points[0].separation + 0.1).abs() < 1e-5);
        assert!(collide_spheres(Vec3::ZERO, 0.5, Vec3::new(1.1, 0.0, 0.0), 0.5, 0.0).is_empty());
    }
}
