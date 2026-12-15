//! Binary and text readers for Project Zomboid 42.22.2's real map files.
//!
//! Offline and read-only: reads `media/maps/<map>/` and `media/tile_definitions/*.tiles.txt`
//! in place without touching user saves or game files.
//!
//! Formats parsed to the exact last byte:
//! - `chunkdata_X_Y.bin` (`256 x 256` square flags per cell)
//! - `X_Y.lotheader` (`LOTH` v0/v1: tile table, level bounds, rooms, buildings, `32x32` zombie intensity)
//! - `world_X_Y.lotpack` (`LOTP` v0/v1: `32x32` multi-storey chunk streams -> `Chunk`s)
//! - `*.tiles.txt` (tile sprite property definitions -> `u16` `TILE_*` flags)
//! - `worldmap.xml.bin` (`IGMB` vector roads, water, forests)
//! - `objects.lua` (ground zones)
//! - `streets.xml` (named street polylines)

use std::collections::HashMap;
use std::path::Path;

use crate::chunk::{
    CHUNK_DIM, CHUNKS_PER_CELL, Chunk, TILE_DOOR_N, TILE_DOOR_W, TILE_FLOOR, TILE_INDOOR,
    TILE_ROOF, TILE_SOLID, TILE_STAIRS, TILE_WALL_N, TILE_WALL_W, TILE_WATER, TILE_WIN_N,
    TILE_WIN_W,
};

pub const SQ_SOLID: u8 = 1;
pub const SQ_WALL_N: u8 = 2;
pub const SQ_WALL_W: u8 = 4;
pub const SQ_WATER: u8 = 8;
pub const SQ_ROOM: u8 = 16;
pub const SQ_BORDER: u8 = 32;

struct Cursor<'a> {
    b: &'a [u8],
    p: usize,
}

impl<'a> Cursor<'a> {
    fn u8(&mut self) -> Result<u8, String> {
        let v = *self.b.get(self.p).ok_or("unexpected EOF (u8)")?;
        self.p += 1;
        Ok(v)
    }

    fn i16(&mut self) -> Result<i16, String> {
        let s = self.b.get(self.p..self.p + 2).ok_or("unexpected EOF (i16)")?;
        self.p += 2;
        Ok(i16::from_le_bytes([s[0], s[1]]))
    }

    fn i32(&mut self) -> Result<i32, String> {
        let s = self.b.get(self.p..self.p + 4).ok_or("unexpected EOF (i32)")?;
        self.p += 4;
        Ok(i32::from_le_bytes([s[0], s[1], s[2], s[3]]))
    }

    fn line_trimmed(&mut self) -> Result<&'a str, String> {
        let rest = self.b.get(self.p..).ok_or("unexpected EOF (line)")?;
        let end = rest.iter().position(|&c| c == b'\n').ok_or("unterminated line")?;
        let slice = &rest[..end];
        self.p += end + 1;
        let s = std::str::from_utf8(slice).map_err(|_| "non-UTF8 string in lotheader")?;
        Ok(s.trim())
    }
}

/// Decodes `chunkdata_X_Y.bin` into `256 x 256` square flag bytes (row-major `ly * 256 + lx`).
pub fn read_chunkdata(dir: &Path, cx: i32, cy: i32) -> Result<Option<Vec<u8>>, String> {
    let path = dir.join(format!("chunkdata_{cx}_{cy}.bin"));
    let bytes = match std::fs::read(&path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    decode_chunkdata(&bytes).map(Some).map_err(|e| format!("{}: {e}", path.display()))
}

pub fn decode_chunkdata(b: &[u8]) -> Result<Vec<u8>, String> {
    if b.len() < 2 {
        return Err("truncated chunkdata header".into());
    }
    let mut sq = vec![0u8; 256 * 256];
    let mut p = 2usize;
    for row in 0..32usize {
        for col in 0..32usize {
            let kind = *b.get(p).ok_or("truncated chunkdata tag")?;
            p += 1;
            let fill = match kind {
                0 | 1 => continue,
                2 => {
                    let s = b.get(p..p + 64).ok_or("truncated chunkdata block")?;
                    p += 64;
                    for (i, &v) in s.iter().enumerate() {
                        let (lx, ly) = (i % 8, i / 8);
                        sq[(row * 8 + ly) * 256 + col * 8 + lx] = v;
                    }
                    continue;
                }
                3 => SQ_WATER,
                4 => SQ_ROOM,
                5 => SQ_BORDER,
                other => return Err(format!("unknown chunkdata tag {other}")),
            };
            for ly in 0..8usize {
                let start = (row * 8 + ly) * 256 + col * 8;
                sq[start..start + 8].fill(fill);
            }
        }
    }
    if p != b.len() {
        return Err(format!("{} trailing bytes in chunkdata", b.len() - p));
    }
    Ok(sq)
}

#[derive(Clone, Debug)]
pub struct RoomRect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

#[derive(Clone, Debug)]
pub struct LotRoom {
    pub name: String,
    pub level: i32,
    pub rects: Vec<RoomRect>,
}

#[derive(Clone, Debug)]
pub struct LotBuilding {
    pub room_indices: Vec<u32>,
}

/// Complete parsed `X_Y.lotheader` record, verified to EOF (`zombie_intensity` = 1024 bytes).
#[derive(Clone, Debug)]
pub struct LotHeaderData {
    pub cell_x: i32,
    pub cell_y: i32,
    pub version: i32,
    pub min_level: i32,
    pub max_level: i32,
    pub tiles_used: Vec<String>,
    pub rooms: Vec<LotRoom>,
    pub buildings: Vec<LotBuilding>,
    pub zombie_intensity: [u8; 1024],
}

pub fn read_lotheader(dir: &Path, cell_x: i32, cell_y: i32) -> Result<Option<LotHeaderData>, String> {
    let path = dir.join(format!("{cell_x}_{cell_y}.lotheader"));
    let bytes = match std::fs::read(&path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    decode_lotheader(&bytes, cell_x, cell_y)
        .map(Some)
        .map_err(|e| format!("{}: {e}", path.display()))
}

pub fn decode_lotheader(bytes: &[u8], cell_x: i32, cell_y: i32) -> Result<LotHeaderData, String> {
    let mut c = Cursor { b: bytes, p: 0 };
    if bytes.get(..4) == Some(b"LOTH") {
        c.p = 4;
    }
    let version = c.i32()?;
    if !(0..=1).contains(&version) {
        return Err(format!("unsupported lotheader version {version}"));
    }
    let tile_count = c.i32()?;
    if !(0..=500_000).contains(&tile_count) {
        return Err(format!("invalid tile_count {tile_count}"));
    }
    let mut tiles_used = Vec::with_capacity(tile_count as usize);
    for _ in 0..tile_count {
        tiles_used.push(c.line_trimmed()?.to_string());
    }
    if version == 0 {
        let _ = c.u8()?;
    }
    let width = c.i32()?;
    let height = c.i32()?;
    if width != 8 || height != 8 {
        return Err(format!("unexpected chunk dimensions {width}x{height}"));
    }
    let (min_level, max_level) = if version == 0 {
        (0, c.i32()? - 1)
    } else {
        (c.i32()?, c.i32()?)
    };
    let room_count = c.i32()?;
    if !(0..=100_000).contains(&room_count) {
        return Err(format!("invalid room_count {room_count}"));
    }
    let mut rooms = Vec::with_capacity(room_count as usize);
    for _ in 0..room_count {
        let name = c.line_trimmed()?.to_string();
        let level = c.i32()?;
        let rect_count = c.i32()?;
        if !(0..=10_000).contains(&rect_count) {
            return Err("invalid room rect_count".into());
        }
        let mut rects = Vec::with_capacity(rect_count as usize);
        for _ in 0..rect_count {
            rects.push(RoomRect {
                x: c.i32()?,
                y: c.i32()?,
                w: c.i32()?,
                h: c.i32()?,
            });
        }
        let meta_objs = c.i32()?;
        if !(0..=100_000).contains(&meta_objs) {
            return Err("invalid room meta_objs".into());
        }
        for _ in 0..meta_objs {
            let _ = (c.i32()?, c.i32()?, c.i32()?);
        }
        rooms.push(LotRoom { name, level, rects });
    }
    let building_count = c.i32()?;
    if !(0..=100_000).contains(&building_count) {
        return Err(format!("invalid building_count {building_count}"));
    }
    let mut buildings = Vec::with_capacity(building_count as usize);
    for _ in 0..building_count {
        let nrooms = c.i32()?;
        if nrooms < 0 || nrooms > room_count {
            return Err("invalid building room count".into());
        }
        let mut room_indices = Vec::with_capacity(nrooms as usize);
        for _ in 0..nrooms {
            let idx = c.i32()?;
            if idx < 0 || idx >= room_count {
                return Err("building room index out of bounds".into());
            }
            room_indices.push(idx as u32);
        }
        buildings.push(LotBuilding { room_indices });
    }
    let zslice = bytes
        .get(c.p..c.p + 1024)
        .ok_or("truncated zombie_intensity table")?;
    let mut zombie_intensity = [0u8; 1024];
    zombie_intensity.copy_from_slice(zslice);
    c.p += 1024;
    if c.p != bytes.len() {
        return Err(format!("{} trailing bytes in lotheader", bytes.len() - c.p));
    }
    Ok(LotHeaderData {
        cell_x,
        cell_y,
        version,
        min_level,
        max_level,
        tiles_used,
        rooms,
        buildings,
        zombie_intensity,
    })
}

/// Maps sprite names (`<tileset>_<id>`) from PZ 42.22.2 `.tiles.txt` files to `u16` `TILE_*` flags.
#[derive(Clone, Debug, Default)]
pub struct TileCatalog {
    pub flags: HashMap<String, u16>,
}

impl TileCatalog {
    /// Reads all `*.tiles.txt` files inside `tile_defs_dir` (`media/tile_definitions`).
    pub fn load_dir(tile_defs_dir: &Path) -> Result<Self, String> {
        let mut entries: Vec<_> = std::fs::read_dir(tile_defs_dir)
            .map_err(|e| format!("{}: {e}", tile_defs_dir.display()))?
            .filter_map(|r| r.ok().map(|e| e.path()))
            .filter(|p| {
                p.file_name()
                    .and_then(|s| s.to_str())
                    .is_some_and(|s| s.ends_with(".tiles.txt"))
            })
            .collect();
        entries.sort();
        let mut cat = TileCatalog {
            flags: HashMap::with_capacity(65_536),
        };
        for path in entries {
            let text = std::fs::read_to_string(&path)
                .map_err(|e| format!("{}: {e}", path.display()))?;
            cat.parse_tiles_txt(&text);
        }
        Ok(cat)
    }

    pub fn parse_tiles_txt(&mut self, text: &str) {
        let mut current_file = String::new();
        let mut cols = 8u32;
        let mut in_tile = false;
        let mut tile_idx = 0u32;
        let mut tflags = 0u16;

        for raw in text.lines() {
            let line = raw.trim();
            if line.is_empty() || line.starts_with("//") {
                continue;
            }
            if line == "tile" {
                in_tile = true;
                tflags = 0;
                tile_idx = 0;
                continue;
            }
            if line == "}" {
                if in_tile {
                    if tflags != 0 && !current_file.is_empty() {
                        self.flags
                            .entry(format!("{current_file}_{tile_idx}"))
                            .and_modify(|e| *e |= tflags)
                            .or_insert(tflags);
                    }
                    in_tile = false;
                }
                continue;
            }
            let Some((k, v)) = line.split_once('=') else {
                continue;
            };
            let key = k.trim();
            let val = v.trim();
            if !in_tile {
                if key == "file" {
                    current_file.clear();
                    current_file.push_str(val);
                } else if key == "size" {
                    if let Some((w, _)) = val.split_once(',') {
                        cols = w.trim().parse().unwrap_or(8);
                    }
                }
                continue;
            }
            match key {
                "xy" => {
                    if let Some((xs, ys)) = val.split_once(',') {
                        let x: u32 = xs.trim().parse().unwrap_or(0);
                        let y: u32 = ys.trim().parse().unwrap_or(0);
                        tile_idx = y * cols + x;
                    }
                }
                "solidfloor" | "attachedFloor" => tflags |= TILE_FLOOR,
                "WallN" => tflags |= TILE_WALL_N,
                "WallW" => tflags |= TILE_WALL_W,
                "WallNW" => tflags |= TILE_WALL_N | TILE_WALL_W,
                "DoorWallN" | "doorN" => tflags |= TILE_DOOR_N,
                "DoorWallW" | "doorW" => tflags |= TILE_DOOR_W,
                "WindowN" => tflags |= TILE_WIN_N,
                "WindowW" => tflags |= TILE_WIN_W,
                "water" => tflags |= TILE_WATER,
                "solid" | "solidtrans" => tflags |= TILE_SOLID,
                "StairsBN" | "StairsMN" | "StairsTN" | "StairsBW" | "StairsMW" | "StairsTW" => {
                    tflags |= TILE_STAIRS | TILE_FLOOR;
                }
                _ => {}
            }
        }
    }

    /// Heuristic fallback if a sprite name is evaluated without `.tiles.txt` loaded.
    pub fn classify_name(&self, name: &str) -> u16 {
        if let Some(&f) = self.flags.get(name) {
            return f;
        }
        if name.starts_with("blends_natural_02") || name.contains("water_") {
            TILE_WATER
        } else if name.starts_with("floors_") || name.starts_with("blends_") || name.starts_with("carpentry_02_5") {
            TILE_FLOOR
        } else {
            0
        }
    }
}

/// Decodes all `32 x 32` (`1024`) multi-storey chunks of one `world_X_Y.lotpack` cell!
pub fn read_lotpack_cell(
    dir: &Path,
    header: &LotHeaderData,
    catalog: &TileCatalog,
) -> Result<Option<Vec<Chunk>>, String> {
    let path = dir.join(format!("world_{}_{}.lotpack", header.cell_x, header.cell_y));
    let bytes = match std::fs::read(&path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    decode_lotpack_cell(&bytes, header, catalog).map(Some)
}

pub fn decode_lotpack_cell(
    bytes: &[u8],
    header: &LotHeaderData,
    catalog: &TileCatalog,
) -> Result<Vec<Chunk>, String> {
    let resolved: Vec<u16> = header
        .tiles_used
        .iter()
        .map(|name| catalog.classify_name(name))
        .collect();

    let (version, table_base) = if bytes.get(..4) == Some(b"LOTP") {
        let mut c = Cursor { b: bytes, p: 4 };
        let ver = c.i32()?;
        if !(0..=1).contains(&ver) {
            return Err(format!("unsupported lotpack version {ver}"));
        }
        let chunk_count = c.i32()?;
        if chunk_count != 1024 {
            return Err(format!("unexpected lotpack chunk count {chunk_count}"));
        }
        (ver, 12usize)
    } else {
        let mut c = Cursor { b: bytes, p: 0 };
        let chunk_count = c.i32()?;
        if chunk_count != 1024 {
            return Err(format!("unexpected legacy lotpack chunk count {chunk_count}"));
        }
        (0, 4usize)
    };
    let _ = version;

    let min_z = header.min_level.max(-32);
    let max_z = header.max_level.min(31);
    let mut chunks = Vec::with_capacity(1024);

    for lx in 0..CHUNKS_PER_CELL {
        for ly in 0..CHUNKS_PER_CELL {
            let idx = (lx * 32 + ly) as usize;
            let off_pos = table_base + idx * 8;
            let off_slice = bytes
                .get(off_pos..off_pos + 4)
                .ok_or("truncated lotpack offset table")?;
            let data_offset = i32::from_le_bytes([
                off_slice[0],
                off_slice[1],
                off_slice[2],
                off_slice[3],
            ]) as usize;
            let mut cur = Cursor {
                b: bytes,
                p: data_offset,
            };

            let world_cx = header.cell_x * CHUNKS_PER_CELL + lx;
            let world_cy = header.cell_y * CHUNKS_PER_CELL + ly;
            let mut ch = Chunk::new(world_cx, world_cy, min_z as i8, max_z as i8);
            // Clear the default z=0 floor before populating exact lotpack squares.
            for lvl in &mut ch.levels {
                lvl.tiles.fill(0);
            }

            let mut skip = 0i32;
            for z in min_z..=max_z {
                for x in 0..CHUNK_DIM as usize {
                    for y in 0..CHUNK_DIM as usize {
                        if skip > 0 {
                            skip -= 1;
                            continue;
                        }
                        let count = cur.i32()?;
                        if count == -1 {
                            skip = cur.i32()?;
                            if skip > 0 {
                                skip -= 1;
                                continue;
                            }
                        }
                        if count <= 1 {
                            continue;
                        }
                        let room_id = cur.i32()?;
                        let mut f = if room_id != -1 { TILE_INDOOR } else { 0 };
                        for _ in 1..count {
                            let tid = cur.i32()?;
                            if let Some(&tf) = resolved.get(tid as usize) {
                                f |= tf;
                            }
                        }
                        if z == 0 && (f & TILE_WATER == 0) {
                            f |= TILE_FLOOR;
                        }
                        if let Some(lvl) = ch.level_mut(z) {
                            lvl.set(x, y, f);
                        }
                    }
                }
            }
            // Mark roofed squares where an upper storey has a floor or indoor ceiling directly above.
            for z in min_z..max_z {
                for y in 0..8usize {
                    for x in 0..8usize {
                        let above = ch.level(z + 1).map_or(0, |u| u.get(x, y));
                        if above & (TILE_FLOOR | TILE_INDOOR) != 0 {
                            if let Some(lvl) = ch.level_mut(z) {
                                let cur_f = lvl.get(x, y);
                                lvl.set(x, y, cur_f | TILE_ROOF);
                            }
                        }
                    }
                }
            }
            chunks.push(ch);
        }
    }
    Ok(chunks)
}

#[derive(Debug, Clone)]
pub struct MapFeature {
    pub geometry: String,
    pub rings: Vec<Vec<(f32, f32)>>,
    pub props: Vec<(String, String)>,
}

impl MapFeature {
    pub fn prop(&self, key: &str) -> Option<&str> {
        self.props
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }
}

/// Reads `worldmap*.xml.bin` ("IGMB") to its exact last byte.
pub fn read_worldmap(path: &Path) -> Result<((i32, i32), Vec<MapFeature>), String> {
    let b = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    if b.get(..4) != Some(b"IGMB") {
        return Err(format!("{}: missing IGMB header", path.display()));
    }
    let mut c = Cursor { b: &b, p: 4 };
    let _version = c.i32()?;
    let cell = c.i32()?;
    let (w, h) = (c.i32()?, c.i32()?);
    let nstrings = c.i32()?;
    if !(0..=1_000_000).contains(&nstrings) {
        return Err("invalid worldmap string count".into());
    }
    let mut strings = Vec::with_capacity(nstrings as usize);
    for _ in 0..nstrings {
        let len = c.i16()? as usize;
        let s = b.get(c.p..c.p + len).ok_or("truncated worldmap string")?;
        strings.push(String::from_utf8_lossy(s).into_owned());
        c.p += len;
    }
    let get_str = |idx: i16| -> Result<String, String> {
        strings
            .get(idx as usize)
            .cloned()
            .ok_or_else(|| format!("bad string index {idx}"))
    };
    let mut features = Vec::new();
    for _ in 0..w * h {
        let x = c.i32()?;
        if x == -1 {
            continue;
        }
        let y = c.i32()?;
        let nf = c.i32()?;
        for _ in 0..nf {
            let geometry = get_str(c.i16()?)?;
            let nrings = c.u8()?;
            let mut rings = Vec::with_capacity(nrings as usize);
            for _ in 0..nrings {
                let npts = c.i16()?;
                let mut ring = Vec::with_capacity(npts.max(0) as usize);
                for _ in 0..npts {
                    let (px, py) = (c.i16()?, c.i16()?);
                    ring.push(((x * cell + px as i32) as f32, (y * cell + py as i32) as f32));
                }
                rings.push(ring);
            }
            let nprops = c.u8()?;
            let mut props = Vec::with_capacity(nprops as usize);
            for _ in 0..nprops {
                props.push((get_str(c.i16()?)?, get_str(c.i16()?)?));
            }
            features.push(MapFeature {
                geometry,
                rings,
                props,
            });
        }
    }
    if c.p != b.len() {
        return Err(format!(
            "{}: {} trailing bytes",
            path.display(),
            b.len() - c.p
        ));
    }
    Ok(((w, h), features))
}

#[derive(Debug, Clone)]
pub struct MapZone {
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
    let end = rest
        .find(|c: char| !(c.is_ascii_digit() || c == '-' || c == '.'))
        .unwrap_or(rest.len());
    rest[..end].parse().ok()
}

/// Reads ground-level (`z == 0`) zones from `objects.lua`.
pub fn read_zones(path: &Path) -> Result<Vec<MapZone>, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut zones = Vec::new();
    for line in text.lines() {
        let line = line.trim_start();
        if !line.starts_with('{') || number(line, " z ") != Some(0.0) {
            continue;
        }
        let (Some(kind), Some(name)) = (quoted(line, "type "), quoted(line, "name ")) else {
            continue;
        };
        let ring = if let Some(points) = after(line, "points ") {
            let inner = &points[points.find('{').map_or(0, |i| i + 1)
                ..points.find('}').unwrap_or(points.len())];
            let v: Vec<f32> = inner
                .split(',')
                .filter_map(|s| s.trim().parse().ok())
                .collect();
            v.chunks_exact(2).map(|p| (p[0], p[1])).collect()
        } else {
            let (Some(x), Some(y), Some(w), Some(h)) = (
                number(line, " x "),
                number(line, " y "),
                number(line, "width "),
                number(line, "height "),
            ) else {
                continue;
            };
            vec![(x, y), (x + w, y), (x + w, y + h), (x, y + h)]
        };
        if ring.len() >= 3 {
            zones.push(MapZone { kind, name, ring });
        }
    }
    Ok(zones)
}

#[derive(Debug, Clone)]
pub struct Street {
    pub name: String,
    pub width: f32,
    pub points: Vec<(f32, f32)>,
}

pub fn read_streets(path: &Path) -> Result<Vec<Street>, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let attr = |line: &str, key: &str| -> Option<String> {
        let pat = format!("{key}=\"");
        let at = line.find(&pat)? + pat.len();
        Some(line[at..at + line[at..].find('"')?].to_string())
    };
    let mut streets: Vec<Street> = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with("<street ") {
            streets.push(Street {
                name: attr(line, "name").unwrap_or_default(),
                width: attr(line, "width")
                    .and_then(|w| w.parse().ok())
                    .unwrap_or(0.0),
                points: Vec::new(),
            });
        } else if line.starts_with("<point ") {
            if let (Some(s), Some(x), Some(y)) = (
                streets.last_mut(),
                attr(line, "x").and_then(|v| v.parse().ok()),
                attr(line, "y").and_then(|v| v.parse().ok()),
            ) {
                s.points.push((x, y));
            }
        }
    }
    Ok(streets)
}

/// Even-odd scanline polygon rasterizer onto a grid of sample spacing `step`.
pub fn fill_polygon(
    rings: &[Vec<(f32, f32)>],
    step: f32,
    cols: i32,
    rows: i32,
    xs: &mut Vec<f32>,
    mut span: impl FnMut(i32, i32, i32),
) {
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
    let r0 = ((lo / step - 0.5).ceil() as i32).max(0);
    let r1 = ((hi / step - 0.5).floor() as i32).min(rows - 1);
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
            let c0 = ((pair[0] / step - 0.5).ceil() as i32).max(0);
            let c1 = ((pair[1] / step - 0.5).floor() as i32).min(cols - 1);
            if c0 <= c1 {
                span(row, c0, c1);
            }
        }
    }
}

/// The real map's chunks covering tiles `[tx0, tx0 + w) x [ty0, ty0 + h)` (world tile
/// coordinates), decoded from `map_dir`'s `.lotheader`/`.lotpack` cells with `catalog`'s flags.
/// Cells with no file are skipped (open ground). Read only.
pub fn load_map_window(map_dir: &Path, catalog: &TileCatalog, tx0: i32, ty0: i32, w: i32, h: i32) -> Result<Vec<Chunk>, String> {
    let cell = CHUNKS_PER_CELL * CHUNK_DIM;
    let (c0x, c1x) = (tx0.div_euclid(cell), (tx0 + w.max(1) - 1).div_euclid(cell));
    let (c0y, c1y) = (ty0.div_euclid(cell), (ty0 + h.max(1) - 1).div_euclid(cell));
    let dim = CHUNK_DIM;
    let (k0x, k1x) = (tx0.div_euclid(dim), (tx0 + w.max(1) - 1).div_euclid(dim));
    let (k0y, k1y) = (ty0.div_euclid(dim), (ty0 + h.max(1) - 1).div_euclid(dim));
    let mut out = Vec::new();
    for cx in c0x..=c1x {
        for cy in c0y..=c1y {
            let Some(header) = read_lotheader(map_dir, cx, cy)? else {
                continue;
            };
            let Some(chunks) = read_lotpack_cell(map_dir, &header, catalog)? else {
                continue;
            };
            out.extend(chunks.into_iter().filter(|c| (k0x..=k1x).contains(&c.cx) && (k0y..=k1y).contains(&c.cy)));
        }
    }
    Ok(out)
}
