//! Link quality summed over many connections: datagrams lost each way and round-trip times.
//!
//! Each connection keeps monotonic counters (`raknet::reliability::Stats`,
//! `raknet::client::ClientStats`); a [`Link`] is a snapshot of them that can be summed over
//! players and subtracted between two reports. The worker threads publish their shard's sums
//! into a [`SharedLink`], so the main thread can report the whole process every few seconds
//! without touching a player.
//!
//! What the counters mean (measured, not inferred, on each connection):
//! - **lost on the way back** (server to us): datagram numbers the server skipped, less those
//!   that turned up late. RakNet gives a resend a new datagram number, so a number that never
//!   arrives is a datagram lost on the wire.
//! - **NAKed on the way in** (us to server): our datagram numbers the server reported missing.
//! - **round trip**: RakNet's connected ping, every 3 s per connection, answered by the
//!   server's RakNet thread (not its game tick), so it is the wire plus anything in between,
//!   for example the front door.
//!
//! Only numbered (data) datagrams are counted. ACK and NAK datagrams carry no number, so their
//! loss is not seen here.

use std::sync::atomic::{AtomicU64, Ordering};

/// Upper bounds (exclusive) of the round-trip buckets, in ms; the last bucket is 5,000 ms and
/// up.
pub const RTT_EDGES_MS: [u64; 31] = [
    1, 2, 3, 4, 5, 6, 8, 10, 12, 15, 20, 25, 30, 40, 50, 60, 80, 100, 120, 150, 200, 250, 300, 400,
    500, 700, 1000, 1500, 2000, 3000, 5000,
];
pub const RTT_BUCKETS: usize = RTT_EDGES_MS.len() + 1;

pub fn rtt_bucket(ms: u64) -> usize {
    RTT_EDGES_MS.iter().position(|&e| ms < e).unwrap_or(RTT_EDGES_MS.len())
}

/// The scalar counters, in [`Link::to_array`] order.
const SCALARS: usize = 7;
pub const LEN: usize = SCALARS + RTT_BUCKETS;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Link {
    pub numbered_in: u64,
    pub numbered_out: u64,
    pub gaps_in: u64,
    pub late_in: u64,
    pub nakd_by_peer: u64,
    pub resends: u64,
    pub pongs: u64,
    pub rtt: [u64; RTT_BUCKETS],
}

impl Link {
    pub fn to_array(&self) -> [u64; LEN] {
        let mut a = [0u64; LEN];
        a[..SCALARS].copy_from_slice(&[
            self.numbered_in,
            self.numbered_out,
            self.gaps_in,
            self.late_in,
            self.nakd_by_peer,
            self.resends,
            self.pongs,
        ]);
        a[SCALARS..].copy_from_slice(&self.rtt);
        a
    }

    pub fn from_array(a: &[u64; LEN]) -> Link {
        let mut rtt = [0u64; RTT_BUCKETS];
        rtt.copy_from_slice(&a[SCALARS..]);
        Link {
            numbered_in: a[0],
            numbered_out: a[1],
            gaps_in: a[2],
            late_in: a[3],
            nakd_by_peer: a[4],
            resends: a[5],
            pongs: a[6],
            rtt,
        }
    }

    pub fn add(&mut self, o: &Link) {
        let (mut a, b) = (self.to_array(), o.to_array());
        for (x, y) in a.iter_mut().zip(b) {
            *x += y;
        }
        *self = Link::from_array(&a);
    }

    /// `self - earlier`, field by field (every field only grows).
    pub fn since(&self, earlier: &Link) -> Link {
        let (mut a, b) = (self.to_array(), earlier.to_array());
        for (x, y) in a.iter_mut().zip(b) {
            *x = x.saturating_sub(y);
        }
        Link::from_array(&a)
    }

    /// Datagrams the server sent that never arrived.
    pub fn lost_back(&self) -> u64 {
        self.gaps_in.saturating_sub(self.late_in)
    }

    /// The share of the server's numbered datagrams lost on the way back.
    pub fn lost_back_share(&self) -> f64 {
        let lost = self.lost_back();
        share(lost, self.numbered_in + lost)
    }

    /// The share of our numbered datagrams the server reported missing.
    pub fn nakd_share(&self) -> f64 {
        share(self.nakd_by_peer, self.numbered_out)
    }

    /// The round-trip percentile `q` (0..=1) as the bucket it falls in: (from, below) ms, the
    /// last bucket's `below` being `u64::MAX`. `None` without samples.
    pub fn rtt_percentile(&self, q: f64) -> Option<(u64, u64)> {
        let n: u64 = self.rtt.iter().sum();
        if n == 0 {
            return None;
        }
        let rank = ((n as f64 * q).ceil() as u64).clamp(1, n);
        let mut seen = 0;
        for (i, &c) in self.rtt.iter().enumerate() {
            seen += c;
            if seen >= rank {
                let from = if i == 0 { 0 } else { RTT_EDGES_MS[i - 1] };
                let below = RTT_EDGES_MS.get(i).copied().unwrap_or(u64::MAX);
                return Some((from, below));
            }
        }
        None
    }

    /// `lost_back=.. (..%) nakd_in=.. (..%) resends=.. late_in=.. | rtt_ms n=.. p50=a-b p99=a-b max=a-b`
    pub fn line(&self) -> String {
        let b = |q: f64| match self.rtt_percentile(q) {
            Some((a, u64::MAX)) => format!("{a}+"),
            Some((a, b)) => format!("{a}-{b}"),
            None => "-".into(),
        };
        format!(
            "lost_back={} ({:.3}%) nakd_in={} ({:.3}%) resends={} late_in={} numbered in={} out={} | rtt_ms n={} p50={} p99={} max={}",
            self.lost_back(),
            self.lost_back_share() * 100.0,
            self.nakd_by_peer,
            self.nakd_share() * 100.0,
            self.resends,
            self.late_in,
            self.numbered_in,
            self.numbered_out,
            self.rtt.iter().sum::<u64>(),
            b(0.5),
            b(0.99),
            b(1.0)
        )
    }
}

fn share(part: u64, whole: u64) -> f64 {
    if whole == 0 { 0.0 } else { part as f64 / whole as f64 }
}

/// Process-wide sums: each worker adds what its shard gained since its last publish.
pub struct SharedLink([AtomicU64; LEN]);

impl SharedLink {
    pub fn new() -> Self {
        SharedLink([const { AtomicU64::new(0) }; LEN])
    }
    pub fn add(&self, delta: &Link) {
        for (x, v) in self.0.iter().zip(delta.to_array()) {
            if v != 0 {
                x.fetch_add(v, Ordering::Relaxed);
            }
        }
    }
    pub fn load(&self) -> Link {
        let mut a = [0u64; LEN];
        for (v, x) in a.iter_mut().zip(&self.0) {
            *v = x.load(Ordering::Relaxed);
        }
        Link::from_array(&a)
    }
}

impl Default for SharedLink {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buckets_and_percentiles() {
        assert_eq!(rtt_bucket(0), 0);
        assert_eq!(rtt_bucket(1), 1);
        assert_eq!(rtt_bucket(7), 6, "6..8");
        assert_eq!(rtt_bucket(110), 18, "100..120");
        assert_eq!(rtt_bucket(5000), RTT_BUCKETS - 1);
        let mut l = Link::default();
        l.rtt[rtt_bucket(2)] = 98; // 98 samples at 2 ms
        l.rtt[rtt_bucket(110)] = 2; // 2 at 110 ms
        assert_eq!(l.rtt_percentile(0.5), Some((2, 3)));
        assert_eq!(l.rtt_percentile(0.98), Some((2, 3)), "the 98th of 100 is still 2 ms");
        assert_eq!(l.rtt_percentile(0.99), Some((100, 120)));
        assert_eq!(l.rtt_percentile(1.0), Some((100, 120)));
        assert_eq!(Link::default().rtt_percentile(0.5), None);
    }

    #[test]
    fn sums_deltas_and_shares() {
        let a = Link { numbered_in: 90, gaps_in: 12, late_in: 2, numbered_out: 200, nakd_by_peer: 5, ..Default::default() };
        assert_eq!(a.lost_back(), 10);
        assert!((a.lost_back_share() - 0.1).abs() < 1e-12, "10 of the 100 the server sent");
        assert!((a.nakd_share() - 0.025).abs() < 1e-12);
        let mut s = Link::default();
        s.add(&a);
        s.add(&a);
        assert_eq!(s.numbered_in, 180);
        assert_eq!(s.since(&a), a);
        let sh = SharedLink::new();
        sh.add(&a);
        sh.add(&s.since(&a));
        assert_eq!(sh.load(), s);
        assert_eq!(Link::from_array(&s.to_array()), s);
    }
}
