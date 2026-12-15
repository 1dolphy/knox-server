//! The map as the horde layer needs it: how built-over each patch of ground is.

/// A grid over the map. Each cell holds the fraction of its ground covered by buildings, 0..=255.
#[derive(Debug, Clone)]
pub struct Terrain {
    /// World tile coordinates of the grid's corner.
    pub x0: i32,
    pub y0: i32,
    pub w: usize,
    pub h: usize,
    /// Tiles per cell side.
    pub cell: f32,
    pub cells: Vec<u8>,
}

impl Terrain {
    pub fn empty(x0: i32, y0: i32, w: usize, h: usize, cell: f32) -> Terrain {
        Terrain { x0, y0, w, h, cell, cells: vec![0; w * h] }
    }

    /// Reads the file ring 2 of the verification writes from the real map:
    /// one header line `KNOXTERRAIN 1 x0 y0 w h cell`, then `w*h` bytes, row by row.
    pub fn load(path: &std::path::Path) -> Result<Terrain, String> {
        let data = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
        let nl = data.iter().position(|b| *b == b'\n').ok_or("no header line")?;
        let header = String::from_utf8_lossy(&data[..nl]);
        let f: Vec<&str> = header.split_whitespace().collect();
        if f.len() != 7 || f[0] != "KNOXTERRAIN" || f[1] != "1" {
            return Err(format!("not a terrain file: {header}"));
        }
        let num = |i: usize| -> Result<i64, String> { f[i].parse::<i64>().map_err(|_| format!("bad number {}", f[i])) };
        let (x0, y0, w, h) = (num(2)? as i32, num(3)? as i32, num(4)? as usize, num(5)? as usize);
        let cell: f32 = f[6].parse().map_err(|_| "bad cell size".to_string())?;
        let cells = data[nl + 1..].to_vec();
        if cells.len() != w * h || cell.is_nan() || cell <= 0.0 {
            return Err(format!("{} bytes of cells for a {w} x {h} grid", cells.len()));
        }
        Ok(Terrain { x0, y0, w, h, cell, cells })
    }

    #[inline]
    pub fn contains(&self, x: f32, y: f32) -> bool {
        let (cx, cy) = ((x - self.x0 as f32) / self.cell, (y - self.y0 as f32) / self.cell);
        cx >= 0.0 && cy >= 0.0 && cx < self.w as f32 && cy < self.h as f32
    }

    /// Built fraction, 0..=1, of the cell holding a point; 0 outside the map.
    #[inline]
    pub fn built(&self, x: f32, y: f32) -> f32 {
        if !self.contains(x, y) {
            return 0.0;
        }
        let (cx, cy) = (((x - self.x0 as f32) / self.cell) as usize, ((y - self.y0 as f32) / self.cell) as usize);
        self.cells[cy * self.w + cx] as f32 / 255.0
    }

    pub fn set_built(&mut self, cx: usize, cy: usize, fraction: f32) {
        self.cells[cy * self.w + cx] = (fraction.clamp(0.0, 1.0) * 255.0).round() as u8;
    }

    /// How much building lies between two points, in fully-built cells: the built fraction
    /// summed along the straight line, one sample per cell length, ends excluded.
    pub fn occlusion(&self, ax: f32, ay: f32, bx: f32, by: f32) -> f32 {
        let (dx, dy) = (bx - ax, by - ay);
        let d = (dx * dx + dy * dy).sqrt();
        // (a line longer than any map is not walked to its end)
        let steps = ((d / self.cell) as usize).min(8192);
        let mut sum = 0.0;
        for k in 1..steps {
            let t = k as f32 / steps as f32;
            sum += self.built(ax + dx * t, ay + dy * t);
        }
        sum
    }

    /// Fraction of all ground that is built on.
    pub fn coverage(&self) -> f64 {
        self.cells.iter().map(|c| *c as f64).sum::<f64>() / (255.0 * self.cells.len().max(1) as f64)
    }
}
