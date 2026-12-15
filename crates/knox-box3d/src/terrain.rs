//! Ground for rigid bodies and vehicle wheels.
//!
//! Storey 0 is a terrain surface: a flat plane at `base_z` or a bilinear heightfield (slopes,
//! ditches, hills) with its analytic normal. Upper storeys are building floors read from
//! `ChunkStore` (`TILE_FLOOR` at storey `s` is a floor at `base_z + s * storey_height`).
//! Blocking tile edges (`edge_blocks_move_n/w`) are vertical walls one storey tall.

use knox_world::ChunkStore;
use knox_world::chunk::TILE_FLOOR;

use crate::math::Vec3;

/// Height of one building storey in metres.
pub const STOREY_HEIGHT_M: f32 = 3.0;
pub const MAX_STOREY: i32 = 31;

/// Regular grid of heights, sampled bilinearly. Outside the grid the edge heights extend.
#[derive(Clone, Debug, PartialEq)]
pub struct Heightfield {
    pub x0: f32,
    pub y0: f32,
    pub cell: f32,
    pub w: usize,
    pub h: usize,
    heights: Vec<f32>,
}

impl Heightfield {
    /// `heights` is row-major, `w * h` samples at `(x0 + i * cell, y0 + j * cell)`.
    pub fn new(x0: f32, y0: f32, cell: f32, w: usize, h: usize, heights: Vec<f32>) -> Result<Self, String> {
        if w < 2 || h < 2 {
            return Err("heightfield needs at least 2x2 samples".into());
        }
        if heights.len() != w * h {
            return Err(format!("heightfield has {} samples, expected {}", heights.len(), w * h));
        }
        if !(cell > 0.0 && cell.is_finite() && x0.is_finite() && y0.is_finite()) {
            return Err("heightfield origin/cell must be finite and cell > 0".into());
        }
        if heights.iter().any(|v| !v.is_finite()) {
            return Err("heightfield contains a non-finite height".into());
        }
        Ok(Self {
            x0,
            y0,
            cell,
            w,
            h,
            heights,
        })
    }

    pub fn from_fn(x0: f32, y0: f32, cell: f32, w: usize, h: usize, f: impl Fn(f32, f32) -> f32) -> Result<Self, String> {
        let mut heights = Vec::with_capacity(w * h);
        for j in 0..h {
            for i in 0..w {
                heights.push(f(x0 + i as f32 * cell, y0 + j as f32 * cell));
            }
        }
        Self::new(x0, y0, cell, w, h, heights)
    }

    #[inline]
    fn at(&self, i: usize, j: usize) -> f32 {
        self.heights[j * self.w + i]
    }

    /// Height and upward unit normal at `(x, y)`.
    pub fn sample(&self, x: f32, y: f32) -> (f32, Vec3) {
        let fx = ((x - self.x0) / self.cell).clamp(0.0, (self.w - 1) as f32);
        let fy = ((y - self.y0) / self.cell).clamp(0.0, (self.h - 1) as f32);
        let i = (fx.floor() as usize).min(self.w - 2);
        let j = (fy.floor() as usize).min(self.h - 2);
        let tx = fx - i as f32;
        let ty = fy - j as f32;
        let h00 = self.at(i, j);
        let h10 = self.at(i + 1, j);
        let h01 = self.at(i, j + 1);
        let h11 = self.at(i + 1, j + 1);
        let hz = h00 * (1.0 - tx) * (1.0 - ty) + h10 * tx * (1.0 - ty) + h01 * (1.0 - tx) * ty + h11 * tx * ty;
        // Analytic gradient of the bilinear patch (zero outside the grid, where heights extend flat).
        let inside_x = x > self.x0 && x < self.x0 + (self.w - 1) as f32 * self.cell;
        let inside_y = y > self.y0 && y < self.y0 + (self.h - 1) as f32 * self.cell;
        let dhdx = if inside_x {
            ((h10 - h00) * (1.0 - ty) + (h11 - h01) * ty) / self.cell
        } else {
            0.0
        };
        let dhdy = if inside_y {
            ((h01 - h00) * (1.0 - tx) + (h11 - h10) * tx) / self.cell
        } else {
            0.0
        };
        (hz, Vec3::new(-dhdx, -dhdy, 1.0).normalized_or(Vec3::UP))
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Terrain {
    pub base_z: f32,
    pub storey_height: f32,
    pub heightfield: Option<Heightfield>,
    /// How far above a support point a floor may be and still count as "below" it (stepping onto a kerb).
    pub step_tolerance: f32,
}

impl Default for Terrain {
    fn default() -> Self {
        Self::flat(0.0)
    }
}

impl Terrain {
    pub fn flat(base_z: f32) -> Self {
        Self {
            base_z,
            storey_height: STOREY_HEIGHT_M,
            heightfield: None,
            step_tolerance: 0.35,
        }
    }

    pub fn with_heightfield(base_z: f32, hf: Heightfield) -> Self {
        Self {
            heightfield: Some(hf),
            ..Self::flat(base_z)
        }
    }

    /// Storey-0 terrain surface at `(x, y)`: `(height, upward unit normal)`.
    #[inline]
    pub fn ground_level(&self, x: f32, y: f32) -> (f32, Vec3) {
        match &self.heightfield {
            Some(hf) => {
                let (h, n) = hf.sample(x, y);
                (self.base_z + h, n)
            }
            None => (self.base_z, Vec3::UP),
        }
    }

    /// Storey whose floor band contains height `z`.
    #[inline]
    pub fn storey_of(&self, z: f32) -> i32 {
        (((z - self.base_z) / self.storey_height).floor() as i32).clamp(0, MAX_STOREY)
    }

    #[inline]
    pub fn floor_height(&self, storey: i32) -> f32 {
        self.base_z + storey as f32 * self.storey_height
    }

    /// The highest surface under `(x, y)` at or below `z + step_tolerance`: an upper-storey floor
    /// from `chunks` if there is one, otherwise the storey-0 terrain. Returns `(height, normal)`.
    pub fn surface_below(&self, chunks: &ChunkStore, x: f32, y: f32, z: f32) -> (f32, Vec3) {
        let top = self.storey_of(z + self.step_tolerance);
        let tx = x.floor() as i32;
        let ty = y.floor() as i32;
        let mut s = top;
        while s >= 1 {
            let fz = self.floor_height(s);
            if fz <= z + self.step_tolerance && chunks.tile_flags(tx, ty, s) & TILE_FLOOR != 0 {
                return (fz, Vec3::UP);
            }
            s -= 1;
        }
        self.ground_level(x, y)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ops::Sub;

    #[test]
    fn heightfield_slope_normal_and_upper_floor() {
        // 10% slope rising along +x.
        let hf = Heightfield::from_fn(0.0, 0.0, 1.0, 11, 3, |x, _| 0.1 * x).unwrap();
        let t = Terrain::with_heightfield(0.0, hf);
        let (h, n) = t.ground_level(5.5, 1.0);
        assert!((h - 0.55).abs() < 1e-5);
        let expect = Vec3::new(-0.1, 0.0, 1.0).normalized_or(Vec3::UP);
        assert!(n.sub(expect).len() < 1e-5, "normal {n:?}");
        assert!(Heightfield::new(0.0, 0.0, 1.0, 2, 2, vec![0.0; 3]).is_err());
        assert!(Heightfield::new(0.0, 0.0, 1.0, 2, 2, vec![0.0, 0.0, f32::NAN, 0.0]).is_err());

        let mut chunks = ChunkStore::new(true);
        chunks.set_tile_flags(4, 4, 1, TILE_FLOOR);
        let flat = Terrain::flat(0.0);
        // Standing at z = 3.2 above tile (4,4) with a storey-1 floor: floor at 3.0.
        assert_eq!(flat.surface_below(&chunks, 4.5, 4.5, 3.2).0, 3.0);
        // Control: one tile over there is no upper floor, so the ground is storey-0 terrain.
        assert_eq!(flat.surface_below(&chunks, 5.5, 4.5, 3.2).0, 0.0);
        // Below the floor (z = 1.0) the upper floor does not count.
        assert_eq!(flat.surface_below(&chunks, 4.5, 4.5, 1.0).0, 0.0);
    }
}
