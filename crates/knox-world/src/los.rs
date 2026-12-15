//! Exact tile-edge DDA raycaster for sightlines, ballistic fire, and acoustic wall crossings.
//!
//! Handles exact tile-corner grazing symmetrically (taking the cleaner corner path, so grazing
//! the outer tip of a wall never falsely blocks sight or gunfire). Allocates nothing.

use crate::chunk::{
    ChunkStore, edge_blocks_move_n, edge_blocks_move_w, edge_blocks_sight_n, edge_blocks_sight_w,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RayMode {
    /// Visual line-of-sight: walls and closed doors block; intact windows are transparent.
    Sight,
    /// Physical / ballistic / movement obstruction: walls, closed doors, and unbreached windows block.
    Physical,
}

/// Walks the straight segment from `a` to `b` on storey `z` and counts crossed blocking edges,
/// stopping early once `hits >= limit`.
pub fn ray_crossings(
    store: &ChunkStore,
    a: (f32, f32),
    b: (f32, f32),
    z: i32,
    mode: RayMode,
    limit: u32,
) -> u32 {
    if limit == 0 {
        return 0;
    }
    if store.is_empty() {
        return if z == 0 && store.default_ground_open() {
            0
        } else {
            limit
        };
    }
    let (dx, dy) = (b.0 - a.0, b.1 - a.1);
    let len = (dx * dx + dy * dy).sqrt();
    if len.is_nan() || len <= 1e-6 {
        return 0;
    }
    let (ux, uy) = (dx / len, dy / len);
    let (mut x, mut y) = (a.0.floor() as i32, a.1.floor() as i32);
    let sx = if ux > 0.0 { 1 } else { -1 };
    let sy = if uy > 0.0 { 1 } else { -1 };
    let tdx = if ux != 0.0 { (1.0 / ux).abs() } else { f32::INFINITY };
    let tdy = if uy != 0.0 { (1.0 / uy).abs() } else { f32::INFINITY };
    let mut tx = if ux != 0.0 {
        (if ux > 0.0 {
            x as f32 + 1.0 - a.0
        } else {
            a.0 - x as f32
        }) * tdx
    } else {
        f32::INFINITY
    };
    let mut ty = if uy != 0.0 {
        (if uy > 0.0 {
            y as f32 + 1.0 - a.1
        } else {
            a.1 - y as f32
        }) * tdy
    } else {
        f32::INFINITY
    };

    let edge_w = |cx: i32, cy: i32| -> u32 {
        let f = store.tile_flags(if sx > 0 { cx + 1 } else { cx }, cy, z);
        let b = match mode {
            RayMode::Sight => edge_blocks_sight_w(f),
            RayMode::Physical => edge_blocks_move_w(f),
        };
        b as u32
    };
    let edge_n = |cx: i32, cy: i32| -> u32 {
        let f = store.tile_flags(cx, if sy > 0 { cy + 1 } else { cy }, z);
        let b = match mode {
            RayMode::Sight => edge_blocks_sight_n(f),
            RayMode::Physical => edge_blocks_move_n(f),
        };
        b as u32
    };

    let mut hits = 0u32;
    let mut steps = 0u32;
    let max_steps = (len.ceil() as u32).saturating_mul(3).saturating_add(4);
    while steps < max_steps {
        steps += 1;
        if hits >= limit {
            return hits;
        }
        let t = tx.min(ty);
        if t >= len - 1e-5 {
            return hits;
        }
        if (tx - ty).abs() < 1e-5 {
            let x_first = edge_w(x, y) + edge_n(x + sx, y);
            let y_first = edge_n(x, y) + edge_w(x, y + sy);
            hits += x_first.min(y_first);
            x += sx;
            y += sy;
            tx += tdx;
            ty += tdy;
        } else if tx < ty {
            hits += edge_w(x, y);
            x += sx;
            tx += tdx;
        } else {
            hits += edge_n(x, y);
            y += sy;
            ty += tdy;
        }
    }
    hits
}

/// Exact visibility check on storey `z`: `true` if no wall or closed door blocks `a -> b`.
#[inline]
pub fn has_line_of_sight(store: &ChunkStore, a: (f32, f32), b: (f32, f32), z: i32) -> bool {
    ray_crossings(store, a, b, z, RayMode::Sight, 1) == 0
}
