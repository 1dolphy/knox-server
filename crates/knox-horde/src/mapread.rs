//! Readers for the game's own map files, as they lie in `media/maps/<map>/`. Offline: nothing
//! here needs the game running.
//!
//! The layouts were established from the bytes of the files of build 42.22.2 and checked
//! against each other (see `tests/realmap.rs`): every file of each kind parses to its last
//! byte, and the room squares of `chunkdata` agree with the room rectangles of `lotheader`.
//!
//! - `chunkdata_X_Y.bin`, one per 256-tile cell: a 2-byte version, then 32 rows of 32 chunks
//!   (8 x 8 tiles each), row by row. Each chunk is one type byte: 0 nothing of note, 2 followed
//!   by 64 bytes, one per square, row by row; 3 all water; 4 all indoors; 5 all off-limits (the
//!   map's border). In a square's byte: 1, 2, 4 solid and walls; 8 water; 16 indoors; 32
//!   off-limits.
//! - `worldmap.xml.bin` ("IGMB"): the map screen's vector features, little-endian. Version,
//!   cell size (256), width and height in cells, a string table, then per cell slot either -1
//!   or x, y, a feature count and the features: geometry name, rings of 16-bit points relative
//!   to the cell, and key/value properties as string numbers.
//! - `X_Y.lotheader` ("LOTH"): tile names, dimensions, then the rooms as named rectangles per
//!   floor. Only the rooms are read here, to check `chunkdata` against.
//! - `objects.lua`: the map's zones, one table per line, as a rectangle or a polygon.
//! - `streets.xml`: named streets as centre lines with a width.

use std::path::Path;

pub const SQ_WATER: u8 = 8;
pub const SQ_ROOM: u8 = 16;
pub const SQ_BORDER: u8 = 32;

/// The squares of one cell: 256 x 256 bytes, row by row. `None` if the cell has no file.
pub fn read_chunkdata(dir: &Path, cx: i32, cy: i32) -> Result<Option<Vec<u8>>, String> {
    let path = dir.join(format!("chunkdata_{cx}_{cy}.bin"));
    let b = match std::fs::read(&path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    decode_chunkdata(&b, false).map(Some).map_err(|e| format!("{}: {e}", path.display()))
}

/// Decodes one `chunkdata` file. `transposed` reads each chunk's squares column by column
/// instead of row by row: wrong, and kept so a test can show the difference is detectable.
pub fn decode_chunkdata(b: &[u8], transposed: bool) -> Result<Vec<u8>, String> {
    let mut sq = vec![0u8; 256 * 256];
    let mut p = 2usize;
    for row in 0..32 {
        for col in 0..32 {
            let t = *b.get(p).ok_or("truncated")?;
            p += 1;
            let fill = match t {
                0 | 1 => continue,
                2 => {
                    let s = b.get(p..p + 64).ok_or("truncated chunk")?;
                    p += 64;
                    for (i, v) in s.iter().enumerate() {
                        let (lx, ly) = if transposed { (i / 8, i % 8) } else { (i % 8, i / 8) };
                        sq[(row * 8 + ly) * 256 + col * 8 + lx] = *v;
                    }
                    continue;
                }
                3 => SQ_WATER,
                4 => SQ_ROOM,
                5 => SQ_BORDER,
                other => return Err(format!("unknown chunk type {other}")),
            };
            for ly in 0..8 {
                sq[(row * 8 + ly) * 256 + col * 8..(row * 8 + ly) * 256 + col * 8 + 8].fill(fill);
            }
        }
    }
    if p != b.len() {
        return Err(format!("{} bytes left over", b.len() - p));
    }
    Ok(sq)
}

/// A feature of the map screen: a shape in world tiles and its properties.
#[derive(Debug, Clone)]
pub struct Feature {
    /// "Polygon", "LineString" or "Point".
    pub geometry: String,
    pub rings: Vec<Vec<(f32, f32)>>,
    pub props: Vec<(String, String)>,
}

impl Feature {
    pub fn prop(&self, key: &str) -> Option<&str> {
        self.props.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
    }
}

struct Cur<'a> {
    b: &'a [u8],
    p: usize,
}

impl Cur<'_> {
    fn u8(&mut self) -> Result<u8, String> {
        let v = *self.b.get(self.p).ok_or("truncated")?;
        self.p += 1;
        Ok(v)
    }
    fn i16(&mut self) -> Result<i16, String> {
        let s = self.b.get(self.p..self.p + 2).ok_or("truncated")?;
        self.p += 2;
        Ok(i16::from_le_bytes([s[0], s[1]]))
    }
    fn i32(&mut self) -> Result<i32, String> {
        let s = self.b.get(self.p..self.p + 4).ok_or("truncated")?;
        self.p += 4;
        Ok(i32::from_le_bytes([s[0], s[1], s[2], s[3]]))
    }
}

/// Reads a `worldmap*.xml.bin`. Returns the size of the map in cells and its features.
pub fn read_worldmap(path: &Path) -> Result<((i32, i32), Vec<Feature>), String> {
    let b = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    if b.get(..4) != Some(b"IGMB") {
        return Err(format!("{}: not a world map", path.display()));
    }
    let mut c = Cur { b: &b, p: 4 };
    let _version = c.i32()?;
    let cell = c.i32()?;
    let (w, h) = (c.i32()?, c.i32()?);
    let mut strings = Vec::new();
    for _ in 0..c.i32()? {
        let len = c.i16()? as usize;
        let s = b.get(c.p..c.p + len).ok_or("truncated string")?;
        strings.push(String::from_utf8_lossy(s).into_owned());
        c.p += len;
    }
    let string = |i: i16| strings.get(i as usize).cloned().ok_or_else(|| format!("string {i} of {}", strings.len()));
    let mut features = Vec::new();
    for _ in 0..w * h {
        let x = c.i32()?;
        if x == -1 {
            continue;
        }
        let y = c.i32()?;
        for _ in 0..c.i32()? {
            let geometry = string(c.i16()?)?;
            let mut rings = Vec::new();
            for _ in 0..c.u8()? {
                let n = c.i16()?;
                let mut ring = Vec::with_capacity(n as usize);
                for _ in 0..n {
                    let (px, py) = (c.i16()?, c.i16()?);
                    ring.push(((x * cell + px as i32) as f32, (y * cell + py as i32) as f32));
                }
                rings.push(ring);
            }
            let mut props = Vec::new();
            for _ in 0..c.u8()? {
                props.push((string(c.i16()?)?, string(c.i16()?)?));
            }
            features.push(Feature { geometry, rings, props });
        }
    }
    if c.p != b.len() {
        return Err(format!("{}: {} bytes left over", path.display(), b.len() - c.p));
    }
    Ok(((w, h), features))
}

/// The ground-floor room squares of one cell, from its `lotheader`: 256 x 256 flags.
pub fn read_lotheader_rooms(path: &Path) -> Result<Vec<bool>, String> {
    let b = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    if b.get(..4) != Some(b"LOTH") {
        return Err("not a lot header".into());
    }
    let mut c = Cur { b: &b, p: 8 };
    let line_end = |p: usize| b[p..].iter().position(|v| *v == b'\n').map(|e| p + e + 1).ok_or("truncated name");
    for _ in 0..c.i32()? {
        c.p = line_end(c.p)?;
    }
    c.p += 16; // chunk width and height, lowest and highest floor
    let mut rooms = vec![false; 256 * 256];
    for _ in 0..c.i32()? {
        c.p = line_end(c.p)?;
        let level = c.i32()?;
        for _ in 0..c.i32()? {
            let (x, y, w, h) = (c.i32()?, c.i32()?, c.i32()?, c.i32()?);
            if level == 0 {
                for yy in y.max(0)..(y + h).min(256) {
                    for xx in x.max(0)..(x + w).min(256) {
                        rooms[yy as usize * 256 + xx as usize] = true;
                    }
                }
            }
        }
        let objects = c.i32()?;
        c.p += 12 * objects as usize;
    }
    Ok(rooms)
}

/// A zone of the map: its type and name as the game writes them, and its outline in tiles.
#[derive(Debug, Clone)]
pub struct Zone {
    pub kind: String,
    pub name: String,
    pub ring: Vec<(f32, f32)>,
}

fn after<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    let at = line.find(key)? + key.len();
    Some(line[at..].trim_start_matches([' ', '=']).trim_start())
}

fn quoted(line: &str, key: &str) -> Option<String> {
    let rest = after(line, key)?.strip_prefix('"')?;
    Some(rest[..rest.find('"')?].to_string())
}

fn number(line: &str, key: &str) -> Option<f32> {
    let rest = after(line, key)?;
    let end = rest.find(|c: char| !(c.is_ascii_digit() || c == '-' || c == '.')).unwrap_or(rest.len());
    rest[..end].parse().ok()
}

/// Reads `objects.lua`: ground-level zones only.
pub fn read_zones(path: &Path) -> Result<Vec<Zone>, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut zones = Vec::new();
    for line in text.lines() {
        let line = line.trim_start();
        if !line.starts_with('{') || number(line, " z ") != Some(0.0) {
            continue;
        }
        let (Some(kind), Some(name)) = (quoted(line, "type "), quoted(line, "name ")) else { continue };
        let ring = if let Some(points) = after(line, "points ") {
            let inner = &points[points.find('{').map_or(0, |i| i + 1)..points.find('}').unwrap_or(points.len())];
            let v: Vec<f32> = inner.split(',').filter_map(|s| s.trim().parse().ok()).collect();
            v.chunks_exact(2).map(|p| (p[0], p[1])).collect()
        } else {
            let (Some(x), Some(y), Some(w), Some(h)) = (number(line, " x "), number(line, " y "), number(line, "width "), number(line, "height ")) else { continue };
            vec![(x, y), (x + w, y), (x + w, y + h), (x, y + h)]
        };
        if ring.len() >= 3 {
            zones.push(Zone { kind, name, ring });
        }
    }
    Ok(zones)
}

/// A named street: its centre line in world tiles and its width.
#[derive(Debug, Clone)]
pub struct Street {
    pub name: String,
    pub width: f32,
    pub points: Vec<(f32, f32)>,
}

/// Reads `streets.xml`.
pub fn read_streets(path: &Path) -> Result<Vec<Street>, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let attr = |line: &str, key: &str| -> Option<String> {
        let at = line.find(&format!("{key}=\""))? + key.len() + 2;
        Some(line[at..at + line[at..].find('"')?].to_string())
    };
    let mut streets: Vec<Street> = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with("<street ") {
            streets.push(Street { name: attr(line, "name").unwrap_or_default(), width: attr(line, "width").and_then(|w| w.parse().ok()).unwrap_or(0.0), points: Vec::new() });
        } else if line.starts_with("<point ") {
            if let (Some(s), Some(x), Some(y)) = (streets.last_mut(), attr(line, "x").and_then(|v| v.parse().ok()), attr(line, "y").and_then(|v| v.parse().ok())) {
                s.points.push((x, y));
            }
        }
    }
    Ok(streets)
}

/// Fills a polygon (even-odd over all its rings) on a grid of samples `step` tiles apart, the
/// first sample half a step from the origin. Calls `span(row, first, last)` with inclusive
/// sample columns for each run of samples inside. Rows and columns outside `0..rows`,
/// `0..cols` are clipped.
pub fn fill_polygon(rings: &[Vec<(f32, f32)>], step: f32, cols: i32, rows: i32, xs: &mut Vec<f32>, mut span: impl FnMut(i32, i32, i32)) {
    let (mut lo, mut hi) = (f32::MAX, f32::MIN);
    for r in rings {
        for p in r {
            lo = lo.min(p.1);
            hi = hi.max(p.1);
        }
    }
    if lo > hi {
        return;
    }
    let (r0, r1) = (((lo / step - 0.5).ceil() as i32).max(0), ((hi / step - 0.5).floor() as i32).min(rows - 1));
    for row in r0..=r1 {
        let y = (row as f32 + 0.5) * step;
        xs.clear();
        for ring in rings {
            let n = ring.len();
            for i in 0..n {
                let (a, b) = (ring[i], ring[(i + 1) % n]);
                if (a.1 <= y) != (b.1 <= y) {
                    xs.push(a.0 + (y - a.1) / (b.1 - a.1) * (b.0 - a.0));
                }
            }
        }
        xs.sort_by(|a, b| a.total_cmp(b));
        for pair in xs.chunks_exact(2) {
            let (c0, c1) = (((pair[0] / step - 0.5).ceil() as i32).max(0), ((pair[1] / step - 0.5).floor() as i32).min(cols - 1));
            if c0 <= c1 {
                span(row, c0, c1);
            }
        }
    }
}
