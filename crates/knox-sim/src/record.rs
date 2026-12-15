//! Every state-changing call into a [`crate::KnoxSim`], in order, for replay (the rewind
//! session's ask 1, `~/knox-rewind/DESIGN.md` §10).
//!
//! The buffer is reserved once by [`crate::KnoxSim::start_recording`]; a full buffer drops the
//! call and counts it ([`Recorder::dropped`]) rather than growing, so recording never allocates
//! inside a tick. A recording with a dropped call, or one made while `core_mut_unrecorded` was
//! used, cannot be replayed exactly and says so ([`Recorder::exact`]).
#![forbid(unsafe_code)]

use crate::{KINDS, PlayerInput, SoundEvent};

/// One recorded call. [`Call::Step`] is a tick: replaying the calls in order reproduces the run.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Call {
    Input(PlayerInput),
    UpsertPlayer { player_id: u32, x: f32, y: f32, z: i8 },
    RemovePlayer { player_id: u32 },
    Sound(SoundEvent),
    SpawnVehicle { x: f32, y: f32, storey: i8, yaw_rad: f32 },
    DriveVehicle { slot: usize, throttle: f32, steer_rad: f32, brake: f32 },
    BaseZone { id: u32, x0: f32, y0: f32, x1: f32, y1: f32, no_entry: bool, no_spawn: bool, besiege: bool },
    SeedHordes { total: u64, kind_weights: [f32; KINDS] },
    SpawnActive { x: f32, y: f32, z: i8, kind: u8, origin: u8 },
    NearPlayerHint { active_slot: usize, player_slot: u16 },
    RestorePlayers { hp: u16 },
    Step,
}

/// A call and the tick it was made in (`SimCore::tick` before the call).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Record {
    pub tick: u64,
    pub call: Call,
}

#[derive(Debug, Default)]
pub struct Recorder {
    buf: Vec<Record>,
    on: bool,
    dropped: u64,
    tainted: bool,
}

impl Recorder {
    /// Starts a recording into a buffer of `capacity` calls, reserved now.
    pub fn start(&mut self, capacity: usize) {
        self.buf = Vec::with_capacity(capacity);
        self.on = true;
        self.dropped = 0;
        self.tainted = false;
    }

    /// Stops recording; the calls so far stay readable.
    pub fn stop(&mut self) {
        self.on = false;
    }

    pub fn is_on(&self) -> bool {
        self.on
    }

    pub fn records(&self) -> &[Record] {
        &self.buf
    }

    /// Calls lost to a full buffer.
    pub fn dropped(&self) -> u64 {
        self.dropped
    }

    /// No call was dropped and no state was changed past the recorder.
    pub fn exact(&self) -> bool {
        self.dropped == 0 && !self.tainted
    }

    pub(crate) fn taint(&mut self) {
        if self.on {
            self.tainted = true;
        }
    }

    pub(crate) fn push(&mut self, tick: u64, call: Call) {
        if !self.on {
            return;
        }
        if self.buf.len() == self.buf.capacity() {
            self.dropped += 1;
            return;
        }
        self.buf.push(Record { tick, call });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_full_buffer_drops_and_says_so_and_taint_counts_only_while_on() {
        let mut r = Recorder::default();
        r.push(0, Call::Step);
        assert!(r.records().is_empty(), "nothing is kept before start");
        r.start(3);
        for t in 0..5 {
            r.push(t, Call::Step);
        }
        assert_eq!(r.records().len(), 3);
        assert_eq!(r.records()[2], Record { tick: 2, call: Call::Step });
        assert_eq!(r.dropped(), 2);
        assert!(!r.exact());
        // Control: a buffer large enough keeps every call and stays exact.
        r.start(8);
        for t in 0..5 {
            r.push(t, Call::Step);
        }
        assert!(r.exact() && r.records().len() == 5);
        r.stop();
        r.taint();
        assert!(r.exact(), "a taint after stop does not touch a finished recording");
        r.start(8);
        r.taint();
        assert!(!r.exact());
    }
}
