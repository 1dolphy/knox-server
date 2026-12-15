//! `knox-region`: regionised ticking for Knox Server's Rust simulation.
//!
//! A clean-room design after the ideas in Folia's public prose documentation (see the crate
//! README for which pages and what was taken from them). No Folia or Paper source was read.
//!
//! # Model
//!
//! - The world plane is cut into square **sections** of `S = 2^section_shift` tiles. A section
//!   is *live* while it holds at least one entity (or, with `linger_ticks > 0`, for that many
//!   ticks after it last held one).
//! - A **region** is a connected group of live sections, where two sections are joined when
//!   their Chebyshev distance is at most `merge_radius` sections. Every live section belongs to
//!   exactly one region. Regions merge when a new live section joins two of them and split,
//!   after a tick, into their connected components.
//! - Each region owns its entities outright. [`Regions::tick`] runs a closure on every region in
//!   parallel; the closure gets `&mut` to that region's entities, its inbox, an outbox and a
//!   shared read-only view of the global state `G`, and nothing else.
//! - After the region phase, serially and in a fixed order: entities that left their region's
//!   sections are handed to the owner of their new section (creating sections and merging
//!   regions as needed), emptied sections are released, regions that lost sections are split,
//!   the global phase runs, and messages are routed to the regions that own their targets.
//!   Every entity handed on is listed in the crossing log ([`Regions::crossings`]).
//! - A region is named by its smallest section ([`RegionId`]), so names depend only on what a
//!   region holds, never on the order in which regions were created, merged or split.
//!
//! # Determinism
//!
//! Given a deterministic region closure (one that reads only its arguments), the state after
//! `N` ticks is bit-identical for any thread count and any order in which regions are handed
//! to workers: a region's tick reads only its own data and `&G`, and every step that combines
//! regions runs on one thread in ascending region-id order. Internal storage slots are never
//! consulted for a result, so the state does not depend on the creation history either.
//!
//! # Locality
//!
//! Two entities whose tiles are within [`Config::interaction_radius`] tiles of each other
//! (Chebyshev) are in the same region at the start of every tick, so a region can resolve
//! interactions up to that range without seeing any other region.
//!
//! # Reads between ticks
//!
//! The `&self` methods of [`Regions`] take no lock and change nothing: they can be called from
//! inside [`Regions::visit_regions`] and, when `E`, `M` and `G` are `Sync` (which makes
//! `Regions` `Sync`), from several threads at once.

#![forbid(unsafe_code)]

mod engine;
mod hash;
mod lent;
mod lockstep;
#[cfg(test)]
mod mapping_law;

pub use engine::{
    Crossing, GlobalCtx, Outbox, RegionCtx, RegionInfo, RegionSummary, RegionView, Regions,
    Reserved, Spawner, TickStats, WorldView,
};
pub use hash::{StateHash, fold, mix64};
pub use lent::{LentPool, RegionShare, mix_stafford13};
pub use lockstep::{
    LockstepTrace, LoggedInput, RegionBenchRow, SimBody, run_regions_benchmark, run_workload,
    verify_lockstep,
};

/// Largest accepted [`Config::merge_radius`] (a new section looks at `(2r + 1)^2 - 1` neighbours).
pub const MAX_MERGE_RADIUS: u32 = 8;
/// Largest accepted [`Config::section_shift`] (sections of up to 2^24 tiles on a side).
pub const MAX_SECTION_SHIFT: u32 = 24;

/// A tile position on the world plane.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Tile {
    /// Tile column.
    pub x: i32,
    /// Tile row.
    pub y: i32,
}

impl Tile {
    /// The tile `(x, y)`.
    #[inline]
    pub const fn new(x: i32, y: i32) -> Self {
        Self { x, y }
    }

    /// The tile containing the continuous position `(x, y)` (floor of each coordinate; NaN
    /// maps to 0 and out-of-range values saturate, as `f32 as i32` does).
    #[inline]
    pub fn from_pos(x: f32, y: f32) -> Self {
        Self { x: x.floor() as i32, y: y.floor() as i32 }
    }

    /// Chebyshev distance to `o`, in tiles.
    #[inline]
    pub fn chebyshev(self, o: Tile) -> u64 {
        let dx = (self.x as i64 - o.x as i64).unsigned_abs();
        let dy = (self.y as i64 - o.y as i64).unsigned_abs();
        dx.max(dy)
    }
}

/// The key of a section: tile coordinates shifted right by [`Config::section_shift`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SectionKey {
    /// Section column.
    pub x: i32,
    /// Section row.
    pub y: i32,
}

impl SectionKey {
    /// The section `(x, y)`.
    #[inline]
    pub const fn new(x: i32, y: i32) -> Self {
        Self { x, y }
    }

    /// Chebyshev distance to `o`, in sections.
    #[inline]
    pub fn chebyshev(self, o: SectionKey) -> u64 {
        let dx = (self.x as i64 - o.x as i64).unsigned_abs();
        let dy = (self.y as i64 - o.y as i64).unsigned_abs();
        dx.max(dy)
    }

    /// The section `(dx, dy)` away, saturating at the edge of the `i32` plane.
    #[inline]
    pub fn offset(self, dx: i32, dy: i32) -> SectionKey {
        SectionKey { x: self.x.saturating_add(dx), y: self.y.saturating_add(dy) }
    }

    #[inline]
    pub(crate) fn packed(self) -> u64 {
        ((self.x as u32 as u64) << 32) | self.y as u32 as u64
    }
}

/// An entity a region can own.
pub trait Entity: Send {
    /// The tile the entity stands on. Called after every region tick to decide which section
    /// (and so which region) owns it.
    fn tile(&self) -> Tile;

    /// A stable identifier, used only in the crossing log ([`Regions::crossings`]).
    fn id(&self) -> u64;
}

/// Names a region by its contents: the smallest section it owns, in [`SectionKey`] order
/// (x, then y). Two live regions never share a section, so ids are unique; and an id is a pure
/// function of the region's sections, not of the merge and split history, so a world rebuilt
/// with the same contents names its regions the same way. The id of a region changes when its
/// smallest section does (it grew below it, lost it, merged or split).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct RegionId(pub SectionKey);

/// Where a message goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Target {
    /// The region owning this tile's section; the global phase if no region owns it.
    Tile(Tile),
    /// Every region owning a live section that meets the square of tiles within `radius` of
    /// `center` (Chebyshev), each exactly once; the global phase if no region does.
    Area {
        /// Centre tile of the square.
        center: Tile,
        /// Half side of the square, in tiles.
        radius: u32,
    },
    /// The global phase.
    Global,
}

/// A routed message.
#[derive(Clone, Debug, PartialEq)]
pub struct Envelope<M> {
    /// The region that sent it (its id at send time), or `None` for the global phase and for
    /// messages posted from outside a tick.
    pub from: Option<RegionId>,
    /// Where it was addressed.
    pub target: Target,
    /// The payload.
    pub msg: M,
}

/// The order in which regions are handed to worker threads. It changes which thread ticks
/// which region and when, never the result; the non-default orders exist to test that.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Schedule {
    /// Most entities first (ties: smaller region id first). The default: big regions start
    /// early so they do not finish last.
    LargestFirst,
    /// Fewest entities first, ties larger id first.
    Reversed,
    /// A pseudo-random order derived from this seed, the tick number and the region ids.
    Shuffled(u64),
}

/// Region geometry and policy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Config {
    /// Sections are `2^section_shift` tiles on a side.
    pub section_shift: u32,
    /// Two live sections within this Chebyshev distance (in sections) are in the same region.
    pub merge_radius: u32,
    /// How many consecutive ticks a section may end empty and stay owned. 0 releases a
    /// section at the end of the first tick it ends empty.
    pub linger_ticks: u32,
    /// Work order for the parallel phase.
    pub schedule: Schedule,
    /// Test seam for the mapping law's control: map tiles with truncating division (`/`)
    /// instead of the floor that `>>` gives. Exists only in this crate's own unit tests.
    #[cfg(test)]
    pub(crate) truncating: bool,
}

impl Config {
    /// Sections of `section_tiles` tiles (a power of two) and the given merge radius, no
    /// linger, largest-first schedule. Panics if the values are out of range.
    pub fn new(section_tiles: u32, merge_radius: u32) -> Self {
        assert!(section_tiles.is_power_of_two(), "section_tiles must be a power of two");
        let cfg = Self {
            section_shift: section_tiles.trailing_zeros(),
            merge_radius,
            linger_ticks: 0,
            schedule: Schedule::LargestFirst,
            #[cfg(test)]
            truncating: false,
        };
        if let Err(e) = cfg.validate() {
            panic!("{e}");
        }
        cfg
    }

    /// The same configuration with `linger_ticks` set.
    pub fn with_linger(mut self, ticks: u32) -> Self {
        self.linger_ticks = ticks;
        self
    }

    /// The same configuration with `schedule` set.
    pub fn with_schedule(mut self, schedule: Schedule) -> Self {
        self.schedule = schedule;
        self
    }

    /// Checks the ranges.
    pub fn validate(&self) -> Result<(), String> {
        if self.section_shift > MAX_SECTION_SHIFT {
            return Err(format!("section_shift {} > {MAX_SECTION_SHIFT}", self.section_shift));
        }
        if self.merge_radius > MAX_MERGE_RADIUS {
            return Err(format!("merge_radius {} > {MAX_MERGE_RADIUS}", self.merge_radius));
        }
        Ok(())
    }

    /// Section side in tiles. On a hand-built configuration with `section_shift >= 32` (which
    /// [`Config::validate`] rejects) the side does not fit a `u32` and this saturates at
    /// `u32::MAX`.
    #[inline]
    pub const fn section_tiles(&self) -> u32 {
        if self.section_shift < 32 { 1 << self.section_shift } else { u32::MAX }
    }

    /// The section containing tile `t`: the floor of each coordinate divided by
    /// [`Config::section_tiles`]. Exact for every shift: from 31 on, every non-negative tile is
    /// in section 0 and every negative one in section -1, which is what a shift of 31 gives.
    #[inline]
    pub const fn section_of(&self, t: Tile) -> SectionKey {
        let shift = if self.section_shift < 31 { self.section_shift } else { 31 };
        #[cfg(test)]
        {
            if self.truncating {
                let s = 1i64 << shift;
                return SectionKey { x: (t.x as i64 / s) as i32, y: (t.y as i64 / s) as i32 };
            }
        }
        SectionKey { x: t.x >> shift, y: t.y >> shift }
    }

    /// `merge_radius * section_tiles`: any two entities whose tiles are at most this far apart
    /// (Chebyshev) are in the same region when a tick starts. The bound is tight: one tile
    /// more and they can be in different regions. Saturates at `u32::MAX` (only reachable on a
    /// hand-built configuration that [`Config::validate`] rejects).
    #[inline]
    pub const fn interaction_radius(&self) -> u32 {
        self.merge_radius.saturating_mul(self.section_tiles())
    }
}
