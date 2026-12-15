//! RakNet 4 reliability layer (ReliabilityLayer.cpp's wire format), client side.
//!
//! Datagram, first byte read MSB first:
//! ```text
//! data  1 0 0 P C B 0 0 | datagram number u24le | frames...
//! ACK   1 1 H 0 0 0 0 0 | [AS f32 if H] | ranges
//! NAK   1 0 1 0 0 0 0 0 | ranges
//! ranges: count u16be, then per range: min==max u8, min u24le, [max u24le if min != max]
//! ```
//! Frame ("internal packet"):
//! ```text
//! flags: reliability<<5 | split<<4 | length in BITS u16be
//! [reliable message number u24le]              reliable, reliable ordered, reliable sequenced
//! [sequencing index u24le]                     sequenced
//! [ordering index u24le, ordering channel u8]  ordered or sequenced
//! [split count u32be, split id u16be, split index u32be]
//! payload
//! ```
//! Counters on our side never skip a value: the receiver keeps a hole for every skipped
//! reliable message number (RakNet's hasReceivedPacketQueue) and NAKs every skipped
//! datagram number, so a gap would leak server memory or cause resend storms.

use super::{seq24, Reliability, UDP_HEADER_SIZE};
use crate::wire::{Put, Reader, WResult, WireError};
use std::collections::VecDeque;

pub const FLAG_VALID: u8 = 0x80;
pub const FLAG_ACK: u8 = 0x40;
pub const FLAG_NAK: u8 = 0x20; // in a non-ACK datagram
pub const FLAG_ACK_HAS_B_AND_AS: u8 = 0x20; // in an ACK datagram
pub const FLAG_NEEDS_B_AND_AS: u8 = 0x04;

/// Data datagram header: flags + u24 datagram number (RakNet builds have
/// INCLUDE_TIMESTAMP_WITH_DATAGRAMS = 0).
pub const DATAGRAM_HEADER: usize = 4;
/// Largest frame header: flags 1 + bits 2 + msg 3 + seq 3 + ord 3 + chan 1 + split 10.
pub const MAX_FRAME_HEADER: usize = 23;
pub const CHANNELS: usize = 32;

/// Frames per datagram we track for ACK bookkeeping (we stop packing a datagram there).
const MAX_FRAMES_PER_DATAGRAM: usize = 16;
/// Reliable message numbers remembered for duplicate suppression.
const DEDUP_WINDOW: u32 = 4096;
/// Concurrent split messages being reassembled; older ones are dropped beyond this.
const MAX_SPLITS: usize = 16;
/// A split message larger than this many parts is refused (about 1.4 MB at MTU 1492; the
/// largest message in the real-server capture is far smaller).
const MAX_SPLIT_PARTS: u32 = 1024;
/// Out-of-order ordered messages held per session before the oldest hole is given up on,
/// and the bytes they may hold.
const MAX_HELD: usize = 4096;
const MAX_HELD_BYTES: usize = 4 << 20;
/// Send window: reliable messages sent and not yet acknowledged. New reliable frames wait in
/// the queue while the window is full.
pub const MAX_INFLIGHT: usize = 4096;
/// Frames waiting for a datagram. Past this the peer has stopped acknowledging for good and
/// the session fails (the connection is then closed) instead of growing.
pub const MAX_QUEUED: usize = 8192;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Split {
    pub count: u32,
    pub id: u16,
    pub index: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameHeader {
    pub reliability: Reliability,
    pub message_number: u32,
    pub sequencing_index: u32,
    pub ordering_index: u32,
    pub ordering_channel: u8,
    pub split: Option<Split>,
}

impl FrameHeader {
    pub fn plain(reliability: Reliability) -> Self {
        FrameHeader {
            reliability,
            message_number: 0,
            sequencing_index: 0,
            ordering_index: 0,
            ordering_channel: 0,
            split: None,
        }
    }
    pub fn encoded_len(&self) -> usize {
        let r = self.reliability;
        3 + if r.is_reliable() { 3 } else { 0 }
            + if r.is_sequenced() { 3 } else { 0 }
            + if r.is_ordered_or_sequenced() { 4 } else { 0 }
            + if self.split.is_some() { 10 } else { 0 }
    }
}

pub fn write_frame(out: &mut Vec<u8>, h: &FrameHeader, payload: &[u8]) {
    let r = h.reliability;
    out.put_u8((r as u8) << 5 | if h.split.is_some() { 0x10 } else { 0 });
    debug_assert!(payload.len() * 8 <= u16::MAX as usize);
    out.put_u16be((payload.len() * 8) as u16);
    if r.is_reliable() {
        out.put_u24le(h.message_number);
    }
    if r.is_sequenced() {
        out.put_u24le(h.sequencing_index);
    }
    if r.is_ordered_or_sequenced() {
        out.put_u24le(h.ordering_index);
        out.put_u8(h.ordering_channel);
    }
    if let Some(s) = h.split {
        out.put_u32be(s.count);
        out.put_u16be(s.id);
        out.put_u32be(s.index);
    }
    out.put_bytes(payload);
}

pub fn read_frame<'a>(r: &mut Reader<'a>) -> WResult<(FrameHeader, &'a [u8])> {
    let flags = r.u8()?;
    let reliability = Reliability::from_wire(flags >> 5)?;
    let has_split = flags & 0x10 != 0;
    let bits = r.u16be()? as usize;
    if bits == 0 {
        return Err(WireError::Invalid("empty frame"));
    }
    let mut h = FrameHeader::plain(reliability);
    if reliability.is_reliable() {
        h.message_number = r.u24le()?;
    }
    if reliability.is_sequenced() {
        h.sequencing_index = r.u24le()?;
    }
    if reliability.is_ordered_or_sequenced() {
        h.ordering_index = r.u24le()?;
        h.ordering_channel = r.u8()?;
        if h.ordering_channel as usize >= CHANNELS {
            return Err(WireError::Invalid("ordering channel"));
        }
    }
    if has_split {
        let count = r.u32be()?;
        let id = r.u16be()?;
        let index = r.u32be()?;
        if count == 0 || index >= count {
            return Err(WireError::Invalid("split index"));
        }
        h.split = Some(Split { count, id, index });
    }
    let payload = r.take(bits.div_ceil(8))?;
    Ok((h, payload))
}

/// Writes ranges of datagram numbers (sorted ascending, merged) as RakNet's RangeList.
/// Writes at most as many ranges as fit in `max_bytes` of output and returns how many.
pub fn write_ranges(out: &mut Vec<u8>, ranges: &[(u32, u32)], max_bytes: usize) -> usize {
    let count_at = out.len();
    out.put_u16be(0);
    let mut n = 0usize;
    for &(lo, hi) in ranges {
        let need = if lo == hi { 4 } else { 7 };
        if out.len() - count_at + need > max_bytes || n == u16::MAX as usize {
            break;
        }
        out.put_u8((lo == hi) as u8);
        out.put_u24le(lo);
        if lo != hi {
            out.put_u24le(hi);
        }
        n += 1;
    }
    out[count_at..count_at + 2].copy_from_slice(&(n as u16).to_be_bytes());
    n
}

/// Reads a RangeList, calling `f(min, max)` per range. Never allocates.
pub fn read_ranges(r: &mut Reader<'_>, mut f: impl FnMut(u32, u32)) -> WResult<()> {
    let n = r.u16be()?;
    for _ in 0..n {
        let eq = r.u8()? != 0;
        let lo = r.u24le()?;
        let hi = if eq { lo } else { r.u24le()? };
        if seq24::diff(lo, hi) < 0 {
            return Err(WireError::Invalid("range"));
        }
        f(lo, hi);
    }
    Ok(())
}

/// Sorts and merges datagram numbers into ranges (24-bit wrap is handled by sorting
/// relative to the first number).
fn to_ranges(nums: &mut Vec<u32>, out: &mut Vec<(u32, u32)>) {
    out.clear();
    if nums.is_empty() {
        return;
    }
    // The oldest number in ring order is the base; the rest sort by distance from it.
    let first = nums[0];
    let base = *nums.iter().min_by_key(|&&n| seq24::diff(first, n)).unwrap();
    nums.sort_unstable_by_key(|&n| seq24::diff(base, n));
    nums.dedup();
    let mut lo = nums[0];
    let mut hi = lo;
    for &n in &nums[1..] {
        if n == seq24::add(hi, 1) {
            hi = n;
        } else {
            out.push((lo, hi));
            lo = n;
            hi = n;
        }
    }
    out.push((lo, hi));
}

#[derive(Debug, Default, Clone, Copy)]
pub struct Stats {
    pub datagrams_in: u64,
    pub datagrams_out: u64,
    pub bytes_in: u64,
    pub bytes_out: u64,
    pub frames_in: u64,
    pub messages_delivered: u64,
    pub duplicates: u64,
    pub resends: u64,
    pub acks_in: u64,
    pub naks_in: u64,
    pub naks_out: u64,
    pub splits_completed: u64,
    pub splits_dropped: u64,
    pub held_dropped: u64,
    pub decode_errors: u64,
    /// Numbered (data) datagrams received, and sent (resends included).
    pub numbered_in: u64,
    pub numbered_out: u64,
    /// Datagram numbers the peer skipped: when a numbered datagram arrives ahead of the one
    /// expected, the numbers in between. `late_in` counts numbered datagrams that arrived
    /// behind the expected number (reordered, or a gap filled late). `gaps_in - late_in` is
    /// what never arrived: the peer gives a resend a new datagram number.
    pub gaps_in: u64,
    pub late_in: u64,
    /// Our datagram numbers the peer reported missing (the sum of its NAK ranges).
    pub nakd_by_peer: u64,
}

struct Inflight {
    /// The encoded frame, resent verbatim (same message number and ordering).
    frame: Vec<u8>,
    sent_ms: u64,
    tries: u32,
}

struct DatagramRecord {
    number: u32,
    msgs: [u32; MAX_FRAMES_PER_DATAGRAM],
    n: u8,
}

struct SplitAssembly {
    id: u16,
    header: FrameHeader,
    count: u32,
    received: u32,
    /// (index, offset into data, len), arrival order.
    parts: Vec<(u32, u32, u32)>,
    data: Vec<u8>,
    last_ms: u64,
}

struct Held {
    reliability: Reliability,
    ordering_index: u32,
    sequenced: bool,
    sequencing_index: u32,
    channel: u8,
    data: Vec<u8>,
}

/// One connection's reliability state. The caller owns the socket: `poll_transmit` hands
/// out datagrams, `on_datagram` takes them in.
pub struct Session {
    mtu: u16,
    // --- send ---
    next_datagram: u32,
    next_message: u32,
    next_split_id: u16,
    ordered_write: [u32; CHANNELS],
    sequenced_write: [u32; CHANNELS],
    queue: VecDeque<Vec<u8>>, // encoded frames waiting for a datagram
    queue_msgs: VecDeque<Option<u32>>,
    inflight_base: u32,
    inflight: VecDeque<Option<Inflight>>, // index = message number - inflight_base
    history: VecDeque<DatagramRecord>,
    pool: Vec<Vec<u8>>,
    // --- receive ---
    acks_out: Vec<u32>,
    /// 0 (the default): ACKs go out at the next transmit. Above 0: held until this long after
    /// the first datagram they acknowledge came, then sent as one run of ranges; the game's own
    /// libRakNet does that (verify/ack_native.sh: 1 ACK datagram for 400 datagrams at once, 35
    /// for 400 one ms apart, about one every 11 ms).
    ack_delay_ms: u64,
    acks_since_ms: u64,
    naks_out: Vec<u32>,
    next_expected_datagram: Option<u32>,
    dedup_base: u32,
    dedup: VecDeque<bool>, // index = message number - dedup_base; true = received
    ordered_read: [u32; CHANNELS],
    sequenced_read: [u32; CHANNELS],
    held: Vec<Held>,
    held_bytes: usize,
    splits: Vec<SplitAssembly>,
    scratch_ranges: Vec<(u32, u32)>,
    /// Set once the session can no longer keep its guarantees (send queue overflow, or an
    /// internal invariant broken). The owner closes the connection; nothing more is sent.
    failure: Option<&'static str>,
    pub last_receive_ms: u64,
    pub stats: Stats,
}

impl Session {
    pub fn new(mtu: u16, now_ms: u64) -> Self {
        Session {
            mtu,
            next_datagram: 0,
            next_message: 0,
            next_split_id: 0,
            ordered_write: [0; CHANNELS],
            sequenced_write: [0; CHANNELS],
            queue: VecDeque::new(),
            queue_msgs: VecDeque::new(),
            inflight_base: 0,
            inflight: VecDeque::new(),
            history: VecDeque::new(),
            pool: Vec::new(),
            acks_out: Vec::new(),
            ack_delay_ms: 0,
            acks_since_ms: 0,
            naks_out: Vec::new(),
            next_expected_datagram: None,
            dedup_base: 0,
            dedup: VecDeque::new(),
            ordered_read: [0; CHANNELS],
            sequenced_read: [0; CHANNELS],
            held: Vec::new(),
            held_bytes: 0,
            splits: Vec::new(),
            scratch_ranges: Vec::new(),
            failure: None,
            last_receive_ms: now_ms,
            stats: Stats::default(),
        }
    }

    pub fn mtu(&self) -> u16 {
        self.mtu
    }

    /// Hold ACKs this long after the first datagram they acknowledge (0: send at once). See the
    /// field.
    pub fn set_ack_delay_ms(&mut self, ms: u64) {
        self.ack_delay_ms = ms;
    }

    /// When the ACKs held now fall due (None: none held).
    pub fn acks_due_ms(&self) -> Option<u64> {
        (!self.acks_out.is_empty()).then_some(self.acks_since_ms + self.ack_delay_ms)
    }

    /// Largest UDP payload we send.
    pub fn max_datagram(&self) -> usize {
        (self.mtu - UDP_HEADER_SIZE) as usize
    }

    /// Reliable messages sent and not yet acknowledged.
    pub fn unacked(&self) -> usize {
        self.inflight.iter().filter(|s| s.is_some()).count()
    }

    pub fn is_idle(&self) -> bool {
        self.queue.is_empty() && self.unacked() == 0 && self.acks_out.is_empty()
    }

    /// Why the session failed, if it did. The owner must close the connection.
    pub fn failure(&self) -> Option<&'static str> {
        self.failure
    }

    fn fail(&mut self, why: &'static str) {
        if self.failure.is_none() {
            self.failure = Some(why);
        }
    }

    /// Frames waiting for a datagram (new frames held back by a full window included).
    pub fn queued(&self) -> usize {
        self.queue.len()
    }

    fn buf(&mut self) -> Vec<u8> {
        let mut b = self.pool.pop().unwrap_or_default();
        b.clear();
        b
    }

    fn recycle(&mut self, b: Vec<u8>) {
        if self.pool.len() < 64 && b.capacity() <= 4096 {
            self.pool.push(b);
        }
    }

    /// Queues one message. Splits it if it does not fit a datagram.
    pub fn send(&mut self, reliability: Reliability, channel: u8, payload: &[u8]) {
        assert!((channel as usize) < CHANNELS);
        assert!(!payload.is_empty());
        let ch = channel as usize;
        let mut h = FrameHeader::plain(reliability);
        if reliability.is_sequenced() {
            h.ordering_index = self.ordered_write[ch];
            h.sequencing_index = self.sequenced_write[ch];
            self.sequenced_write[ch] = seq24::add(self.sequenced_write[ch], 1);
            h.ordering_channel = channel;
        } else if reliability == Reliability::ReliableOrdered {
            h.ordering_index = self.ordered_write[ch];
            self.ordered_write[ch] = seq24::add(self.ordered_write[ch], 1);
            self.sequenced_write[ch] = 0;
            h.ordering_channel = channel;
        }
        let room = self.max_datagram() - DATAGRAM_HEADER;
        if h.encoded_len() + payload.len() <= room {
            self.enqueue_frame(h, payload);
            return;
        }
        // RakNet sends split parts reliably even when the message was unreliable.
        if !h.reliability.is_reliable() {
            h.reliability = match h.reliability {
                Reliability::UnreliableSequenced => Reliability::ReliableSequenced,
                _ => Reliability::Reliable,
            };
        }
        let piece = room - MAX_FRAME_HEADER;
        let count = payload.len().div_ceil(piece) as u32;
        let id = self.next_split_id;
        self.next_split_id = self.next_split_id.wrapping_add(1);
        for (i, chunk) in payload.chunks(piece).enumerate() {
            let mut ph = h;
            ph.split = Some(Split { count, id, index: i as u32 });
            self.enqueue_frame(ph, chunk);
        }
    }

    fn enqueue_frame(&mut self, mut h: FrameHeader, payload: &[u8]) {
        if self.failure.is_some() {
            return;
        }
        if self.queue.len() >= MAX_QUEUED {
            self.fail("send queue overflow: the peer stopped acknowledging");
            return;
        }
        let msg = if h.reliability.is_reliable() {
            h.message_number = self.next_message;
            self.next_message = seq24::add(self.next_message, 1);
            Some(h.message_number)
        } else {
            None
        };
        let mut b = self.buf();
        write_frame(&mut b, &h, payload);
        self.queue.push_back(b);
        self.queue_msgs.push_back(msg);
    }

    /// Takes one datagram from the wire (already known to have the valid bit set).
    /// Delivered messages are passed to `deliver`.
    pub fn on_datagram(&mut self, now_ms: u64, d: &[u8], deliver: &mut dyn FnMut(&[u8])) {
        self.on_datagram_with(now_ms, d, &mut |_, _, m| deliver(m));
    }

    /// The same, with each message's reliability and ordering channel (0 for unordered ones),
    /// for a relay that sends every message on with its own class (knox-frontdoor).
    pub fn on_datagram_with(&mut self, now_ms: u64, d: &[u8], deliver: &mut dyn FnMut(Reliability, u8, &[u8])) {
        self.stats.datagrams_in += 1;
        self.stats.bytes_in += d.len() as u64;
        self.last_receive_ms = now_ms;
        if let Err(_e) = self.on_datagram_inner(now_ms, d, deliver) {
            self.stats.decode_errors += 1;
        }
    }

    fn on_datagram_inner(
        &mut self,
        now_ms: u64,
        d: &[u8],
        deliver: &mut dyn FnMut(Reliability, u8, &[u8]),
    ) -> WResult<()> {
        let mut r = Reader::new(d);
        let flags = r.u8()?;
        if flags & FLAG_VALID == 0 {
            return Err(WireError::Invalid("not a datagram"));
        }
        if flags & FLAG_ACK != 0 {
            self.stats.acks_in += 1;
            if flags & FLAG_ACK_HAS_B_AND_AS != 0 {
                r.skip(4)?;
            }
            let mut acked = std::mem::take(&mut self.scratch_ranges);
            acked.clear();
            read_ranges(&mut r, |lo, hi| acked.push((lo, hi)))?;
            for &(lo, hi) in &acked {
                self.on_ack_range(lo, hi);
            }
            self.scratch_ranges = acked;
            return Ok(());
        }
        if flags & FLAG_NAK != 0 {
            self.stats.naks_in += 1;
            let mut naked = std::mem::take(&mut self.scratch_ranges);
            naked.clear();
            read_ranges(&mut r, |lo, hi| naked.push((lo, hi)))?;
            for &(lo, hi) in &naked {
                self.on_nak_range(lo, hi);
            }
            self.scratch_ranges = naked;
            return Ok(());
        }
        let number = r.u24le()?;
        if self.acks_out.is_empty() {
            self.acks_since_ms = now_ms;
        }
        self.acks_out.push(number);
        self.stats.numbered_in += 1;
        match self.next_expected_datagram {
            None => self.next_expected_datagram = Some(seq24::add(number, 1)),
            Some(next) => {
                let gap = seq24::diff(next, number);
                if gap > 0 {
                    self.stats.gaps_in += gap as u64;
                    for i in 0..gap.min(1000) as u32 {
                        self.naks_out.push(seq24::add(next, i));
                    }
                }
                if gap >= 0 {
                    self.next_expected_datagram = Some(seq24::add(number, 1));
                } else {
                    self.stats.late_in += 1;
                }
            }
        }
        while !r.is_empty() {
            let (h, payload) = read_frame(&mut r)?;
            self.stats.frames_in += 1;
            self.on_frame(now_ms, h, payload, deliver);
        }
        Ok(())
    }

    fn on_ack_range(&mut self, lo: u32, hi: u32) {
        let Some((first, n)) = self.history_span(lo, hi) else { return };
        for i in first..first + n {
            let rec = &mut self.history[i];
            let k = rec.n as usize;
            rec.n = 0;
            let msgs = rec.msgs;
            for &m in &msgs[..k] {
                self.mark_acked(m);
            }
        }
        self.trim_inflight();
        self.prune_history();
    }

    fn on_nak_range(&mut self, lo: u32, hi: u32) {
        let span = seq24::diff(lo, hi);
        if (0..=4096).contains(&span) {
            self.stats.nakd_by_peer += span as u64 + 1;
        }
        let Some((first, n)) = self.history_span(lo, hi) else { return };
        for i in first..first + n {
            let rec = &self.history[i];
            for &m in &rec.msgs[..rec.n as usize] {
                let j = seq24::diff(self.inflight_base, m);
                if j >= 0
                    && let Some(Some(f)) = self.inflight.get_mut(j as usize) {
                        f.sent_ms = 0; // resend on the next transmit
                    }
            }
        }
    }

    fn mark_acked(&mut self, m: u32) {
        let j = seq24::diff(self.inflight_base, m);
        if j < 0 {
            return;
        }
        if let Some(slot) = self.inflight.get_mut(j as usize)
            && let Some(f) = slot.take() {
                self.recycle(f.frame);
            }
    }

    fn trim_inflight(&mut self) {
        while self.inflight.front().is_some_and(|s| s.is_none()) {
            self.inflight.pop_front();
            self.inflight_base = seq24::add(self.inflight_base, 1);
        }
    }

    /// Returns true the first time a reliable message number is seen.
    fn first_sighting(&mut self, m: u32) -> bool {
        let hole = seq24::diff(self.dedup_base, m);
        if hole < 0 {
            return false;
        }
        let mut hole = hole as u32;
        if hole >= DEDUP_WINDOW {
            // Far ahead: forget the oldest numbers (they count as received).
            let shift = hole - DEDUP_WINDOW + 1;
            if shift as usize >= self.dedup.len() {
                self.dedup.clear();
            } else {
                self.dedup.drain(..shift as usize);
            }
            self.dedup_base = seq24::add(self.dedup_base, shift);
            hole = DEDUP_WINDOW - 1;
        }
        while self.dedup.len() as u32 <= hole {
            self.dedup.push_back(false);
        }
        let seen = &mut self.dedup[hole as usize];
        if *seen {
            return false;
        }
        *seen = true;
        while self.dedup.front() == Some(&true) {
            self.dedup.pop_front();
            self.dedup_base = seq24::add(self.dedup_base, 1);
        }
        true
    }

    fn on_frame(
        &mut self,
        now_ms: u64,
        h: FrameHeader,
        payload: &[u8],
        deliver: &mut dyn FnMut(Reliability, u8, &[u8]),
    ) {
        if h.reliability.is_reliable() && !self.first_sighting(h.message_number) {
            self.stats.duplicates += 1;
            return;
        }
        if let Some(s) = h.split {
            if let Some(whole) = self.on_split(now_ms, h, s, payload) {
                let mut hh = h;
                hh.split = None;
                self.route(hh, &whole, deliver);
                self.recycle(whole);
            }
            return;
        }
        self.route(h, payload, deliver);
    }

    fn on_split(
        &mut self,
        now_ms: u64,
        h: FrameHeader,
        s: Split,
        payload: &[u8],
    ) -> Option<Vec<u8>> {
        if s.count > MAX_SPLIT_PARTS {
            self.stats.splits_dropped += 1;
            return None;
        }
        let pos = match self.splits.iter().position(|a| a.id == s.id) {
            Some(p) => p,
            None => {
                if self.splits.len() >= MAX_SPLITS {
                    let oldest = (0..self.splits.len())
                        .min_by_key(|&i| self.splits[i].last_ms)
                        .unwrap();
                    self.splits.swap_remove(oldest);
                    self.stats.splits_dropped += 1;
                }
                self.splits.push(SplitAssembly {
                    id: s.id,
                    header: h,
                    count: s.count,
                    received: 0,
                    parts: Vec::new(),
                    data: Vec::new(),
                    last_ms: now_ms,
                });
                self.splits.len() - 1
            }
        };
        let a = &mut self.splits[pos];
        if a.count != s.count || a.parts.iter().any(|p| p.0 == s.index) {
            return None;
        }
        a.parts.push((s.index, a.data.len() as u32, payload.len() as u32));
        a.data.extend_from_slice(payload);
        a.received += 1;
        a.last_ms = now_ms;
        if a.received < a.count {
            return None;
        }
        let mut a = self.splits.swap_remove(pos);
        a.parts.sort_unstable_by_key(|p| p.0);
        let mut whole = Vec::with_capacity(a.data.len());
        for &(_, off, len) in &a.parts {
            whole.extend_from_slice(&a.data[off as usize..(off + len) as usize]);
        }
        let _ = a.header;
        self.stats.splits_completed += 1;
        Some(whole)
    }

    fn route(&mut self, h: FrameHeader, payload: &[u8], deliver: &mut dyn FnMut(Reliability, u8, &[u8])) {
        let ch = h.ordering_channel as usize;
        match h.reliability {
            Reliability::Unreliable | Reliability::Reliable => {
                self.stats.messages_delivered += 1;
                deliver(h.reliability, 0, payload);
            }
            Reliability::ReliableOrdered
            | Reliability::UnreliableSequenced
            | Reliability::ReliableSequenced => {
                let sequenced = h.reliability.is_sequenced();
                let ahead = seq24::diff(self.ordered_read[ch], h.ordering_index);
                if ahead < 0 {
                    return; // older than what we have delivered
                }
                if ahead > 0 {
                    if self.held.len() >= MAX_HELD || self.held_bytes + payload.len() > MAX_HELD_BYTES {
                        self.stats.held_dropped += 1;
                        return;
                    }
                    self.held_bytes += payload.len();
                    self.held.push(Held {
                        reliability: h.reliability,
                        ordering_index: h.ordering_index,
                        sequenced,
                        sequencing_index: h.sequencing_index,
                        channel: h.ordering_channel,
                        data: payload.to_vec(),
                    });
                    return;
                }
                if sequenced {
                    if seq24::diff(self.sequenced_read[ch], h.sequencing_index) >= 0 {
                        self.sequenced_read[ch] = seq24::add(h.sequencing_index, 1);
                        self.stats.messages_delivered += 1;
                        deliver(h.reliability, h.ordering_channel, payload);
                    }
                    return;
                }
                self.stats.messages_delivered += 1;
                deliver(h.reliability, h.ordering_channel, payload);
                self.ordered_read[ch] = seq24::add(self.ordered_read[ch], 1);
                self.sequenced_read[ch] = 0;
                self.drain_held(ch as u8, deliver);
            }
        }
    }

    fn drain_held(&mut self, ch: u8, deliver: &mut dyn FnMut(Reliability, u8, &[u8])) {
        loop {
            let want = self.ordered_read[ch as usize];
            // Sequenced messages at this ordering index come before the ordered one.
            let pick = self
                .held
                .iter()
                .enumerate()
                .filter(|(_, m)| m.channel == ch && m.ordering_index == want)
                .min_by_key(|(_, m)| (!m.sequenced, m.sequencing_index))
                .map(|(i, _)| i);
            let Some(i) = pick else { return };
            let m = self.held.swap_remove(i);
            self.held_bytes -= m.data.len();
            if m.sequenced {
                if seq24::diff(self.sequenced_read[ch as usize], m.sequencing_index) >= 0 {
                    self.sequenced_read[ch as usize] = seq24::add(m.sequencing_index, 1);
                    self.stats.messages_delivered += 1;
                    deliver(m.reliability, m.channel, &m.data);
                }
            } else {
                self.stats.messages_delivered += 1;
                deliver(m.reliability, m.channel, &m.data);
                self.ordered_read[ch as usize] = seq24::add(want, 1);
                self.sequenced_read[ch as usize] = 0;
            }
        }
    }

    /// Writes every datagram that is due into `send`: ACKs, NAKs, resends, new frames.
    pub fn poll_transmit(&mut self, now_ms: u64, send: &mut dyn FnMut(&[u8])) {
        if self.failure.is_some() {
            return;
        }
        let max = self.max_datagram();
        let mut dg = self.buf();
        // ACKs and NAKs.
        for nak in [false, true] {
            if !nak && self.ack_delay_ms > 0 && now_ms < self.acks_since_ms + self.ack_delay_ms {
                continue; // not due: more datagrams may join this ACK
            }
            let mut nums = if nak {
                std::mem::take(&mut self.naks_out)
            } else {
                std::mem::take(&mut self.acks_out)
            };
            if nums.is_empty() {
                if nak { self.naks_out = nums } else { self.acks_out = nums }
                continue;
            }
            let mut ranges = std::mem::take(&mut self.scratch_ranges);
            to_ranges(&mut nums, &mut ranges);
            let mut start = 0;
            while start < ranges.len() {
                dg.clear();
                dg.put_u8(FLAG_VALID | if nak { FLAG_NAK } else { FLAG_ACK });
                let n = write_ranges(&mut dg, &ranges[start..], max - 1);
                start += n.max(1);
                self.stats.datagrams_out += 1;
                self.stats.bytes_out += dg.len() as u64;
                if nak {
                    self.stats.naks_out += 1;
                }
                send(&dg);
            }
            self.scratch_ranges = ranges;
            nums.clear();
            if nak { self.naks_out = nums } else { self.acks_out = nums }
        }
        // Resends that are due go first, then new frames, packed into datagrams.
        let mut pending: Vec<(u32, bool)> = Vec::new(); // (message number, is resend)
        for (j, slot) in self.inflight.iter().enumerate() {
            if let Some(f) = slot {
                let rto = 250u64 << (f.tries.saturating_sub(1).min(4));
                if now_ms.saturating_sub(f.sent_ms) >= rto {
                    pending.push((seq24::add(self.inflight_base, j as u32), true));
                }
            }
        }
        let mut rec = DatagramRecord { number: 0, msgs: [0; MAX_FRAMES_PER_DATAGRAM], n: 0 };
        dg.clear();
        let mut frames_in_dg = 0usize;
        let mut flush = |this: &mut Session, dg: &mut Vec<u8>, rec: &mut DatagramRecord| {
            let number = this.next_datagram;
            this.next_datagram = seq24::add(number, 1);
            dg[0] = FLAG_VALID | FLAG_NEEDS_B_AND_AS; // 0x84, as the native client sends
            dg[1..4].copy_from_slice(&[number as u8, (number >> 8) as u8, (number >> 16) as u8]);
            rec.number = number;
            this.history.push_back(DatagramRecord { number, msgs: rec.msgs, n: rec.n });
            if this.history.len() > 2048 {
                this.history.pop_front();
            }
            this.stats.datagrams_out += 1;
            this.stats.numbered_out += 1;
            this.stats.bytes_out += dg.len() as u64;
            send(dg);
            dg.clear();
            rec.n = 0;
        };
        // Resends.
        for &(m, _) in &pending {
            let j = seq24::diff(self.inflight_base, m) as usize;
            let len = self.inflight[j].as_ref().map(|f| f.frame.len()).unwrap_or(0);
            if len == 0 {
                continue;
            }
            if !dg.is_empty() && (dg.len() + len > max || frames_in_dg == MAX_FRAMES_PER_DATAGRAM) {
                flush(self, &mut dg, &mut rec);
                frames_in_dg = 0;
            }
            if dg.is_empty() {
                dg.extend_from_slice(&[0, 0, 0, 0]);
            }
            let f = self.inflight[j].as_mut().unwrap();
            dg.extend_from_slice(&f.frame);
            f.sent_ms = now_ms;
            f.tries += 1;
            rec.msgs[rec.n as usize] = m;
            rec.n += 1;
            frames_in_dg += 1;
            self.stats.resends += 1;
        }
        // New frames, while the send window has room for reliable ones.
        while let Some(&msg) = self.queue_msgs.front() {
            if let Some(m) = msg {
                if self.inflight.len() >= MAX_INFLIGHT {
                    break; // window full: the rest waits for ACKs
                }
                // Numbers are handed out in order and leave the queue in order, so a new
                // reliable frame always takes the next window slot. Anything else is a bug:
                // fail the session rather than index or grow the window by a wild number.
                // (A release build once turned a -1 here into a 2^64-entry resize: two
                // kernel panics, notes/INCIDENT-2026-11-28-oom.md.)
                let j = seq24::diff(self.inflight_base, m);
                if j < 0 || j as usize != self.inflight.len() {
                    self.fail("reliability invariant broken: message number outside the send window");
                    break;
                }
            }
            let frame = self.queue.pop_front().unwrap();
            self.queue_msgs.pop_front();
            if !dg.is_empty()
                && (dg.len() + frame.len() > max || frames_in_dg == MAX_FRAMES_PER_DATAGRAM)
            {
                flush(self, &mut dg, &mut rec);
                frames_in_dg = 0;
            }
            if dg.is_empty() {
                dg.extend_from_slice(&[0, 0, 0, 0]);
            }
            dg.extend_from_slice(&frame);
            frames_in_dg += 1;
            match msg {
                Some(m) => {
                    rec.msgs[rec.n as usize] = m;
                    rec.n += 1;
                    self.inflight.push_back(Some(Inflight { frame, sent_ms: now_ms, tries: 1 }));
                }
                None => self.recycle(frame),
            }
        }
        if !dg.is_empty() {
            flush(self, &mut dg, &mut rec);
        }
        self.recycle(dg);
        self.prune_history();
    }

    /// Drops history records at the front whose messages are all acknowledged (by this
    /// datagram's ACK or by a resend's), or that carried only unreliable frames.
    fn prune_history(&mut self) {
        while let Some(front) = self.history.front() {
            let live = front.msgs[..front.n as usize].iter().any(|&m| {
                let j = seq24::diff(self.inflight_base, m);
                j >= 0 && self.inflight.get(j as usize).is_some_and(|s| s.is_some())
            });
            if live {
                return;
            }
            self.history.pop_front();
        }
    }

    /// The part of [lo, hi] that we hold history for, as (first index, count).
    fn history_span(&self, lo: u32, hi: u32) -> Option<(usize, usize)> {
        let front = self.history.front()?.number;
        let len = self.history.len() as i64;
        let a = (seq24::diff(front, lo) as i64).max(0);
        let b = (seq24::diff(front, hi) as i64).min(len - 1);
        if seq24::diff(lo, hi) < 0 || a > b {
            return None;
        }
        Some((a as usize, (b - a + 1) as usize))
    }

    /// Heap bytes this session holds (capacity, not length), for the memory report.
    pub fn heap_bytes(&self) -> usize {
        let v = |n: usize, sz: usize| n * sz;
        self.queue.iter().map(|b| b.capacity()).sum::<usize>()
            + v(self.queue.capacity(), 24)
            + v(self.queue_msgs.capacity(), 8)
            + self.inflight.iter().flatten().map(|f| f.frame.capacity()).sum::<usize>()
            + v(self.inflight.capacity(), std::mem::size_of::<Option<Inflight>>())
            + v(self.history.capacity(), std::mem::size_of::<DatagramRecord>())
            + self.pool.iter().map(|b| b.capacity()).sum::<usize>()
            + v(self.pool.capacity(), 24)
            + v(self.acks_out.capacity() + self.naks_out.capacity(), 4)
            + self.dedup.capacity()
            + self.held.iter().map(|h| h.data.capacity() + 40).sum::<usize>()
            + self.splits.iter().map(|s| s.data.capacity() + s.parts.capacity() * 12 + 64).sum::<usize>()
            + v(self.scratch_ranges.capacity(), 8)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::hex;

    fn frame_bytes(h: &FrameHeader, p: &[u8]) -> Vec<u8> {
        let mut v = Vec::new();
        write_frame(&mut v, h, p);
        v
    }

    #[test]
    fn reliable_ordered_frame_layout() {
        let mut h = FrameHeader::plain(Reliability::ReliableOrdered);
        h.message_number = 0x010203;
        h.ordering_index = 0x0a0b0c;
        h.ordering_channel = 0;
        let v = frame_bytes(&h, &[0x86, 0x00, 0x01]);
        // flags 3<<5 = 0x60, 24 bits = 0x0018, msg LE, ord LE, chan, payload
        assert_eq!(hex(&v), "600018030201" .to_string() + "0c0b0a00" + "860001");
        let mut r = Reader::new(&v);
        let (hh, p) = read_frame(&mut r).unwrap();
        assert_eq!(hh, h);
        assert_eq!(p, &[0x86, 0x00, 0x01]);
    }

    #[test]
    fn unreliable_and_split_frame_layout() {
        let h = FrameHeader::plain(Reliability::Unreliable);
        assert_eq!(hex(&frame_bytes(&h, &[0xff])), "000008ff");
        let mut s = FrameHeader::plain(Reliability::Reliable);
        s.message_number = 5;
        s.split = Some(Split { count: 3, id: 0x0102, index: 2 });
        let v = frame_bytes(&s, &[1, 2]);
        assert_eq!(hex(&v), "500010050000" .to_string() + "00000003" + "0102" + "00000002" + "0102");
        let (hh, p) = read_frame(&mut Reader::new(&v)).unwrap();
        assert_eq!(hh, s);
        assert_eq!(p, &[1, 2]);
    }

    #[test]
    fn sequenced_frame_has_both_indices() {
        let mut h = FrameHeader::plain(Reliability::UnreliableSequenced);
        h.sequencing_index = 7;
        h.ordering_index = 9;
        h.ordering_channel = 1;
        let v = frame_bytes(&h, &[0xaa]);
        assert_eq!(hex(&v), "200008" .to_string() + "070000" + "090000" + "01" + "aa");
        assert_eq!(read_frame(&mut Reader::new(&v)).unwrap().0, h);
    }

    #[test]
    fn ranges_layout_and_merge() {
        let mut nums = vec![5, 3, 4, 9, 3];
        let mut ranges = Vec::new();
        to_ranges(&mut nums, &mut ranges);
        assert_eq!(ranges, vec![(3, 5), (9, 9)]);
        let mut v = vec![FLAG_VALID | FLAG_ACK];
        assert_eq!(write_ranges(&mut v, &ranges, 1000), 2);
        assert_eq!(hex(&v), "c0" .to_string() + "0002" + "00030000050000" + "01090000");
        let mut got = Vec::new();
        let mut r = Reader::new(&v[1..]);
        read_ranges(&mut r, |a, b| got.push((a, b))).unwrap();
        assert_eq!(got, ranges);
    }

    #[test]
    fn ranges_wrap_around_24_bits() {
        let mut nums = vec![seq24::MASK, 0, 1, seq24::MASK - 1];
        let mut ranges = Vec::new();
        to_ranges(&mut nums, &mut ranges);
        // Sorted relative to the first number, so the run crosses the wrap... as two ranges
        // at most, never as a range with min > max.
        for &(lo, hi) in &ranges {
            assert!(seq24::diff(lo, hi) >= 0);
        }
        let covered: u32 = ranges.iter().map(|&(lo, hi)| seq24::diff(lo, hi) as u32 + 1).sum();
        assert_eq!(covered, 4);
    }

    static WIRE_COUNT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

    /// Two sessions wired back to back, with a lossy "network" in between.
    fn pump(a: &mut Session, b: &mut Session, now: u64, drop_every: usize, got_b: &mut Vec<Vec<u8>>) {
        let mut wire: Vec<Vec<u8>> = Vec::new();
        a.poll_transmit(now, &mut |d| wire.push(d.to_vec()));
        for d in wire.iter() {
            let i = WIRE_COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if drop_every > 0 && i % drop_every == drop_every - 1 {
                continue;
            }
            b.on_datagram(now, d, &mut |m| got_b.push(m.to_vec()));
        }
    }

    /// Moves everything `a` transmits to `b`, and `b`'s answers (ACKs) back to `a`.
    fn exchange(a: &mut Session, b: &mut Session, now: u64, got_b: &mut Vec<Vec<u8>>) {
        let mut wire: Vec<Vec<u8>> = Vec::new();
        a.poll_transmit(now, &mut |d| wire.push(d.to_vec()));
        for d in &wire {
            b.on_datagram(now, d, &mut |m| got_b.push(m.to_vec()));
        }
        wire.clear();
        b.poll_transmit(now, &mut |d| wire.push(d.to_vec()));
        for d in &wire {
            a.on_datagram(now, d, &mut |_| {});
        }
    }

    /// The bug behind the two kernel panics of 2026-11-28: a reliable frame whose message
    /// number is behind the send window. The old code computed its slot as -1, and in a
    /// release build (no debug_assert) `-1 as usize` made the window grow toward 2^64
    /// entries. Now the session fails, the window stays as it was, and nothing is sent.
    #[test]
    fn stale_message_number_fails_the_session_instead_of_growing() {
        let mut a = Session::new(1492, 0);
        let mut b = Session::new(1492, 0);
        let mut got = Vec::new();
        a.send(Reliability::ReliableOrdered, 0, b"one");
        exchange(&mut a, &mut b, 0, &mut got);
        assert_eq!(a.unacked(), 0);
        assert_eq!(a.failure(), None);
        a.next_message = 0; // the bug: a number that was already acknowledged
        a.send(Reliability::ReliableOrdered, 0, b"two");
        let mut sent = 0;
        a.poll_transmit(10, &mut |_| sent += 1);
        assert!(a.failure().is_some(), "a stale number must fail the session");
        assert_eq!(a.inflight.len(), 0, "the window must not grow");
        assert!(a.heap_bytes() < 64 << 10, "heap stays small: {}", a.heap_bytes());
        assert_eq!(sent, 0, "a failed session sends nothing");
        a.send(Reliability::ReliableOrdered, 0, b"three");
        assert_eq!(a.queued(), 1, "a failed session queues nothing more");
    }

    /// Without ACKs the window fills to MAX_INFLIGHT and the rest waits in the queue; once
    /// the peer acknowledges, the rest goes out and every message arrives once, in order.
    #[test]
    fn send_window_is_bounded_and_drains_after_acks() {
        let mut a = Session::new(1492, 0);
        let mut b = Session::new(1492, 0);
        let total = MAX_INFLIGHT + 100;
        for i in 0..total as u32 {
            a.send(Reliability::ReliableOrdered, 0, &i.to_be_bytes());
        }
        let mut lost = 0;
        a.poll_transmit(0, &mut |_| lost += 1); // all lost: no ACKs come back
        assert!(lost > 0);
        assert_eq!(a.unacked(), MAX_INFLIGHT);
        assert_eq!(a.queued(), 100);
        assert_eq!(a.failure(), None);
        let mut got = Vec::new();
        for step in 1..40u64 {
            exchange(&mut a, &mut b, step * 2000, &mut got);
            if got.len() == total && a.unacked() == 0 {
                break;
            }
        }
        assert_eq!(got.len(), total, "every message delivered once");
        for (i, m) in got.iter().enumerate() {
            assert_eq!(m.as_slice(), &(i as u32).to_be_bytes(), "in order");
        }
        assert_eq!(a.unacked(), 0);
        assert_eq!(a.queued(), 0);
    }

    /// A peer that never acknowledges cannot make the send queue grow without end.
    #[test]
    fn send_queue_overflow_fails_the_session() {
        let mut a = Session::new(1492, 0);
        for i in 0..(MAX_QUEUED + 10) as u32 {
            a.send(Reliability::ReliableOrdered, 0, &i.to_be_bytes());
        }
        assert_eq!(a.queued(), MAX_QUEUED);
        assert!(a.failure().unwrap().contains("overflow"));
    }

    #[test]
    fn ordered_delivery_survives_loss_and_reorders() {
        let mut a = Session::new(1492, 0);
        let mut b = Session::new(1492, 0);
        let mut got = Vec::new();
        let mut sink = Vec::new();
        for round in 0..200u64 {
            if round < 50 {
                for k in 0..3u8 {
                    a.send(Reliability::ReliableOrdered, 0, &[round as u8, k, 0xee]);
                }
            }
            let now = round * 100;
            pump(&mut a, &mut b, now, 3, &mut got); // drop every third datagram a->b
            pump(&mut b, &mut a, now, 0, &mut sink); // ACKs/NAKs back
        }
        assert_eq!(got.len(), 150, "every ordered message arrives exactly once");
        for (i, m) in got.iter().enumerate() {
            assert_eq!((m[0] as usize, m[1] as usize), (i / 3, i % 3), "in order");
        }
        assert_eq!(a.unacked(), 0);
        assert!(a.stats.resends > 0);
    }

    #[test]
    fn large_message_is_split_and_reassembled() {
        let mut a = Session::new(576, 0);
        let mut b = Session::new(576, 0);
        let big: Vec<u8> = (0..5000u32).map(|i| (i * 7) as u8).collect();
        a.send(Reliability::ReliableOrdered, 0, &big);
        a.send(Reliability::ReliableOrdered, 0, b"after");
        let mut got = Vec::new();
        let mut sink = Vec::new();
        for round in 0..50u64 {
            pump(&mut a, &mut b, round * 300, 4, &mut got);
            pump(&mut b, &mut a, round * 300, 0, &mut sink);
        }
        assert_eq!(got.len(), 2);
        assert_eq!(got[0], big);
        assert_eq!(got[1], b"after");
        assert_eq!(b.stats.splits_completed, 1);
        // Every datagram respects the MTU.
        let mut wire = Vec::new();
        a.send(Reliability::Reliable, 0, &big);
        a.poll_transmit(100_000, &mut |d| wire.push(d.len()));
        assert!(wire.iter().all(|&n| n <= 576 - 28));
    }

    #[test]
    fn duplicates_are_suppressed() {
        let mut a = Session::new(1492, 0);
        let mut b = Session::new(1492, 0);
        a.send(Reliability::Reliable, 0, b"x");
        let mut wire = Vec::new();
        a.poll_transmit(0, &mut |d| wire.push(d.to_vec()));
        let mut got = Vec::new();
        for _ in 0..3 {
            b.on_datagram(0, &wire[0], &mut |m| got.push(m.to_vec()));
        }
        assert_eq!(got.len(), 1);
        assert_eq!(b.stats.duplicates, 2);
    }

    #[test]
    fn message_and_datagram_numbers_never_skip() {
        let mut a = Session::new(1492, 0);
        let mut seen_msgs = Vec::new();
        let mut seen_dgrams = Vec::new();
        for i in 0..40u8 {
            a.send(if i % 2 == 0 { Reliability::ReliableOrdered } else { Reliability::Unreliable }, 0, &[i; 100]);
            if i % 7 == 0 {
                a.poll_transmit(i as u64, &mut |d| {
                    let mut r = Reader::new(d);
                    r.u8().unwrap();
                    seen_dgrams.push(r.u24le().unwrap());
                    while !r.is_empty() {
                        let (h, _) = read_frame(&mut r).unwrap();
                        if h.reliability.is_reliable() {
                            seen_msgs.push(h.message_number);
                        }
                    }
                });
            }
        }
        a.poll_transmit(1000, &mut |d| {
            let mut r = Reader::new(d);
            r.u8().unwrap();
            seen_dgrams.push(r.u24le().unwrap());
            while !r.is_empty() {
                let (h, _) = read_frame(&mut r).unwrap();
                if h.reliability.is_reliable() && !seen_msgs.contains(&h.message_number) {
                    seen_msgs.push(h.message_number);
                }
            }
        });
        let d: Vec<u32> = (0..seen_dgrams.len() as u32).collect();
        assert_eq!(seen_dgrams, d);
        seen_msgs.sort();
        assert_eq!(seen_msgs, (0..20).collect::<Vec<u32>>());
    }

    /// `on_datagram_with` reports each message's class, including a held ordered message
    /// released later and a split one reassembled from its parts.
    #[test]
    fn delivery_with_class_and_channel() {
        let mut a = Session::new(576, 0);
        let mut b = Session::new(576, 0);
        let mut first = Vec::new();
        a.send(Reliability::ReliableOrdered, 2, b"o0");
        a.poll_transmit(0, &mut |d| first.push(d.to_vec())); // delivered last: o1 waits for it
        let mut rest = Vec::new();
        a.send(Reliability::ReliableOrdered, 2, b"o1");
        a.send(Reliability::Unreliable, 0, b"u");
        a.send(Reliability::UnreliableSequenced, 4, b"s");
        a.send(Reliability::Reliable, 0, &[7u8; 1500]); // split at this MTU
        a.poll_transmit(1, &mut |d| rest.push(d.to_vec()));
        let mut got = Vec::new();
        for d in rest.iter().chain(first.iter()) {
            b.on_datagram_with(2, d, &mut |r, ch, m| got.push((r, ch, m.len(), m[0])));
        }
        assert_eq!(
            got,
            vec![
                (Reliability::Unreliable, 0, 1, b'u'),
                (Reliability::UnreliableSequenced, 4, 1, b's'),
                (Reliability::Reliable, 0, 1500, 7),
                (Reliability::ReliableOrdered, 2, 2, b'o'),
                (Reliability::ReliableOrdered, 2, 2, b'o'),
            ]
        );
    }

    /// The loss counters, on a scripted wire: of datagrams 0..=7, #2 and #5 never arrive and
    /// #3 arrives after #4. The receiver counts 3 skipped numbers (2, 3 and 5), 1 late
    /// arrival (3), so 2 lost; its NAK back names #2, #3 and #5, which the sender counts.
    #[test]
    fn loss_counters_count_what_never_arrived() {
        let mut a = Session::new(1492, 0);
        let mut b = Session::new(1492, 0);
        let mut wire = Vec::new();
        for i in 0..8u8 {
            a.send(Reliability::Unreliable, 0, &[i; 40]);
            a.poll_transmit(i as u64, &mut |d| wire.push(d.to_vec()));
        }
        assert_eq!(wire.len(), 8, "one datagram per message");
        assert_eq!(a.stats.numbered_out, 8);
        let mut sink = Vec::new();
        for k in [0usize, 1, 4, 3, 6, 7] {
            b.on_datagram(10, &wire[k], &mut |m| sink.push(m.to_vec()));
        }
        assert_eq!(b.stats.numbered_in, 6);
        assert_eq!(b.stats.gaps_in, 3, "2 and 3 skipped at #4, 5 skipped at #6");
        assert_eq!(b.stats.late_in, 1, "#3 arrived behind #4");
        assert_eq!(b.stats.gaps_in - b.stats.late_in, 2, "#2 and #5 never arrived");
        let mut back = Vec::new();
        b.poll_transmit(20, &mut |d| back.push(d.to_vec()));
        for d in &back {
            a.on_datagram(20, d, &mut |_| {});
        }
        assert_eq!(a.stats.nakd_by_peer, 3, "the NAK names 2, 3 and 5");
        assert_eq!(b.stats.numbered_out, 0, "ACKs and NAKs carry no datagram number");
    }

    /// Control: the same wire with nothing dropped or reordered counts no loss either way.
    #[test]
    fn loss_counters_control_a_clean_wire_counts_none() {
        let mut a = Session::new(1492, 0);
        let mut b = Session::new(1492, 0);
        let mut wire = Vec::new();
        for i in 0..8u8 {
            a.send(Reliability::Unreliable, 0, &[i; 40]);
            a.poll_transmit(i as u64, &mut |d| wire.push(d.to_vec()));
        }
        for d in &wire {
            b.on_datagram(10, d, &mut |_| {});
        }
        let mut back = Vec::new();
        b.poll_transmit(20, &mut |d| back.push(d.to_vec()));
        for d in &back {
            a.on_datagram(20, d, &mut |_| {});
        }
        assert_eq!((b.stats.numbered_in, b.stats.gaps_in, b.stats.late_in), (8, 0, 0));
        assert_eq!(a.stats.nakd_by_peer, 0);
    }

    #[test]
    fn sequenced_drops_stale_and_waits_for_ordered() {
        let mut a = Session::new(1492, 0);
        let mut b = Session::new(1492, 0);
        a.send(Reliability::ReliableOrdered, 0, b"o0");
        let mut first = Vec::new();
        a.poll_transmit(0, &mut |d| first.push(d.to_vec())); // held back (lost for now)
        a.send(Reliability::UnreliableSequenced, 0, b"s1");
        a.send(Reliability::UnreliableSequenced, 0, b"s2");
        let mut later = Vec::new();
        a.poll_transmit(1, &mut |d| later.push(d.to_vec()));
        let mut got = Vec::new();
        for d in &later {
            b.on_datagram(1, d, &mut |m| got.push(m.to_vec()));
        }
        assert!(got.is_empty(), "sequenced after ordered #0 waits for it");
        for d in &first {
            b.on_datagram(2, d, &mut |m| got.push(m.to_vec()));
        }
        assert_eq!(got, vec![b"o0".to_vec(), b"s1".to_vec(), b"s2".to_vec()]);
    }
}
