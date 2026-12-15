//! A picture of the map and its hordes, so a person can see the simulation: an RGB image and a
//! PNG writer with no dependencies (run-length matches in fixed-Huffman deflate, which is
//! plenty for a map).

use crate::ground;
use crate::{Core, World, FLAG_MEGA, ZONE_BESIEGE};

pub struct Image {
    pub w: usize,
    pub h: usize,
    pub rgb: Vec<u8>,
}

/// Which part of the world an image shows: the tile at its corner and tiles per pixel.
#[derive(Debug, Clone, Copy)]
pub struct View {
    pub x0: f32,
    pub y0: f32,
    pub tiles_per_px: f32,
    pub w: usize,
    pub h: usize,
}

impl View {
    /// The whole map at `tiles_per_px`.
    pub fn whole(world: &World, tiles_per_px: f32) -> View {
        let (ew, eh) = world.extent();
        View { x0: world.ground.x0 as f32, y0: world.ground.y0 as f32, tiles_per_px, w: (ew / tiles_per_px).ceil() as usize, h: (eh / tiles_per_px).ceil() as usize }
    }

    fn px(&self, x: f32, y: f32) -> (f32, f32) {
        ((x - self.x0) / self.tiles_per_px, (y - self.y0) / self.tiles_per_px)
    }
}

const COLOURS: [[u8; 3]; 8] = [
    [38, 84, 160],   // water
    [16, 16, 20],    // off the map
    [34, 62, 40],    // forest
    [84, 100, 66],   // open
    [150, 112, 92],  // building
    [140, 126, 90],  // track
    [196, 192, 182], // road
    [250, 214, 80],  // bridge
];

/// Colour of a horde by what it is doing: idle and settled red, roaming orange, after a noise
/// yellow, migrating magenta, besieging white.
pub const STATE_COLOURS: [[u8; 3]; 6] = [[226, 52, 44], [255, 140, 30], [255, 240, 60], [240, 70, 230], [200, 40, 40], [255, 255, 255]];

impl Image {
    pub fn new(w: usize, h: usize) -> Image {
        Image { w, h, rgb: vec![0; w * h * 3] }
    }

    #[inline]
    pub fn put(&mut self, x: i32, y: i32, c: [u8; 3]) {
        if x >= 0 && y >= 0 && (x as usize) < self.w && (y as usize) < self.h {
            let o = (y as usize * self.w + x as usize) * 3;
            self.rgb[o..o + 3].copy_from_slice(&c);
        }
    }

    pub fn disc(&mut self, cx: f32, cy: f32, r: f32, c: [u8; 3]) {
        let ri = r.ceil() as i32;
        for dy in -ri..=ri {
            for dx in -ri..=ri {
                if (dx * dx + dy * dy) as f32 <= r * r + 0.5 {
                    self.put(cx as i32 + dx, cy as i32 + dy, c);
                }
            }
        }
    }

    pub fn ring(&mut self, cx: f32, cy: f32, r: f32, c: [u8; 3]) {
        let steps = (r * 8.0).max(16.0) as i32;
        for k in 0..steps {
            let a = k as f32 / steps as f32 * std::f32::consts::TAU;
            self.put((cx + r * a.cos()) as i32, (cy + r * a.sin()) as i32, c);
        }
    }

    pub fn rect(&mut self, x0: f32, y0: f32, x1: f32, y1: f32, c: [u8; 3]) {
        for x in x0 as i32..=x1 as i32 {
            self.put(x, y0 as i32, c);
            self.put(x, y1 as i32, c);
        }
        for y in y0 as i32..=y1 as i32 {
            self.put(x0 as i32, y, c);
            self.put(x1 as i32, y, c);
        }
    }

    /// Encodes the image as a PNG file.
    pub fn png(&self) -> Vec<u8> {
        // each row: filter 1 (difference from the pixel to the left), then the bytes
        let mut raw = Vec::with_capacity((self.w * 3 + 1) * self.h);
        for y in 0..self.h {
            raw.push(1);
            let row = &self.rgb[y * self.w * 3..(y + 1) * self.w * 3];
            for (i, v) in row.iter().enumerate() {
                raw.push(v.wrapping_sub(if i >= 3 { row[i - 3] } else { 0 }));
            }
        }
        let mut out = Vec::new();
        out.extend(b"\x89PNG\r\n\x1a\n");
        let mut head = Vec::new();
        head.extend((self.w as u32).to_be_bytes());
        head.extend((self.h as u32).to_be_bytes());
        head.extend([8, 2, 0, 0, 0]);
        chunk(&mut out, b"IHDR", &head);
        chunk(&mut out, b"IDAT", &zlib(&raw));
        chunk(&mut out, b"IEND", &[]);
        out
    }
}

fn chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    out.extend((data.len() as u32).to_be_bytes());
    let start = out.len();
    out.extend(kind);
    out.extend(data);
    let crc = crc32(&out[start..]);
    out.extend(crc.to_be_bytes());
}

pub fn crc32(data: &[u8]) -> u32 {
    let mut c = !0u32;
    for b in data {
        c ^= *b as u32;
        for _ in 0..8 {
            c = if c & 1 != 0 { 0xEDB8_8320 ^ (c >> 1) } else { c >> 1 };
        }
    }
    !c
}

pub fn adler32(data: &[u8]) -> u32 {
    let (mut a, mut b) = (1u32, 0u32);
    for chunk in data.chunks(5552) {
        for v in chunk {
            a += *v as u32;
            b += a;
        }
        a %= 65521;
        b %= 65521;
    }
    b << 16 | a
}

struct Bits {
    out: Vec<u8>,
    acc: u64,
    n: u32,
}

impl Bits {
    /// Appends `n` bits, least significant first.
    fn put(&mut self, v: u32, n: u32) {
        self.acc |= (v as u64) << self.n;
        self.n += n;
        while self.n >= 8 {
            self.out.push(self.acc as u8);
            self.acc >>= 8;
            self.n -= 8;
        }
    }

    /// Appends a Huffman code: most significant bit first.
    fn code(&mut self, v: u32, n: u32) {
        self.put(v.reverse_bits() >> (32 - n), n);
    }

    /// A literal or length symbol in deflate's fixed code.
    fn symbol(&mut self, s: u32) {
        match s {
            0..=143 => self.code(0x30 + s, 8),
            144..=255 => self.code(0x190 + s - 144, 9),
            256..=279 => self.code(s - 256, 7),
            _ => self.code(0xC0 + s - 280, 8),
        }
    }
}

/// A zlib stream of `data`: one fixed-Huffman block whose only matches are runs of one byte.
pub fn zlib(data: &[u8]) -> Vec<u8> {
    const LEN_BASE: [u32; 29] = [3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131, 163, 195, 227, 258];
    const LEN_EXTRA: [u32; 29] = [0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0];
    let mut b = Bits { out: vec![0x78, 0x01], acc: 0, n: 0 };
    b.put(1, 1); // last block
    b.put(1, 2); // fixed Huffman
    let mut i = 0;
    while i < data.len() {
        let mut run = 0;
        if i > 0 {
            while run < 258 && i + run < data.len() && data[i + run] == data[i - 1] {
                run += 1;
            }
        }
        if run >= 3 {
            let k = (0..29).rev().find(|k| LEN_BASE[*k] as usize <= run).unwrap();
            b.symbol(257 + k as u32);
            b.put(run as u32 - LEN_BASE[k], LEN_EXTRA[k]);
            b.code(0, 5); // distance 1
            i += run;
        } else {
            b.symbol(data[i] as u32);
            i += 1;
        }
    }
    b.symbol(256);
    if b.n > 0 {
        b.put(0, 8 - b.n);
    }
    b.out.extend(adler32(data).to_be_bytes());
    b.out
}

/// Draws the ground. At more than a patch per pixel a pixel shows the most telling thing in
/// it: a bridge, then a road, a track, a building, then whatever covers most.
pub fn ground(world: &World, v: &View) -> Image {
    let g = &world.ground;
    let mut img = Image::new(v.w, v.h);
    let span = (v.tiles_per_px / g.cell).max(1.0);
    for py in 0..v.h {
        for px in 0..v.w {
            let (wx, wy) = (v.x0 + px as f32 * v.tiles_per_px, v.y0 + py as f32 * v.tiles_per_px);
            let (cx0, cy0) = (((wx - g.x0 as f32) / g.cell).floor() as i32, ((wy - g.y0 as f32) / g.cell).floor() as i32);
            let n = span.round() as i32;
            let mut seen = [0u32; 8];
            for cy in cy0..cy0 + n {
                for cx in cx0..cx0 + n {
                    let class = if cx < 0 || cy < 0 || cx >= g.w as i32 || cy >= g.h as i32 { ground::VOID } else { g.cells[cy as usize * g.w + cx as usize] & 7 };
                    seen[class as usize] += 1;
                }
            }
            let all = (n * n) as u32;
            let class = if seen[ground::BRIDGE as usize] > 0 {
                ground::BRIDGE
            } else if seen[ground::ROAD as usize] > 0 {
                ground::ROAD
            } else if seen[ground::WATER as usize] * 2 >= all {
                ground::WATER
            } else if seen[ground::TRACK as usize] > 0 {
                ground::TRACK
            } else if seen[ground::BUILDING as usize] * 4 >= all {
                ground::BUILDING
            } else {
                (0..8u8).max_by_key(|c| seen[*c as usize]).unwrap()
            };
            let o = (py * v.w + px) * 3;
            img.rgb[o..o + 3].copy_from_slice(&COLOURS[class as usize]);
        }
    }
    img
}

/// Draws the simulation on a picture of the ground: places as cyan rings, zones as rectangles
/// (green; white if besieged), players as blue crosses with their spawn ring, hordes as dots
/// coloured by state and sized by number, mega-hordes ringed in cyan.
pub fn overlay(img: &mut Image, v: &View, sim: &Core) {
    for (_, p) in sim.pois() {
        let (x, y) = v.px(p.x, p.y);
        img.ring(x, y, (p.radius / v.tiles_per_px).max(3.0), [70, 200, 210]);
    }
    for z in sim.zones() {
        let ((x0, y0), (x1, y1)) = (v.px(z.x0, z.y0), v.px(z.x1, z.y1));
        img.rect(x0, y0, x1, y1, if z.mode & ZONE_BESIEGE != 0 { [255, 255, 255] } else { [80, 255, 120] });
    }
    for i in 0..sim.hordes() {
        let (hx, hy, count, state) = sim.horde(i);
        let (x, y) = v.px(hx, hy);
        let r = ((count as f32).sqrt() * 0.22 / v.tiles_per_px.sqrt()).clamp(0.8, 14.0);
        img.disc(x, y, r, STATE_COLOURS[state as usize]);
        if sim.horde_more(i).2 & FLAG_MEGA != 0 {
            img.ring(x, y, r + 3.0, [0, 255, 255]);
            img.ring(x, y, r + 4.0, [0, 255, 255]);
        }
    }
    for p in sim.players() {
        let (x, y) = v.px(p.x, p.y);
        for d in -4..=4 {
            img.put(x as i32 + d, y as i32, [90, 170, 255]);
            img.put(x as i32, y as i32 + d, [90, 170, 255]);
        }
        img.ring(x, y, sim.settings.spawn_max / v.tiles_per_px, [90, 170, 255]);
    }
}
