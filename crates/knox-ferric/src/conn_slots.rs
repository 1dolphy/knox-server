//! Connection slots past 255 (wall 3, `KNOX_FERRIC_CONN_CAP`): the slot each connection gets.
//!
//! In 42.22.2 the native RakNet layer reports a new connection's index to Java in one byte
//! (`UdpEngine.decode`, case 19: `getByte() & 255`, then `addConnection(index, guid)`). With
//! more than 256 connections two would share an index. Java uses that index for
//! `connectionArray`, `GameServer.SlotToConnection` and the players' online IDs
//! (`slot * 4 + playerIndex`). Native calls go by RakNet GUID, except `getGuidFromIndex`, which
//! only `TestServer` calls. So the hook on `addConnection` replaces the native index with the
//! lowest free slot below the cap, and the hook on `removeConnection(guid)` frees it.
//!
//! The first 300-player run (part 4 series 6) found two more 255-connection limits that the
//! first four literals missed, both found by `javap -c` over every class in the jar:
//! - `ServerOptions.getMaxPlayers()` returns `Math.min(254, MaxPlayers)`. So the 255th player
//!   got `AccessDenied ServerFull` (44 of 300 in that run) with MaxPlayers=1023 in the ini.
//! - `vehicleNetworkSound.server.Manager` keeps `new Connection[256]`, indexed by
//!   `UdpConnection.getIndex()`, which is the slot. Slot 256 threw `ArrayIndexOutOfBounds` in
//!   `Manager.connect`, and then on every tick in `Manager.updateConnection`, which aborted the
//!   rest of `IngameState.UpdateStuff` (1,169 times in that run).
//!
//! These are the only server-path arrays sized 254–257 that a connection's index reaches: the
//! scan found 12 reads of `UdpConnection.index` or `getIndex()` in 5 classes:
//! - the getter itself;
//! - two `connectionArray` reads (patched);
//! - five that only put the index into a string;
//! - four in this `Manager`.
//!
//! `SlotToConnection` is walked up to `getMaxConnections()`.
#![forbid(unsafe_code)]

use std::collections::HashMap;

#[derive(Debug, Default)]
pub struct Slots {
    cap: usize,
    by_guid: HashMap<u64, u32>,
    used: Vec<bool>,
    /// Lowest slot that may be free.
    low: usize,
}

impl Slots {
    pub fn new(cap: usize) -> Self {
        Slots { cap, by_guid: HashMap::new(), used: vec![false; cap], low: 0 }
    }

    /// The slot for a new connection `guid`: its current one if it has one (a repeated event),
    /// else the lowest free slot; None when all `cap` are taken.
    pub fn add(&mut self, guid: u64) -> Option<u32> {
        if let Some(&s) = self.by_guid.get(&guid) {
            return Some(s);
        }
        let s = (self.low..self.cap).find(|&i| !self.used[i])?;
        self.used[s] = true;
        self.low = s + 1;
        self.by_guid.insert(guid, s as u32);
        Some(s as u32)
    }

    /// Frees `guid`'s slot; returns it, or None if it had none.
    pub fn remove(&mut self, guid: u64) -> Option<u32> {
        let s = self.by_guid.remove(&guid)?;
        self.used[s as usize] = false;
        self.low = self.low.min(s as usize);
        Some(s)
    }

    /// Raises the cap to `cap` (never lowers it: slots already given stay valid).
    pub fn grow(&mut self, cap: usize) {
        if cap > self.cap {
            self.used.resize(cap, false);
            self.cap = cap;
        }
    }

    pub fn in_use(&self) -> usize {
        self.by_guid.len()
    }

    pub fn cap(&self) -> usize {
        self.cap
    }
}

/// The int literals the cap changes in 42.22.2 (`javap -c`): (class, method, descriptor, stock
/// value, the value for a cap of `n` connections, sites in that method).
pub fn literals(n: u32) -> [(&'static str, &'static str, &'static str, i32, i32, u32); 6] {
    let n = n as i32;
    [
        // new UdpEngine(defaultPort, udpPort, 255, password, true): maxConnections.
        ("zombie/network/GameServer", "startServer", "()V", 255, n, 1),
        // SlotToConnection = new UdpConnection[255].
        ("zombie/network/GameServer", "<clinit>", "()V", 255, n, 1),
        // connectionArray = new UdpConnection[256].
        ("zombie/core/raknet/UdpEngine", "<init>", "(IIILjava/lang/String;Z)V", 256, n + 1, 1),
        // MaxPlayers: IntegerServerOption("MaxPlayers", 1, 254, 32).
        ("zombie/network/ServerOptions", "<init>", "()V", 254, n - 1, 1),
        // getMaxPlayers(): Math.min(254, maxPlayers.getValue()).
        ("zombie/network/ServerOptions", "getMaxPlayers", "()I", 254, n - 1, 1),
        // vehicleNetworkSound.server.Manager: connections = new Connection[256], by getIndex().
        ("zombie/vehicleNetworkSound/server/Manager", "<init>", "()V", 256, n + 1, 1),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The native layer's one-byte index: what stock would use for the k-th connection when
    /// RakNet hands out system indices 0, 1, 2, ... (it may reuse them; the byte wraps).
    fn native_byte(system_index: u32) -> u32 {
        system_index & 255
    }

    #[test]
    fn slots_are_distinct_lowest_first_and_reused() {
        let mut s = Slots::new(1024);
        let got: Vec<u32> = (0..600u64).map(|g| s.add(1000 + g).unwrap()).collect();
        assert_eq!(got, (0..600).collect::<Vec<u32>>());
        // Control: the stock index (the native byte) for the same 600 collides.
        let mut seen = std::collections::HashSet::new();
        let collisions = (0..600u32).filter(|&i| !seen.insert(native_byte(i))).count();
        assert_eq!(collisions, 600 - 256);
        // A repeated event for a live guid keeps its slot.
        assert_eq!(s.add(1000 + 17), Some(17));
        // Freed slots come back lowest first.
        assert_eq!(s.remove(1000 + 300), Some(300));
        assert_eq!(s.remove(1000 + 5), Some(5));
        assert_eq!(s.remove(424242), None);
        assert_eq!(s.add(1), Some(5));
        assert_eq!(s.add(2), Some(300));
        assert_eq!(s.add(3), Some(600));
        assert_eq!(s.in_use(), 601);
    }

    #[test]
    fn grow_keeps_slots_and_never_shrinks() {
        let mut s = Slots::new(2);
        assert_eq!((s.add(1), s.add(2), s.add(3)), (Some(0), Some(1), None));
        s.grow(4);
        assert_eq!(s.add(3), Some(2));
        s.grow(1);
        assert_eq!((s.cap(), s.add(4), s.add(5)), (4, Some(3), None));
    }

    #[test]
    fn a_full_table_refuses() {
        let mut s = Slots::new(3);
        assert_eq!((s.add(1), s.add(2), s.add(3), s.add(4)), (Some(0), Some(1), Some(2), None));
        s.remove(2);
        assert_eq!(s.add(4), Some(1));
    }

    #[test]
    fn literals_for_a_cap() {
        let l = literals(1024);
        let to: Vec<i32> = l.iter().map(|x| x.4).collect();
        assert_eq!(to, [1024, 1024, 1025, 1023, 1023, 1025]);
        // Every patched site exists once in 42.22.2 (javap), and no site is listed twice.
        let mut seen = std::collections::HashSet::new();
        for (cls, mth, desc, _, _, expect) in &l {
            assert_eq!(*expect, 1);
            assert!(seen.insert((cls, mth, desc)), "{cls}.{mth} listed twice");
        }
        // At the stock cap every literal is its stock value (the control: no change).
        for (cls, mth, _, from, to, _) in &literals(255) {
            assert_eq!(from, to, "{cls}.{mth}");
        }
    }
}
