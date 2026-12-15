//! Byte-level readers and writers.
//!
//! Two byte orders meet on this wire:
//! * RakNet's BitStream writes integers big-endian ("network order"), except `uint24_t`
//!   (datagram numbers, message numbers, ordering/sequencing indices), which it copies
//!   little-endian.
//! * Project Zomboid's packet bodies are `java.nio.ByteBuffer`s in their default order,
//!   which is big-endian.

use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WireError {
    /// The buffer ended before the field did.
    Truncated,
    /// A field held a value the format does not allow.
    Invalid(&'static str),
}

impl fmt::Display for WireError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            WireError::Truncated => f.write_str("truncated"),
            WireError::Invalid(what) => write!(f, "invalid {what}"),
        }
    }
}

impl std::error::Error for WireError {}

pub type WResult<T> = Result<T, WireError>;

/// A cursor over a received buffer. Never allocates.
#[derive(Clone)]
pub struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    pub fn new(buf: &'a [u8]) -> Self {
        Reader { buf, pos: 0 }
    }
    pub fn pos(&self) -> usize {
        self.pos
    }
    pub fn remaining(&self) -> usize {
        self.buf.len() - self.pos
    }
    pub fn is_empty(&self) -> bool {
        self.remaining() == 0
    }
    pub fn rest(&self) -> &'a [u8] {
        &self.buf[self.pos..]
    }
    pub fn take(&mut self, n: usize) -> WResult<&'a [u8]> {
        if self.remaining() < n {
            return Err(WireError::Truncated);
        }
        let s = &self.buf[self.pos..self.pos + n];
        self.pos += n;
        Ok(s)
    }
    pub fn skip(&mut self, n: usize) -> WResult<()> {
        self.take(n).map(|_| ())
    }
    fn arr<const N: usize>(&mut self) -> WResult<[u8; N]> {
        let s = self.take(N)?;
        let mut a = [0u8; N];
        a.copy_from_slice(s);
        Ok(a)
    }
    pub fn u8(&mut self) -> WResult<u8> {
        Ok(self.arr::<1>()?[0])
    }
    pub fn i8(&mut self) -> WResult<i8> {
        Ok(self.u8()? as i8)
    }
    /// A Java `ByteBuffer` boolean as Project Zomboid writes it: one byte, non-zero is true.
    pub fn bool8(&mut self) -> WResult<bool> {
        Ok(self.u8()? != 0)
    }
    pub fn u16be(&mut self) -> WResult<u16> {
        Ok(u16::from_be_bytes(self.arr()?))
    }
    pub fn i16be(&mut self) -> WResult<i16> {
        Ok(i16::from_be_bytes(self.arr()?))
    }
    /// RakNet `uint24_t`: three bytes, little-endian.
    pub fn u24le(&mut self) -> WResult<u32> {
        let a: [u8; 3] = self.arr()?;
        Ok(a[0] as u32 | (a[1] as u32) << 8 | (a[2] as u32) << 16)
    }
    pub fn u32be(&mut self) -> WResult<u32> {
        Ok(u32::from_be_bytes(self.arr()?))
    }
    pub fn i32be(&mut self) -> WResult<i32> {
        Ok(i32::from_be_bytes(self.arr()?))
    }
    pub fn u64be(&mut self) -> WResult<u64> {
        Ok(u64::from_be_bytes(self.arr()?))
    }
    pub fn i64be(&mut self) -> WResult<i64> {
        Ok(i64::from_be_bytes(self.arr()?))
    }
    pub fn f32be(&mut self) -> WResult<f32> {
        Ok(f32::from_bits(self.u32be()?))
    }
    pub fn f64be(&mut self) -> WResult<f64> {
        Ok(f64::from_bits(self.u64be()?))
    }
}

/// Appending writers on `Vec<u8>`.
pub trait Put {
    fn put_u8(&mut self, v: u8);
    fn put_bytes(&mut self, b: &[u8]);
    fn put_bool8(&mut self, v: bool) {
        self.put_u8(v as u8)
    }
    fn put_i8(&mut self, v: i8) {
        self.put_u8(v as u8)
    }
    fn put_u16be(&mut self, v: u16) {
        self.put_bytes(&v.to_be_bytes())
    }
    fn put_i16be(&mut self, v: i16) {
        self.put_bytes(&v.to_be_bytes())
    }
    /// RakNet `uint24_t`: three bytes, little-endian. Bits above 23 are dropped.
    fn put_u24le(&mut self, v: u32) {
        self.put_bytes(&[v as u8, (v >> 8) as u8, (v >> 16) as u8])
    }
    fn put_u32be(&mut self, v: u32) {
        self.put_bytes(&v.to_be_bytes())
    }
    fn put_i32be(&mut self, v: i32) {
        self.put_bytes(&v.to_be_bytes())
    }
    fn put_u64be(&mut self, v: u64) {
        self.put_bytes(&v.to_be_bytes())
    }
    fn put_i64be(&mut self, v: i64) {
        self.put_bytes(&v.to_be_bytes())
    }
    fn put_f32be(&mut self, v: f32) {
        self.put_u32be(v.to_bits())
    }
    fn put_f64be(&mut self, v: f64) {
        self.put_u64be(v.to_bits())
    }
}

impl Put for Vec<u8> {
    fn put_u8(&mut self, v: u8) {
        self.push(v)
    }
    fn put_bytes(&mut self, b: &[u8]) {
        self.extend_from_slice(b)
    }
}

/// Lower-case hex, for logs and test failure messages.
pub fn hex(b: &[u8]) -> String {
    let mut s = String::with_capacity(b.len() * 2);
    for x in b {
        s.push_str(&format!("{x:02x}"));
    }
    s
}

/// Parses lower- or upper-case hex, ignoring whitespace. For fixtures.
pub fn unhex(s: &str) -> Option<Vec<u8>> {
    let digits: Vec<u8> = s.bytes().filter(|c| !c.is_ascii_whitespace()).collect();
    if !digits.len().is_multiple_of(2) {
        return None;
    }
    let val = |c: u8| -> Option<u8> {
        match c {
            b'0'..=b'9' => Some(c - b'0'),
            b'a'..=b'f' => Some(c - b'a' + 10),
            b'A'..=b'F' => Some(c - b'A' + 10),
            _ => None,
        }
    };
    digits.chunks(2).map(|p| Some(val(p[0])? << 4 | val(p[1])?)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn u24_is_little_endian_and_ints_are_big_endian() {
        let mut v = Vec::new();
        v.put_u24le(0x0a0b0c);
        v.put_u16be(0x0102);
        v.put_u32be(0x03040506);
        v.put_u64be(0x0708090a0b0c0d0e);
        assert_eq!(hex(&v), "0c0b0a0102030405060708090a0b0c0d0e");
        let mut r = Reader::new(&v);
        assert_eq!(r.u24le().unwrap(), 0x0a0b0c);
        assert_eq!(r.u16be().unwrap(), 0x0102);
        assert_eq!(r.u32be().unwrap(), 0x03040506);
        assert_eq!(r.u64be().unwrap(), 0x0708090a0b0c0d0e);
        assert!(r.is_empty());
        assert_eq!(r.u8(), Err(WireError::Truncated));
    }

    #[test]
    fn floats_are_ieee_big_endian() {
        let mut v = Vec::new();
        v.put_f32be(1.0);
        v.put_f64be(-2.0);
        assert_eq!(hex(&v), "3f800000c000000000000000");
        let mut r = Reader::new(&v);
        assert_eq!(r.f32be().unwrap(), 1.0);
        assert_eq!(r.f64be().unwrap(), -2.0);
    }

    #[test]
    fn unhex_round_trips() {
        let b = unhex("00 ff 12\n34").unwrap();
        assert_eq!(b, vec![0x00, 0xff, 0x12, 0x34]);
        assert_eq!(hex(&b), "00ff1234");
        assert!(unhex("abc").is_none());
        assert!(unhex("zz").is_none());
    }
}
