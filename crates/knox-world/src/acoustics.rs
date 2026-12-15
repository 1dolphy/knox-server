//! Exact any-angle acoustic corner-diffraction visibility graph (`#![forbid(unsafe_code)]`, 0 query allocs).
//!
//! Inspired by `knox-acoustics-rebuild/knox/world`: sound that cannot travel in a straight line
//! bends at wall ends, open doorways, breached windows, and outer L-corners.
//!
//! Answering a query returns:
//! - `true_length`: exact shortest path length in tiles/metres around corners,
//! - `bends`: number of corners bent around (`0` = direct line of sight/sound),
//! - `diffraction_loss_db`: Kurze-Anderson single/multi-edge diffraction attenuation in dB,
//! - `arrival_xy`: **unit vector at the listener pointing toward the doorway/corner** the sound
//!   arrived from — so zombies steer directly into the open doorway or hallway bend instead of
//!   pressing into an exterior brick wall!

use crate::chunk::{ChunkStore, edge_blocks_move_n, edge_blocks_move_w};
use crate::los::{RayMode, ray_crossings};

pub const CORNER_CLEARANCE: f32 = 0.03;

/// `x / tanh(x)` (the Kurze-Anderson ratio), exact to f32 rounding, with a deterministic `exp`
/// (`exp2_det`) instead of the platform's `tanh`. Near 0 the series `1 + x^2/3` avoids 0/0.
#[inline]
pub fn x_over_tanh(x: f32) -> f32 {
    let x = x.abs();
    if x < 1e-2 {
        return 1.0 + x * x / 3.0;
    }
    // tanh(x) = (1 - e^-2x) / (1 + e^-2x), e^-2x = 2^(-2x log2 e)
    let e = crate::math::exp2_det(-2.0 * x * core::f32::consts::LOG2_E);
    x * (1.0 + e) / (1.0 - e)
}
pub const SPEED_OF_SOUND_MPS: f32 = 343.0;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AcousticRoute {
    pub true_length: f32,
    pub straight_length: f32,
    pub bends: u32,
    pub detour_sum: f32,
    pub diffraction_loss_db: f32,
    /// Unit vector at the listener `(lx, ly)` pointing toward the last corner/doorway before listener!
    pub arrival_xy: (f32, f32),
}

/// Pre-linked corner-diffraction graph over a rectangular region `[x0..x0+w, y0..y0+h]` on storey `z`.
/// Building allocates once when walls/doors change; `query` performs **zero heap allocations**.
#[derive(Clone, Debug)]
pub struct DiffractionGraph {
    pub x0: i32,
    pub y0: i32,
    pub w: usize,
    pub h: usize,
    pub z: i32,
    pub built_rev: u64,
    nodes: Vec<(f32, f32)>,
    node_region: Vec<u32>,
    region: Vec<u32>,
    start: Vec<u32>,
    edges: Vec<(u32, f32)>,
    // Pre-allocated zero-alloc query workspace
    dist: Vec<f32>,
    from: Vec<u32>,
    to_goal: Vec<f32>,
    heap: Vec<(f32, u32)>,
    path: Vec<(f32, f32)>,
}

impl DiffractionGraph {
    pub fn build(
        store: &ChunkStore,
        x0: i32,
        y0: i32,
        w: usize,
        h: usize,
        z: i32,
        max_edge_reach: f32,
    ) -> Self {
        let w = w.clamp(4, 256);
        let h = h.clamp(4, 256);
        let has_n = |tx: i32, ty: i32| -> bool {
            tx >= x0
                && ty >= y0
                && tx < x0 + w as i32
                && ty < y0 + h as i32
                && edge_blocks_move_n(store.tile_flags(tx, ty, z))
        };
        let has_w = |tx: i32, ty: i32| -> bool {
            tx >= x0
                && ty >= y0
                && tx < x0 + w as i32
                && ty < y0 + h as i32
                && edge_blocks_move_w(store.tile_flags(tx, ty, z))
        };

        // 1. Extract wall-tip & outer L-corner diffraction vertices offset by `CORNER_CLEARANCE`
        let mut nodes = Vec::new();
        let c = CORNER_CLEARANCE;
        for ly in 0..=h as i32 {
            for lx in 0..=w as i32 {
                let gx = x0 + lx;
                let gy = y0 + ly;
                let e = has_n(gx, gy);
                let w_edge = has_n(gx - 1, gy);
                let s = has_w(gx, gy);
                let n = has_w(gx, gy - 1);
                let cnt = e as u8 + w_edge as u8 + s as u8 + n as u8;
                let (fx, fy) = (gx as f32, gy as f32);
                match (cnt, e, w_edge, s, n) {
                    (1, true, ..) => nodes.push((fx - c, fy)),
                    (1, _, true, ..) => nodes.push((fx + c, fy)),
                    (1, _, _, true, _) => nodes.push((fx, fy - c)),
                    (1, ..) => nodes.push((fx, fy + c)),
                    (2, true, _, true, _) => nodes.push((fx - c, fy - c)),
                    (2, true, _, _, true) => nodes.push((fx - c, fy + c)),
                    (2, _, true, true, _) => nodes.push((fx + c, fy - c)),
                    (2, _, true, _, true) => nodes.push((fx + c, fy + c)),
                    _ => {}
                }
            }
        }

        // 2. Flood-fill connected air regions so sealed rooms reject in O(1) with 0 raycasts!
        let mut region = vec![u32::MAX; w * h];
        let mut stack = Vec::new();
        let mut reg_id = 0u32;
        for seed in 0..(w * h) {
            if region[seed] != u32::MAX {
                continue;
            }
            region[seed] = reg_id;
            stack.push(seed);
            while let Some(cur) = stack.pop() {
                let lx = (cur % w) as i32;
                let ly = (cur / w) as i32;
                let gx = x0 + lx;
                let gy = y0 + ly;
                let neighbors = [
                    (lx + 1, ly, has_w(gx + 1, gy)),
                    (lx - 1, ly, has_w(gx, gy)),
                    (lx, ly + 1, has_n(gx, gy + 1)),
                    (lx, ly - 1, has_n(gx, gy)),
                ];
                for (nx, ny, blocked) in neighbors {
                    if blocked || nx < 0 || ny < 0 || nx >= w as i32 || ny >= h as i32 {
                        continue;
                    }
                    let ni = ny as usize * w + nx as usize;
                    if region[ni] == u32::MAX {
                        region[ni] = reg_id;
                        stack.push(ni);
                    }
                }
            }
            reg_id += 1;
        }

        let region_of = |p: (f32, f32)| -> u32 {
            let lx = p.0.floor() as i32 - x0;
            let ly = p.1.floor() as i32 - y0;
            if lx < 0 || ly < 0 || lx >= w as i32 || ly >= h as i32 {
                u32::MAX
            } else {
                region[ly as usize * w + lx as usize]
            }
        };

        let node_region: Vec<u32> = nodes.iter().map(|&p| region_of(p)).collect();
        let n = nodes.len();
        let r2 = max_edge_reach * max_edge_reach;
        let mut start = Vec::with_capacity(n + 1);
        let mut edges = Vec::new();
        for a in 0..n {
            start.push(edges.len() as u32);
            for b in 0..n {
                if a == b || node_region[a] != node_region[b] || node_region[a] == u32::MAX {
                    continue;
                }
                let dx = nodes[a].0 - nodes[b].0;
                let dy = nodes[a].1 - nodes[b].1;
                let d2 = dx * dx + dy * dy;
                if d2 <= r2 && ray_crossings(store, nodes[a], nodes[b], z, RayMode::Physical, 1) == 0
                {
                    edges.push((b as u32, d2.sqrt()));
                }
            }
        }
        start.push(edges.len() as u32);
        let heap_cap = edges.len() + n + 8;

        Self {
            x0,
            y0,
            w,
            h,
            z,
            built_rev: store.structural_revision(),
            nodes,
            node_region,
            region,
            start,
            edges,
            dist: vec![f32::INFINITY; n],
            from: vec![u32::MAX; n],
            to_goal: vec![f32::INFINITY; n],
            heap: Vec::with_capacity(heap_cap),
            path: Vec::with_capacity(n + 4),
        }
    }

    #[inline]
    pub fn region_at(&self, wx: f32, wy: f32) -> u32 {
        let lx = wx.floor() as i32 - self.x0;
        let ly = wy.floor() as i32 - self.y0;
        if lx < 0 || ly < 0 || lx >= self.w as i32 || ly >= self.h as i32 {
            u32::MAX
        } else {
            self.region[ly as usize * self.w + lx as usize]
        }
    }

    fn heap_push(heap: &mut Vec<(f32, u32)>, item: (f32, u32)) {
        heap.push(item);
        let mut i = heap.len() - 1;
        while i > 0 {
            let p = (i - 1) / 2;
            if heap[p].0 <= heap[i].0 {
                break;
            }
            heap.swap(p, i);
            i = p;
        }
    }

    fn heap_pop(heap: &mut Vec<(f32, u32)>) -> Option<(f32, u32)> {
        let top = *heap.first()?;
        let last = heap.pop()?;
        if !heap.is_empty() {
            heap[0] = last;
            let mut i = 0;
            loop {
                let (l, r) = (2 * i + 1, 2 * i + 2);
                let mut m = i;
                if l < heap.len() && heap[l].0 < heap[m].0 {
                    m = l;
                }
                if r < heap.len() && heap[r].0 < heap[m].0 {
                    m = r;
                }
                if m == i {
                    break;
                }
                heap.swap(m, i);
                i = m;
            }
        }
        Some(top)
    }

    /// Computes the exact shortest diffracted sound route from `source` to `listener` (`0` allocations!).
    /// Returns `None` if `source` and `listener` are in sealed-apart air regions!
    pub fn query(
        &mut self,
        store: &ChunkStore,
        source: (f32, f32),
        listener: (f32, f32),
        freq_hz: f32,
    ) -> Option<AcousticRoute> {
        let rs = self.region_at(source.0, source.1);
        let rl = self.region_at(listener.0, listener.1);
        if rs == u32::MAX || rs != rl {
            return None;
        }

        let straight = ((listener.0 - source.0).powi(2) + (listener.1 - source.1).powi(2)).sqrt();
        if straight <= 1e-4 {
            return Some(AcousticRoute {
                true_length: 0.0,
                straight_length: 0.0,
                bends: 0,
                detour_sum: 0.0,
                diffraction_loss_db: 0.0,
                arrival_xy: (1.0, 0.0),
            });
        }

        if ray_crossings(store, source, listener, self.z, RayMode::Physical, 1) == 0 {
            let inv = 1.0 / straight;
            return Some(AcousticRoute {
                true_length: straight,
                straight_length: straight,
                bends: 0,
                detour_sum: 0.0,
                diffraction_loss_db: 0.0,
                arrival_xy: ((source.0 - listener.0) * inv, (source.1 - listener.1) * inv),
            });
        }

        let n = self.nodes.len();
        self.heap.clear();
        self.path.clear();
        let mut best_plan = f32::INFINITY;
        let mut best_end = u32::MAX;

        for i in 0..n {
            self.dist[i] = f32::INFINITY;
            self.from[i] = u32::MAX;
            self.to_goal[i] = f32::INFINITY;
            if self.node_region[i] != rs {
                continue;
            }
            let p = self.nodes[i];
            if ray_crossings(store, p, listener, self.z, RayMode::Physical, 1) == 0 {
                self.to_goal[i] = ((p.0 - listener.0).powi(2) + (p.1 - listener.1).powi(2)).sqrt();
            }
            if ray_crossings(store, source, p, self.z, RayMode::Physical, 1) == 0 {
                let d = ((p.0 - source.0).powi(2) + (p.1 - source.1).powi(2)).sqrt();
                self.dist[i] = d;
                Self::heap_push(&mut self.heap, (d, i as u32));
            }
        }

        while let Some((d, idx_u32)) = Self::heap_pop(&mut self.heap) {
            let i = idx_u32 as usize;
            if d > self.dist[i] {
                continue;
            }
            if d >= best_plan {
                break;
            }
            if d + self.to_goal[i] < best_plan {
                best_plan = d + self.to_goal[i];
                best_end = idx_u32;
            }
            for k in self.start[i] as usize..self.start[i + 1] as usize {
                let (j, w) = self.edges[k];
                let nd = d + w;
                if nd < self.dist[j as usize] {
                    self.dist[j as usize] = nd;
                    self.from[j as usize] = idx_u32;
                    Self::heap_push(&mut self.heap, (nd, j));
                }
            }
        }

        if best_end == u32::MAX {
            return None;
        }

        self.path.push(source);
        let first_corner = self.path.len();
        let mut cur = best_end;
        while cur != u32::MAX {
            self.path.push(self.nodes[cur as usize]);
            cur = self.from[cur as usize];
        }
        self.path[first_corner..].reverse();
        self.path.push(listener);

        let bends = (self.path.len() - 2) as u32;
        let seg = |a: (f32, f32), b: (f32, f32)| ((a.0 - b.0).powi(2) + (a.1 - b.1).powi(2)).sqrt();
        let mut detour_sum = 0.0f32;
        let mut loss_db = 0.0f32;
        for k in 1..self.path.len() - 1 {
            let det = (seg(self.path[k - 1], self.path[k]) + seg(self.path[k], self.path[k + 1])
                - seg(self.path[k - 1], self.path[k + 1]))
            .max(0.0);
            detour_sum += det;
            // Kurze-Anderson single-edge diffraction loss at `freq_hz`
            let fresnel =
                (2.0 * core::f32::consts::PI * (2.0 * det * freq_hz.max(100.0) / SPEED_OF_SOUND_MPS))
                    .sqrt();
            let ratio = x_over_tanh(fresnel);
            loss_db += (5.0 + 8.685_889 * ratio.ln()).min(20.0);
        }
        loss_db = loss_db.min(if bends <= 1 { 20.0 } else { 25.0 });

        let prev = self.path[self.path.len() - 2];
        let ax = prev.0 - listener.0;
        let ay = prev.1 - listener.1;
        let alen = (ax * ax + ay * ay).sqrt().max(1e-5);

        Some(AcousticRoute {
            true_length: best_plan,
            straight_length: straight,
            bends,
            detour_sum,
            diffraction_loss_db: loss_db,
            arrival_xy: (ax / alen, ay / alen),
        })
    }
}
