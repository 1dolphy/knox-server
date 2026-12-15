//! Witness mode: hash each chunk exactly as the server sends it.
//!
//! A witness player assembles the SentChunk (40) parts of every chunk it receives and hashes
//! the assembled bytes as received: compressed, with no inflate and no applying of object
//! packets (the rewind session's design, `~/knox-rewind/DESIGN.md` section 10, ask 1). The
//! rewind's check is three-way: (a) a chunk downloaded twice with nothing changed hashes the
//! same; (b) a griefed chunk differs; (c) after the rollback it equals the hash from before.
//!
//! What real-server capture 1 says about (a), offline (notes/WITNESS.md has the procedure):
//! the game's load tester downloaded 154 chunks two or three times while it walked. In all 209
//! pairs whose inflated bytes were equal, the compressed bytes were equal too (so the server
//! compressed the same bytes the same way, every time it was seen). 57 pairs differed in
//! the inflated bytes themselves, with no one changing the world on purpose: 3 only in the
//! chunk's world-generation blending flags, 54 in the chunk content. So (a) fails on a live
//! world for reasons that are not griefing; see notes/WITNESS.md.
//!
//! Memory: one assembly buffer per chunk in flight, bounded per witness ([`MAX_HELD_BYTES`],
//! [`MAX_PENDING`], [`MAX_CHUNK_BYTES`]); a chunk that would pass a bound is refused and
//! counted, never grown into. Buffers are freed when the chunk completes or its request is
//! cancelled ([`Assembler::retain`]).

use crate::pz::{self, id, recv::ChunkPart};
use crate::replay::Message;
use crate::wire::{hex, Reader};
use std::collections::{BTreeMap, HashMap};

/// The server sends a chunk in slices of this many bytes, the last one shorter: part i starts
/// at i * 1000 and there are ceil(size / 1000) parts (`PlayerDownloadServer$WorkerThread
/// .sendChunk`; true of every part of all 520 chunks in real-server capture 1).
pub const SLICE_BYTES: i32 = 1000;
/// A compressed chunk larger than this is refused (capture 1's largest: 4,810 bytes).
pub const MAX_CHUNK_BYTES: i32 = 1 << 20;
/// Assembly buffers one witness holds at once (a 13 x 13 area in flight is about 0.2 MB).
pub const MAX_HELD_BYTES: usize = 8 << 20;
/// Chunks one witness assembles at once (the 13 x 13 area is 169).
pub const MAX_PENDING: usize = 1024;

/// When a witness downloads its area again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Schedule {
    /// Re-request the whole area this long after the previous download of it completed
    /// (0: never; the witness then hashes only what it receives once).
    pub every_ms: u64,
}

// ---------------------------------------------------------------------------------------------
// SHA-256 (FIPS 180-4), std only.

const K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

pub struct Sha256 {
    h: [u32; 8],
    block: [u8; 64],
    n: usize,
    len: u64,
}

impl Default for Sha256 {
    fn default() -> Self {
        Self::new()
    }
}

impl Sha256 {
    pub fn new() -> Self {
        Sha256 {
            h: [0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19],
            block: [0; 64],
            n: 0,
            len: 0,
        }
    }

    fn compress(h: &mut [u32; 8], b: &[u8; 64]) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([b[4 * i], b[4 * i + 1], b[4 * i + 2], b[4 * i + 3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let [mut a, mut b_, mut c, mut d, mut e, mut f, mut g, mut hh] = *h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ (!e & g);
            let t1 = hh.wrapping_add(s1).wrapping_add(ch).wrapping_add(K[i]).wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b_) ^ (a & c) ^ (b_ & c);
            let t2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b_;
            b_ = a;
            a = t1.wrapping_add(t2);
        }
        for (x, y) in h.iter_mut().zip([a, b_, c, d, e, f, g, hh]) {
            *x = x.wrapping_add(y);
        }
    }

    pub fn update(&mut self, mut d: &[u8]) {
        self.len = self.len.wrapping_add(d.len() as u64);
        while !d.is_empty() {
            let k = (64 - self.n).min(d.len());
            self.block[self.n..self.n + k].copy_from_slice(&d[..k]);
            self.n += k;
            d = &d[k..];
            if self.n == 64 {
                Self::compress(&mut self.h, &self.block);
                self.n = 0;
            }
        }
    }

    pub fn finish(mut self) -> [u8; 32] {
        let bits = self.len.wrapping_mul(8);
        self.update(&[0x80]);
        while self.n != 56 {
            self.update(&[0]);
        }
        self.update(&bits.to_be_bytes());
        let mut out = [0u8; 32];
        for (i, v) in self.h.iter().enumerate() {
            out[4 * i..4 * i + 4].copy_from_slice(&v.to_be_bytes());
        }
        out
    }
}

pub fn sha256(d: &[u8]) -> [u8; 32] {
    let mut s = Sha256::new();
    s.update(d);
    s.finish()
}

// ---------------------------------------------------------------------------------------------
// Assembly.

/// One chunk, assembled and hashed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record {
    pub wx: i32,
    pub wy: i32,
    pub request: i32,
    /// Compressed size, bytes.
    pub size: i32,
    pub parts: i32,
    /// SHA-256 of the assembled compressed bytes.
    pub hash: [u8; 32],
}

/// Parts the assembler did not use, by reason.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Errors {
    /// A part for a request this player did not make, or no longer waits for.
    pub unknown_request: u64,
    /// A part whose header does not describe one slice of its chunk exactly.
    pub bad_part: u64,
    /// A part that disagrees with an earlier part of the same chunk (size, part count, or
    /// different bytes for a part already received): the chunk is dropped.
    pub disagrees: u64,
    /// A chunk larger than [`MAX_CHUNK_BYTES`].
    pub too_big: u64,
    /// A chunk refused because [`MAX_HELD_BYTES`] or [`MAX_PENDING`] would be passed.
    pub over_limit: u64,
    /// The same part twice, with the same bytes (ignored).
    pub duplicates: u64,
}

impl Errors {
    /// Everything except duplicates, which do no harm.
    pub fn total(&self) -> u64 {
        self.unknown_request + self.bad_part + self.disagrees + self.too_big + self.over_limit
    }
}

struct Pending {
    request: i32,
    wx: i32,
    wy: i32,
    size: i32,
    parts: i32,
    got: Vec<u64>,
    got_n: i32,
    data: Vec<u8>,
}

/// Assembles the chunks of one player.
#[derive(Default)]
pub struct Assembler {
    pending: Vec<Pending>,
    /// Requests whose remaining parts are ignored (refused or dropped chunks).
    refused: Vec<i32>,
    held: usize,
    pub errors: Errors,
    pub completed: u64,
}

impl Assembler {
    pub fn new() -> Self {
        Self::default()
    }

    fn refuse(&mut self, request: i32) {
        if self.refused.len() >= MAX_PENDING {
            self.refused.remove(0);
        }
        self.refused.push(request);
    }

    fn drop_pending(&mut self, i: usize) {
        let q = self.pending.swap_remove(i);
        self.held -= q.data.len();
    }

    /// One SentChunk part. `pos` is the chunk the request asked for (None: a request this
    /// player did not make or no longer waits for); `data` is the part's bytes, the packet body
    /// after its 24-byte header. Returns the record when this part completes its chunk.
    pub fn on_part(&mut self, pos: Option<(i32, i32)>, p: &ChunkPart, data: &[u8]) -> Option<Record> {
        let Some((wx, wy)) = pos else {
            self.errors.unknown_request += 1;
            return None;
        };
        if self.refused.contains(&p.request) {
            return None;
        }
        let exact = p.size > 0
            && p.parts == (p.size + SLICE_BYTES - 1) / SLICE_BYTES
            && p.offset == p.index * SLICE_BYTES
            && p.len == (p.size - p.offset).min(SLICE_BYTES)
            && data.len() == p.len as usize;
        if !exact {
            self.errors.bad_part += 1;
            return None;
        }
        let i = match self.pending.iter().position(|q| q.request == p.request) {
            Some(i) => {
                let q = &self.pending[i];
                if (q.wx, q.wy, q.size, q.parts) != (wx, wy, p.size, p.parts) {
                    self.errors.disagrees += 1;
                    self.drop_pending(i);
                    self.refuse(p.request);
                    return None;
                }
                i
            }
            None => {
                if p.size > MAX_CHUNK_BYTES {
                    self.errors.too_big += 1;
                    self.refuse(p.request);
                    return None;
                }
                if self.pending.len() >= MAX_PENDING || self.held + p.size as usize > MAX_HELD_BYTES {
                    self.errors.over_limit += 1;
                    self.refuse(p.request);
                    return None;
                }
                self.held += p.size as usize;
                self.pending.push(Pending {
                    request: p.request,
                    wx,
                    wy,
                    size: p.size,
                    parts: p.parts,
                    got: vec![0u64; (p.parts as usize).div_ceil(64)],
                    got_n: 0,
                    data: vec![0u8; p.size as usize],
                });
                self.pending.len() - 1
            }
        };
        let q = &mut self.pending[i];
        let (w, b) = ((p.index / 64) as usize, p.index % 64);
        let at = p.offset as usize..p.offset as usize + data.len();
        if q.got[w] & (1 << b) != 0 {
            if q.data[at.clone()] == *data {
                self.errors.duplicates += 1;
            } else {
                self.errors.disagrees += 1;
                self.drop_pending(i);
                self.refuse(p.request);
            }
            return None;
        }
        q.data[at].copy_from_slice(data);
        q.got[w] |= 1 << b;
        q.got_n += 1;
        if q.got_n < q.parts {
            return None;
        }
        let q = self.pending.swap_remove(i);
        self.held -= q.data.len();
        self.completed += 1;
        Some(Record { wx: q.wx, wy: q.wy, request: q.request, size: q.size, parts: q.parts, hash: sha256(&q.data) })
    }

    /// Keeps only the assemblies (and refusals) whose request is still outstanding; the rest
    /// were cancelled and their buffers are freed.
    pub fn retain(&mut self, keep: impl Fn(i32) -> bool) {
        let mut freed = 0;
        self.pending.retain(|q| {
            let k = keep(q.request);
            if !k {
                freed += q.data.len();
            }
            k
        });
        self.held -= freed;
        self.refused.retain(|&r| keep(r));
    }

    pub fn held_bytes(&self) -> usize {
        self.held
    }

    pub fn pending(&self) -> usize {
        self.pending.len()
    }

    pub fn heap_bytes(&self) -> usize {
        self.held
            + self.pending.iter().map(|q| q.got.capacity() * 8).sum::<usize>()
            + self.pending.capacity() * std::mem::size_of::<Pending>()
            + self.refused.capacity() * 4
    }
}

// ---------------------------------------------------------------------------------------------
// Witness files: one line per assembled chunk.
//
//   WITNESS <clock> <ms> <client> <round> <wx> <wy> <request> <size> <parts> <sha256>
//
// clock: wall-clock UTC time of day HH:MM:SS.mmm ("capture" for a capture); ms: since the
// player started (capture time for a capture); round: how many times this witness had asked
// for its area again (for a capture: how many times this chunk had already been seen).

/// One line of a witness file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Seen {
    pub clock: String,
    pub ms: u64,
    pub client: u32,
    pub round: u32,
    pub rec: Record,
}

pub fn line(clock: &str, ms: u64, client: u32, round: u32, r: &Record) -> String {
    format!(
        "WITNESS {clock} {ms} {client} {round} {} {} {} {} {} {}\n",
        r.wx,
        r.wy,
        r.request,
        r.size,
        r.parts,
        hex(&r.hash)
    )
}

/// Parses the `WITNESS` lines of a witness file; other lines are skipped.
pub fn parse_lines(text: &str) -> Vec<Seen> {
    let mut v = Vec::new();
    for l in text.lines() {
        let f: Vec<&str> = l.split_whitespace().collect();
        if f.len() != 11 || f[0] != "WITNESS" {
            continue;
        }
        let n = |i: usize| f[i].parse::<i64>().ok();
        let (Some(ms), Some(client), Some(round), Some(wx), Some(wy), Some(req), Some(size), Some(parts)) =
            (n(2), n(3), n(4), n(5), n(6), n(7), n(8), n(9))
        else {
            continue;
        };
        let Some(h) = crate::wire::unhex(f[10]).filter(|h| h.len() == 32) else { continue };
        let mut hash = [0u8; 32];
        hash.copy_from_slice(&h);
        v.push(Seen {
            clock: f[1].to_string(),
            ms: ms as u64,
            client: client as u32,
            round: round as u32,
            rec: Record { wx: wx as i32, wy: wy as i32, request: req as i32, size: size as i32, parts: parts as i32, hash },
        });
    }
    v
}

/// What a set of witness lines says, chunk by chunk.
#[derive(Debug, Default)]
pub struct Comparison {
    /// Distinct chunks seen.
    pub chunks: usize,
    /// Chunks seen more than once (by any witness, in any round).
    pub repeated: usize,
    /// Of those, the ones whose every sighting has the same hash.
    pub stable: usize,
    /// Consecutive sightings of one chunk (in time order) with the same hash / a different one.
    pub pairs_same: usize,
    pub pairs_changed: usize,
    /// Each chunk that changed, with its pattern in time order: "A A B" = two sightings of one
    /// hash, then a different one.
    pub changed: Vec<((i32, i32), String)>,
}

pub fn compare(seen: &[Seen]) -> Comparison {
    let mut by: BTreeMap<(i32, i32), Vec<&Seen>> = BTreeMap::new();
    for s in seen {
        by.entry((s.rec.wx, s.rec.wy)).or_default().push(s);
    }
    let mut c = Comparison { chunks: by.len(), ..Comparison::default() };
    for (pos, mut v) in by {
        if v.len() < 2 {
            continue;
        }
        v.sort_by(|a, b| (&a.clock, a.ms, a.client).cmp(&(&b.clock, b.ms, b.client)));
        c.repeated += 1;
        let mut labels: Vec<[u8; 32]> = Vec::new();
        let mut pattern = Vec::new();
        for s in &v {
            let k = match labels.iter().position(|h| *h == s.rec.hash) {
                Some(k) => k,
                None => {
                    labels.push(s.rec.hash);
                    labels.len() - 1
                }
            };
            pattern.push(if k < 26 { ((b'A' + k as u8) as char).to_string() } else { format!("#{k}") });
        }
        for w in v.windows(2) {
            if w[0].rec.hash == w[1].rec.hash {
                c.pairs_same += 1;
            } else {
                c.pairs_changed += 1;
            }
        }
        if labels.len() == 1 {
            c.stable += 1;
        } else {
            c.changed.push((pos, pattern.join(" ")));
        }
    }
    c
}

/// Request numbers to chunks, from one RequestZipList (41) body: i32 count, then per request
/// i32 number, i32 wx, i32 wy, i64 crc.
pub fn request_zip_list(b: &[u8], mut f: impl FnMut(i32, i32, i32)) -> crate::wire::WResult<()> {
    let mut r = Reader::new(b);
    let n = r.i32be()?;
    if !(0..=4096).contains(&n) {
        return Err(crate::wire::WireError::Invalid("RequestZipList count"));
    }
    for _ in 0..n {
        let (q, x, y) = (r.i32be()?, r.i32be()?, r.i32be()?);
        r.i64be()?;
        f(q, x, y);
    }
    Ok(())
}

/// Witness lines for one client of a capture, from its own requests and the server's parts:
/// the chunks exactly as that client received them, whatever client it was (the game's load
/// tester, the game itself, or this crate). `round` is how many times the chunk had been seen.
pub fn from_messages(msgs: &[Message], client: usize) -> (Vec<Seen>, Errors) {
    let mut asm = Assembler::new();
    let mut reqs: HashMap<i32, (i32, i32)> = HashMap::new();
    let mut times: HashMap<(i32, i32), u32> = HashMap::new();
    let mut out = Vec::new();
    for m in msgs.iter().filter(|m| m.client == client && !m.offline) {
        let Some((t, body)) = pz::split(&m.bytes) else { continue };
        if m.c2s && t == id::REQUEST_ZIP_LIST {
            let _ = request_zip_list(body, |q, x, y| {
                reqs.insert(q, (x, y));
            });
        } else if !m.c2s && t == id::SENT_CHUNK {
            let Ok(p) = crate::pz::recv::sent_chunk(body) else {
                asm.errors.bad_part += 1;
                continue;
            };
            if let Some(rec) = asm.on_part(reqs.get(&p.request).copied(), &p, body.get(24..).unwrap_or(&[])) {
                let n = times.entry((rec.wx, rec.wy)).or_default();
                out.push(Seen { clock: "capture".into(), ms: m.ms, client: client as u32, round: *n, rec });
                *n += 1;
            }
        }
    }
    (out, asm.errors)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn h(s: &str) -> String {
        hex(&sha256(s.as_bytes()))
    }

    #[test]
    fn sha256_matches_the_fips_180_examples() {
        assert_eq!(h(""), "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855");
        assert_eq!(h("abc"), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
        assert_eq!(
            h("abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
        let mut s = Sha256::new();
        let a = [b'a'; 1000];
        for _ in 0..1000 {
            s.update(&a);
        }
        assert_eq!(hex(&s.finish()), "cdc76e5c9914fb9281a1c7e284d73e67f1809a48a497200e046d39ccc7112cd0");
    }

    #[test]
    fn sha256_is_the_same_whatever_the_update_sizes() {
        let d: Vec<u8> = (0..3000u32).map(|i| (i * 7 + i / 13) as u8).collect();
        let whole = sha256(&d);
        for step in [1, 3, 55, 56, 63, 64, 65, 999] {
            let mut s = Sha256::new();
            for c in d.chunks(step) {
                s.update(c);
            }
            assert_eq!(s.finish(), whole, "step {step}");
        }
    }

    /// The parts of a chunk of `size` bytes, as the server slices it.
    fn slices(request: i32, data: &[u8]) -> Vec<(ChunkPart, Vec<u8>)> {
        let size = data.len() as i32;
        let parts = (size + SLICE_BYTES - 1) / SLICE_BYTES;
        (0..parts)
            .map(|i| {
                let off = i * SLICE_BYTES;
                let len = (size - off).min(SLICE_BYTES);
                (ChunkPart { request, parts, index: i, size, offset: off, len }, data[off as usize..(off + len) as usize].to_vec())
            })
            .collect()
    }

    fn chunk(seed: u32, size: usize) -> Vec<u8> {
        (0..size as u32).map(|i| (i.wrapping_mul(2654435761) >> 13) as u8 ^ seed as u8).collect()
    }

    #[test]
    fn parts_in_any_order_give_the_hash_of_the_whole_chunk() {
        let data = chunk(1, 4321);
        let mut a = Assembler::new();
        let mut ps = slices(7, &data);
        ps.reverse();
        let mut got = None;
        for (p, d) in &ps {
            assert!(got.is_none(), "completes only on the last part");
            got = a.on_part(Some((10, 20)), p, d);
        }
        let r = got.expect("complete");
        assert_eq!((r.wx, r.wy, r.request, r.size, r.parts), (10, 20, 7, 4321, 5));
        assert_eq!(r.hash, sha256(&data));
        assert_eq!(a.held_bytes(), 0, "the buffer is freed");
        assert_eq!(a.errors, Errors::default());
    }

    #[test]
    fn control_one_changed_byte_changes_the_hash() {
        let data = chunk(2, 2500);
        let mut bad = data.clone();
        bad[1700] ^= 1;
        let run = |d: &[u8]| {
            let mut a = Assembler::new();
            slices(1, d).iter().filter_map(|(p, x)| a.on_part(Some((0, 0)), p, x)).next().unwrap().hash
        };
        assert_ne!(run(&data), run(&bad));
    }

    #[test]
    fn a_missing_part_completes_nothing_and_a_cancel_frees_the_buffer() {
        let data = chunk(3, 3000);
        let mut a = Assembler::new();
        for (p, d) in slices(4, &data).iter().filter(|(p, _)| p.index != 1) {
            assert!(a.on_part(Some((1, 1)), p, d).is_none());
        }
        assert_eq!((a.pending(), a.held_bytes()), (1, 3000));
        a.retain(|r| r != 4);
        assert_eq!((a.pending(), a.held_bytes()), (0, 0));
    }

    #[test]
    fn malformed_parts_are_counted_not_used() {
        let data = chunk(4, 2100);
        let ps = slices(9, &data);
        let mut a = Assembler::new();
        let (p, d) = &ps[1];
        let mut wrong_offset = *p;
        wrong_offset.offset += 1;
        assert!(a.on_part(Some((0, 0)), &wrong_offset, d).is_none());
        let mut wrong_parts = *p;
        wrong_parts.parts = 4;
        assert!(a.on_part(Some((0, 0)), &wrong_parts, d).is_none());
        assert!(a.on_part(Some((0, 0)), p, &d[..d.len() - 1]).is_none(), "data shorter than the header says");
        assert_eq!(a.errors.bad_part, 3);
        assert!(a.on_part(None, p, d).is_none());
        assert_eq!(a.errors.unknown_request, 1);
        assert_eq!(a.pending(), 0, "nothing was allocated for them");
        // The real parts still assemble.
        let r = ps.iter().filter_map(|(p, d)| a.on_part(Some((0, 0)), p, d)).next().unwrap();
        assert_eq!(r.hash, sha256(&data));
    }

    #[test]
    fn a_duplicate_is_ignored_and_a_conflicting_part_drops_the_chunk() {
        let data = chunk(5, 2100);
        let ps = slices(2, &data);
        let mut a = Assembler::new();
        assert!(a.on_part(Some((0, 0)), &ps[0].0, &ps[0].1).is_none());
        assert!(a.on_part(Some((0, 0)), &ps[0].0, &ps[0].1).is_none());
        assert_eq!(a.errors.duplicates, 1);
        let mut other = ps[1].1.clone();
        other[0] ^= 0xff;
        assert!(a.on_part(Some((0, 0)), &ps[1].0, &ps[1].1).is_none());
        assert!(a.on_part(Some((0, 0)), &ps[1].0, &other).is_none());
        assert_eq!(a.errors.disagrees, 1);
        assert_eq!((a.pending(), a.held_bytes()), (0, 0), "dropped and freed");
        assert!(a.on_part(Some((0, 0)), &ps[2].0, &ps[2].1).is_none(), "the rest of a dropped chunk is ignored");
        assert_eq!(a.completed, 0);
    }

    #[test]
    fn a_part_whose_header_disagrees_with_the_first_drops_the_chunk() {
        let ps = slices(6, &chunk(6, 2100));
        let mut a = Assembler::new();
        assert!(a.on_part(Some((0, 0)), &ps[0].0, &ps[0].1).is_none());
        // A well-formed part of a 1500-byte chunk under the same request number.
        let other = slices(6, &chunk(7, 1500));
        assert!(a.on_part(Some((0, 0)), &other[1].0, &other[1].1).is_none());
        assert_eq!(a.errors.disagrees, 1);
        assert_eq!((a.pending(), a.held_bytes()), (0, 0));
        // The same parts claimed for another chunk position are refused too.
        let mut b = Assembler::new();
        assert!(b.on_part(Some((0, 0)), &ps[0].0, &ps[0].1).is_none());
        assert!(b.on_part(Some((0, 1)), &ps[1].0, &ps[1].1).is_none());
        assert_eq!(b.errors.disagrees, 1);
        assert!(ps.iter().all(|(p, d)| b.on_part(Some((0, 0)), p, d).is_none()), "a dropped request stays refused");
    }

    #[test]
    fn the_memory_bounds_refuse_instead_of_growing() {
        let mut a = Assembler::new();
        let huge = ChunkPart { request: 1, parts: 2000, index: 0, size: 2_000_000, offset: 0, len: 1000 };
        assert!(a.on_part(Some((0, 0)), &huge, &[0; 1000]).is_none());
        assert_eq!(a.errors.too_big, 1);
        assert_eq!(a.held_bytes(), 0);
        // Fill MAX_HELD_BYTES with first parts of 1 MiB chunks, then one more is refused.
        let size = MAX_CHUNK_BYTES;
        let parts = (size + SLICE_BYTES - 1) / SLICE_BYTES;
        let n = MAX_HELD_BYTES / size as usize;
        for r in 0..=n as i32 {
            let p = ChunkPart { request: 100 + r, parts, index: 0, size, offset: 0, len: SLICE_BYTES };
            a.on_part(Some((r, 0)), &p, &[0; 1000]);
        }
        assert_eq!(a.pending(), n);
        assert_eq!(a.held_bytes(), MAX_HELD_BYTES);
        assert_eq!(a.errors.over_limit, 1);
        a.retain(|_| false);
        assert_eq!(a.held_bytes(), 0);
    }

    #[test]
    fn witness_lines_round_trip() {
        let r = Record { wx: -3, wy: 1256, request: 478, size: 461, parts: 1, hash: sha256(b"x") };
        let l = line("22:41:07.125", 77206, 3, 2, &r);
        let v = parse_lines(&format!("# comment\n{l}WITNESS too few fields\n"));
        assert_eq!(v, vec![Seen { clock: "22:41:07.125".into(), ms: 77206, client: 3, round: 2, rec: r }]);
    }

    #[test]
    fn compare_labels_each_chunk_s_hashes_in_time_order() {
        let rec = |x: i32, k: u8| Record { wx: x, wy: 0, request: 0, size: 1, parts: 1, hash: [k; 32] };
        let s = |ms: u64, x: i32, k: u8| Seen { clock: "c".into(), ms, client: 1, round: 0, rec: rec(x, k) };
        let c = compare(&[s(3, 1, 9), s(1, 1, 7), s(2, 1, 7), s(1, 2, 5), s(5, 2, 5), s(1, 3, 1)]);
        assert_eq!((c.chunks, c.repeated, c.stable, c.pairs_same, c.pairs_changed), (3, 2, 1, 2, 1));
        assert_eq!(c.changed, vec![((1, 0), "A A B".to_string())]);
    }
}
