//! The region engine: the section map, the regions, the parallel tick and the serial settle.

use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::hash::BuildHasherDefault;
use std::sync::{Mutex, PoisonError};
use std::time::Instant;

use crate::hash::{KeyHasher, StateHash, fold, mix64};
use crate::{Config, Entity, Envelope, RegionId, Schedule, SectionKey, Target, Tile};

/// Owner of a section that is being created inside `settle` and has no region yet; also "no
/// slot" in the split scratch.
const NEW: u32 = u32::MAX;

/// What the section map knows about one live section.
#[derive(Clone, Copy, Debug)]
struct Info {
    /// Region slot that owns it (or `NEW` while it is being created).
    owner: u32,
    /// Its index in the owner's section list (or in `new_secs` while `NEW`).
    local: u32,
    /// Visit stamp of the last split search that reached it.
    mark: u32,
    /// Label (seed index) that search gave it.
    comp: u32,
}

type Map = HashMap<SectionKey, Info, BuildHasherDefault<KeyHasher>>;

/// A region's sections, with per-section counters kept index-aligned.
#[derive(Default)]
struct SectionList {
    keys: Vec<SectionKey>,
    /// Entities of the region's own list standing in the section: counted after the region
    /// phase and carried through merges and splits, so it is exact from the region phase until
    /// the movers are placed at the end of the settle. Only splits read it.
    counts: Vec<u32>,
    /// Movers headed into the section in this settle. Only "any" matters: it keeps a section
    /// that ended the region phase empty from being released.
    arrived: Vec<u32>,
    /// Consecutive ticks the section ended empty.
    idle: Vec<u32>,
}

impl SectionList {
    #[inline]
    fn len(&self) -> usize {
        self.keys.len()
    }

    #[inline]
    fn push(&mut self, k: SectionKey, count: u32, arrived: u32, idle: u32) {
        self.keys.push(k);
        self.counts.push(count);
        self.arrived.push(arrived);
        self.idle.push(idle);
    }

    #[inline]
    fn swap_remove(&mut self, l: usize) {
        self.keys.swap_remove(l);
        self.counts.swap_remove(l);
        self.arrived.swap_remove(l);
        self.idle.swap_remove(l);
    }

    fn clear(&mut self) {
        self.keys.clear();
        self.counts.clear();
        self.arrived.clear();
        self.idle.clear();
    }

    fn reserved(&self) -> usize {
        self.keys.capacity() + self.counts.capacity() + self.arrived.capacity() + self.idle.capacity()
    }
}

/// One region slot. Dead slots keep their buffers for reuse.
struct Region<E, M> {
    alive: bool,
    entities: Vec<E>,
    sec: SectionList,
    /// Local indices of sections with no stayers after the region phase, ascending.
    empty: Vec<u32>,
    inbox: Vec<Envelope<M>>,
    outbox: Vec<Envelope<M>>,
    leavers: Vec<E>,
    /// Smallest section (the region's id once published) and the bounding box of its
    /// sections. Exact while `stale` is false.
    first: SectionKey,
    min: SectionKey,
    max: SectionKey,
    /// A section that was the smallest or on the edge of the box left: rescan the keys when the
    /// settle publishes the ids.
    stale: bool,
    /// On the engine's list of slots changed in this settle (`Regions::changed`).
    queued: bool,
    /// In the id-ordered list (`Regions::by_id`), filed under the id in `Regions::canon`.
    listed: bool,
    /// Last area message delivered here (deduplicates area deliveries).
    stamp: u64,
}

impl<E, M> Region<E, M> {
    fn new() -> Self {
        Self {
            alive: false,
            entities: Vec::new(),
            sec: SectionList::default(),
            empty: Vec::new(),
            inbox: Vec::new(),
            outbox: Vec::new(),
            leavers: Vec::new(),
            first: SectionKey::default(),
            min: SectionKey::default(),
            max: SectionKey::default(),
            stale: false,
            queued: false,
            listed: false,
            stamp: 0,
        }
    }

    /// Kills the region, keeping every buffer's capacity. (`queued` and `listed` belong to the
    /// engine's bookkeeping and are left alone.)
    fn reset(&mut self) {
        self.alive = false;
        self.entities.clear();
        self.sec.clear();
        self.empty.clear();
        self.inbox.clear();
        self.outbox.clear();
        self.leavers.clear();
        self.stale = false;
    }

    /// Appends section `k` and returns its local index. Keeps the smallest section and the box
    /// exact (if they were): adding never needs a rescan.
    fn add_section(&mut self, k: SectionKey, count: u32, arrived: u32, idle: u32) -> u32 {
        let l = self.sec.len() as u32;
        if l == 0 {
            self.first = k;
            self.min = k;
            self.max = k;
            self.stale = false;
        } else if !self.stale {
            self.first = self.first.min(k);
            self.min = SectionKey::new(self.min.x.min(k.x), self.min.y.min(k.y));
            self.max = SectionKey::new(self.max.x.max(k.x), self.max.y.max(k.y));
        }
        self.sec.push(k, count, arrived, idle);
        l
    }

    /// Removes the section at local index `l` by moving the last one into its place, and
    /// returns the key that moved (its local index is now `l`), if any.
    fn remove_section(&mut self, l: usize) -> Option<SectionKey> {
        let k = self.sec.keys[l];
        if k == self.first || k.x == self.min.x || k.y == self.min.y || k.x == self.max.x || k.y == self.max.y {
            self.stale = true;
        }
        self.sec.swap_remove(l);
        (l < self.sec.len()).then(|| self.sec.keys[l])
    }

    /// Makes the smallest section and the box exact again; returns how many keys it scanned.
    fn refresh(&mut self) -> u64 {
        if !self.stale {
            return 0;
        }
        self.stale = false;
        let Some(&k0) = self.sec.keys.first() else { return 0 };
        let (mut first, mut lo, mut hi) = (k0, k0, k0);
        for &k in &self.sec.keys {
            first = first.min(k);
            lo = SectionKey::new(lo.x.min(k.x), lo.y.min(k.y));
            hi = SectionKey::new(hi.x.max(k.x), hi.y.max(k.y));
        }
        self.first = first;
        self.min = lo;
        self.max = hi;
        self.sec.len() as u64
    }

    fn reserved(&self) -> usize {
        self.entities.capacity()
            + self.sec.reserved()
            + self.empty.capacity()
            + self.inbox.capacity()
            + self.outbox.capacity()
            + self.leavers.capacity()
    }

    fn reserved_bytes(&self) -> usize {
        self.entities.capacity() * size_of::<E>()
            + self.leavers.capacity() * size_of::<E>()
            + self.sec.keys.capacity() * size_of::<SectionKey>()
            + (self.sec.counts.capacity()
                + self.sec.arrived.capacity()
                + self.sec.idle.capacity()
                + self.empty.capacity())
                * 4
            + (self.inbox.capacity() + self.outbox.capacity()) * size_of::<Envelope<M>>()
    }
}

/// An entity waiting to be placed in the region that owns its section.
struct Mover<E> {
    key: SectionKey,
    /// Region slot it left, or `NEW` for a spawn.
    origin: u32,
    /// Canonical id of the region it left (meaningless for a spawn).
    from: RegionId,
    e: E,
}

/// The smallest section key in `keys` (`SectionKey` order: x, then y).
fn min_key(keys: &[SectionKey]) -> SectionKey {
    keys.iter().copied().min().unwrap_or_default()
}

/// `&mut` to two different elements at once.
fn pair<T>(v: &mut [T], a: usize, b: usize) -> (&mut T, &mut T) {
    assert_ne!(a, b);
    if a < b {
        let (lo, hi) = v.split_at_mut(b);
        (&mut lo[a], &mut hi[0])
    } else {
        let (lo, hi) = v.split_at_mut(a);
        (&mut hi[0], &mut lo[b])
    }
}

fn uf_find(uf: &mut [u32], mut x: u32) -> u32 {
    while uf[x as usize] != x {
        let gp = uf[uf[x as usize] as usize];
        uf[x as usize] = gp;
        x = gp;
    }
    x
}

fn uf_union(uf: &mut [u32], touched: &mut Vec<u32>, a: u32, b: u32) {
    let (ra, rb) = (uf_find(uf, a), uf_find(uf, b));
    if ra == rb {
        return;
    }
    let (lo, hi) = if ra < rb { (ra, rb) } else { (rb, ra) };
    uf[hi as usize] = lo;
    touched.push(lo);
    touched.push(hi);
}

fn hash_target(h: u64, t: &Target) -> u64 {
    match *t {
        Target::Tile(p) => fold(fold(h, 1), crate::SectionKey::new(p.x, p.y).packed()),
        Target::Area { center, radius } => {
            fold(fold(fold(h, 2), crate::SectionKey::new(center.x, center.y).packed()), radius as u64)
        }
        Target::Global => fold(h, 3),
    }
}

fn hash_env<M: StateHash>(h: u64, env: &Envelope<M>) -> u64 {
    // The sender carries its own tag, so "no sender" can never hash like a region's id (the
    // region named by section (-1, -1) packs to u64::MAX).
    let h = match env.from {
        None => fold(h, 0),
        Some(r) => fold(fold(h, 1), r.0.packed()),
    };
    fold(hash_target(h, &env.target), env.msg.state_hash())
}

/// What one tick did. Counts are exact; the `*_ns` fields are wall-clock timings and are not
/// part of the world state.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TickStats {
    /// The tick number this was (0 for the first).
    pub tick: u64,
    /// Worker threads the region phase used (at most the number of regions).
    pub threads_used: u32,
    /// Regions alive at the end of the tick.
    pub regions: u32,
    /// Live sections at the end of the tick.
    pub sections: u32,
    /// Entities at the end of the tick.
    pub entities: u64,
    /// Entities placed after leaving their region's sections.
    pub moved: u32,
    /// Entities placed from the global phase's spawns.
    pub spawned: u32,
    /// Sections that became live.
    pub sections_created: u32,
    /// Sections released after ending empty (past their linger).
    pub sections_released: u32,
    /// Regions created for sections with no live neighbour (not counting splits).
    pub regions_created: u32,
    /// Regions that died because all their sections were released.
    pub regions_freed: u32,
    /// Regions absorbed into another by a merge.
    pub merges: u32,
    /// Regions created by splits.
    pub splits: u32,
    /// Steps the split checks took: neighbour lookups made by the searches (which start next
    /// to the released sections), sections moved, and entities looked at or moved. It follows
    /// the pieces that break off, not the size of the region they leave; the one exception is
    /// the entity part, which looks at a region's entities from the last one back to the first
    /// one that moves (see the crate README).
    pub split_work: u64,
    /// Messages routed.
    pub messages: u32,
    /// Copies delivered to region inboxes (an area message can be delivered several times).
    pub deliveries: u32,
    /// Messages delivered to the global inbox.
    pub to_global: u32,
    /// Wall time of the parallel region phase.
    pub region_ns: u64,
    /// Wall time of the serial settle (moves, releases, merges, splits).
    pub settle_ns: u64,
    /// Wall time of the global phase, including placing its spawns.
    pub global_ns: u64,
    /// Wall time of routing.
    pub route_ns: u64,
}

/// One entry of the crossing log: an entity the settle handed on because, after the region
/// phase, it stood outside the sections of the region that ticked it.
///
/// `from` is that region's id during the tick, `to` the id of the region holding the entity at
/// the end of the tick. Ids are canonical (see [`RegionId`]), so `from == to` when the entity
/// only grew its own region without changing the region's smallest section.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Crossing {
    /// The tick it happened in.
    pub tick: u64,
    /// [`Entity::id`] of the entity.
    pub entity: u64,
    /// The region that ticked it.
    pub from: RegionId,
    /// The region holding it at the end of the tick.
    pub to: RegionId,
}

/// One region as the global phase sees it: no access to its entities.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RegionSummary {
    /// The region.
    pub id: RegionId,
    /// Entities it owns.
    pub entities: u32,
    /// Live sections it owns.
    pub sections: u32,
    /// Lowest section coordinates it owns.
    pub min: SectionKey,
    /// Highest section coordinates it owns.
    pub max: SectionKey,
}

/// Reserved buffer space, as a fingerprint for steady-state checks. Two equal values mean no
/// buffer this crate owns grew or shrank in between.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Reserved {
    /// Region slots (alive or kept for reuse).
    pub slots: usize,
    /// Elements reserved in all region buffers.
    pub region_elems: usize,
    /// Elements reserved in the engine's own scratch buffers.
    pub engine_elems: usize,
    /// Largest capacity the section map has had (a growth here means it reallocated).
    pub map_capacity: usize,
    /// Approximate bytes behind all of the above.
    pub approx_bytes: usize,
}

/// Where a region's closure sends messages from.
pub struct Outbox<'a, M> {
    from: Option<RegionId>,
    buf: &'a mut Vec<Envelope<M>>,
}

impl<M> Outbox<'_, M> {
    /// Queues `msg` for `target`. It is routed after this tick's settle and is in the
    /// recipient's inbox at its next tick.
    #[inline]
    pub fn send(&mut self, target: Target, msg: M) {
        self.buf.push(Envelope { from: self.from, target, msg });
    }

    /// Messages queued so far this tick (from this sender).
    pub fn len(&self) -> usize {
        self.buf.len()
    }

    /// True if nothing is queued.
    pub fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }
}

/// Read-only facts about the ticking region.
pub struct RegionInfo<'a> {
    id: RegionId,
    slot: u32,
    tick: u64,
    sections: &'a [SectionKey],
    map: &'a Map,
    cfg: Config,
}

impl RegionInfo<'_> {
    /// This region's id.
    #[inline]
    pub fn id(&self) -> RegionId {
        self.id
    }

    /// The tick being run.
    #[inline]
    pub fn tick(&self) -> u64 {
        self.tick
    }

    /// The sections this region owns.
    #[inline]
    pub fn sections(&self) -> &[SectionKey] {
        self.sections
    }

    /// The configuration.
    #[inline]
    pub fn config(&self) -> &Config {
        &self.cfg
    }

    /// True if this region owns the section containing `t`. Entities this region holds on
    /// such tiles stay with it after the tick; the rest are handed on.
    #[inline]
    pub fn owns_tile(&self, t: Tile) -> bool {
        self.owns_section(self.cfg.section_of(t))
    }

    /// True if this region owns section `k`.
    #[inline]
    pub fn owns_section(&self, k: SectionKey) -> bool {
        self.map.get(&k).is_some_and(|i| i.owner == self.slot)
    }
}

/// What a region's closure gets. The fields are separate so they can be borrowed separately
/// (iterate `entities` while sending through `out`).
pub struct RegionCtx<'a, E, M> {
    /// This region's entities in its deterministic order. The closure may change, add,
    /// remove and reorder them. After the tick every entity whose tile is outside this
    /// region's sections is handed to the owner of its tile, or founds a new section.
    pub entities: &'a mut Vec<E>,
    /// Messages delivered to this region since its last tick, in routing order.
    pub inbox: &'a [Envelope<M>],
    /// Where to send messages.
    pub out: Outbox<'a, M>,
    /// Facts about this region.
    pub region: RegionInfo<'a>,
}

/// Where the global phase spawns entities.
pub struct Spawner<'a, E> {
    buf: &'a mut Vec<E>,
}

impl<E> Spawner<'_, E> {
    /// Adds `e`. It is placed in the region owning its tile (or a new section) right after
    /// the global phase, and ticks with that region next tick.
    #[inline]
    pub fn spawn(&mut self, e: E) {
        self.buf.push(e);
    }
}

/// Read-only view of the region structure for the global phase.
pub struct WorldView<'a> {
    tick: u64,
    regions: &'a [RegionSummary],
    map: &'a Map,
    canon: &'a [SectionKey],
    cfg: Config,
}

impl WorldView<'_> {
    /// The tick being run.
    pub fn tick(&self) -> u64 {
        self.tick
    }

    /// Every region, ascending by id, as of the end of this tick's settle.
    pub fn regions(&self) -> &[RegionSummary] {
        self.regions
    }

    /// The region owning `t`'s section, if any.
    pub fn owner_of(&self, t: Tile) -> Option<RegionId> {
        self.map.get(&self.cfg.section_of(t)).map(|i| RegionId(self.canon[i.owner as usize]))
    }
}

/// What the global phase gets.
pub struct GlobalCtx<'a, E, M> {
    /// Messages addressed to the global phase, or to tiles and areas no region owned, since
    /// the last global phase, in routing order.
    pub inbox: &'a [Envelope<M>],
    /// Where to send messages (they are routed at the end of this tick, after the regions').
    pub out: Outbox<'a, M>,
    /// Where to spawn entities.
    pub spawn: Spawner<'a, E>,
    /// The region structure.
    pub world: WorldView<'a>,
}

/// A read-only look at one region between ticks.
pub struct RegionView<'a, E, M> {
    /// The region.
    pub id: RegionId,
    /// Its entities in order.
    pub entities: &'a [E],
    /// Its sections in order.
    pub sections: &'a [SectionKey],
    /// Messages waiting for its next tick, in routing order.
    pub inbox: &'a [Envelope<M>],
}

/// Shared, read-only inputs of the parallel phase.
struct Env<'a> {
    map: &'a Map,
    canon: &'a [SectionKey],
    cfg: Config,
    tick: u64,
}

/// The regionised world: entities of type `E`, messages of type `M`, global state `G`.
///
/// Its `&self` methods take no lock and change nothing, so they may be called from inside
/// [`Regions::visit_regions`] and, when `E`, `M` and `G` are `Sync` (which makes `Regions`
/// `Sync`), from several threads at once.
pub struct Regions<E, M = (), G = ()> {
    cfg: Config,
    tick: u64,
    map: Map,
    slots: Vec<Region<E, M>>,
    free: Vec<u32>,
    global: G,
    global_inbox: Vec<Envelope<M>>,
    /// Messages waiting to be routed (external posts, region outboxes, global posts).
    posts: Vec<Envelope<M>>,
    spawns: Vec<E>,
    movers: Vec<Mover<E>>,
    new_secs: Vec<(SectionKey, u32)>,
    /// (entities, slot) of every live region, in the order they are handed to workers.
    order: Vec<(usize, u32)>,
    /// (slot, position in `order`), ascending by slot: how the workers' list is built.
    slot_order: Vec<(u32, u32)>,
    uf: Vec<u32>,
    uf_touched: Vec<u32>,
    owners: Vec<u32>,
    groups: Vec<(u32, u32)>,
    vacant: Vec<u32>,
    /// Slots whose sections, liveness or id may have changed in this settle.
    changed: Vec<u32>,
    /// Sections released in this settle.
    released: Vec<SectionKey>,
    /// (owner slot, live section within the merge radius of a released one).
    seeds: Vec<(u32, SectionKey)>,
    /// Split search: a union-find over the seeds' labels, the open labels of each group, one
    /// stack per label, and the sections reached as (key, label, local index).
    lab: Vec<u32>,
    lab_open: Vec<u32>,
    stacks: Vec<Vec<SectionKey>>,
    visited: Vec<(SectionKey, u32, u32)>,
    /// (local index, key, destination slot) of the sections a split moves.
    split_secs: Vec<(u32, SectionKey, u32)>,
    /// (position, destination slot) of the entities a split moves, descending position.
    split_moves: Vec<(u32, u32)>,
    split_ents: Vec<E>,
    comp_count: Vec<u64>,
    comp_slot: Vec<u32>,
    recipients: Vec<u32>,
    summaries: Vec<RegionSummary>,
    mark: u32,
    msg_stamp: u64,
    map_cap_max: usize,
    /// Canonical id (smallest section) of each slot's region, valid for live slots after a settle.
    canon: Vec<SectionKey>,
    /// Live slots in ascending canonical id: the fixed order of every serial step.
    by_id: Vec<u32>,
    /// Scratch for merges: (smallest section, slot, entities).
    merge_members: Vec<(SectionKey, u32, usize)>,
    crossings: Vec<Crossing>,
    crossing_keys: Vec<SectionKey>,
    /// Regions, slots and section keys the serial bookkeeping has walked (a cost counter for
    /// the tests: region visits of the release step, and the id list and boxes kept up).
    walked: u64,
    /// Use the full re-search (every region, every section) instead of the incremental split:
    /// the reference the incremental split is tested against.
    #[cfg(test)]
    full_split: bool,
    /// Splits in which the piece left unsearched did not keep the slot (coverage counter).
    #[cfg(test)]
    open_moved: u64,
}

impl<E: Entity, M, G> Regions<E, M, G> {
    /// An empty world. Panics if `cfg` is out of range.
    pub fn new(cfg: Config, global: G) -> Self {
        if let Err(e) = cfg.validate() {
            panic!("knox-region: {e}");
        }
        Self {
            cfg,
            tick: 0,
            map: Map::default(),
            slots: Vec::new(),
            free: Vec::new(),
            global,
            global_inbox: Vec::new(),
            posts: Vec::new(),
            spawns: Vec::new(),
            movers: Vec::new(),
            new_secs: Vec::new(),
            order: Vec::new(),
            slot_order: Vec::new(),
            uf: Vec::new(),
            uf_touched: Vec::new(),
            owners: Vec::new(),
            groups: Vec::new(),
            vacant: Vec::new(),
            changed: Vec::new(),
            released: Vec::new(),
            seeds: Vec::new(),
            lab: Vec::new(),
            lab_open: Vec::new(),
            stacks: Vec::new(),
            visited: Vec::new(),
            split_secs: Vec::new(),
            split_moves: Vec::new(),
            split_ents: Vec::new(),
            comp_count: Vec::new(),
            comp_slot: Vec::new(),
            recipients: Vec::new(),
            summaries: Vec::new(),
            mark: 0,
            msg_stamp: 0,
            map_cap_max: 0,
            canon: Vec::new(),
            by_id: Vec::new(),
            merge_members: Vec::new(),
            crossings: Vec::new(),
            crossing_keys: Vec::new(),
            walked: 0,
            #[cfg(test)]
            full_split: false,
            #[cfg(test)]
            open_moved: 0,
        }
    }

    /// The configuration.
    pub fn config(&self) -> &Config {
        &self.cfg
    }

    /// Ticks run so far.
    pub fn tick_count(&self) -> u64 {
        self.tick
    }

    /// The global state.
    pub fn global(&self) -> &G {
        &self.global
    }

    /// The global state, for changes between ticks.
    pub fn global_mut(&mut self) -> &mut G {
        &mut self.global
    }

    /// Messages waiting for the next global phase.
    pub fn global_inbox(&self) -> &[Envelope<M>] {
        &self.global_inbox
    }

    /// Regions alive.
    pub fn region_count(&self) -> usize {
        self.slots.len() - self.free.len()
    }

    /// Live sections.
    pub fn section_count(&self) -> usize {
        self.map.len()
    }

    /// Entities in all regions.
    pub fn entity_count(&self) -> usize {
        self.by_id.iter().map(|&s| self.slots[s as usize].entities.len()).sum()
    }

    /// The region owning the section of `t`, if any.
    pub fn owner_of(&self, t: Tile) -> Option<RegionId> {
        self.map.get(&self.cfg.section_of(t)).map(|i| RegionId(self.canon[i.owner as usize]))
    }

    /// Calls `f` for every region, ascending by id. `f` may call any `&self` method of this
    /// world, `visit_regions` included.
    pub fn visit_regions(&self, mut f: impl FnMut(RegionView<'_, E, M>)) {
        for &s in &self.by_id {
            let r = &self.slots[s as usize];
            f(RegionView {
                id: RegionId(self.canon[s as usize]),
                entities: &r.entities,
                sections: &r.sec.keys,
                inbox: &r.inbox,
            });
        }
    }

    /// The crossing log of the last tick: every entity the settle handed on, in the order it
    /// was placed (ascending id of the region it left, then the order that region left it in).
    /// The buffer is reused from tick to tick.
    pub fn crossings(&self) -> &[Crossing] {
        &self.crossings
    }

    /// Adds one entity and places it at once (in the region owning its tile, a region its new
    /// section joins, or a new region).
    ///
    /// Cost: an entity whose section is live is placed without walking any region or region
    /// list. One that creates a section costs a look at that section's neighbours, plus, when
    /// it founds a region, merges regions or lowers a region's id, a binary search and a
    /// shift of the id list (no sort). [`Regions::spawn_all`] places many at the price of one
    /// such pass and is still the way to load a world.
    pub fn spawn(&mut self, e: E) {
        self.spawn_all(std::iter::once(e));
    }

    /// Adds entities in iteration order and places them.
    ///
    /// If a spawn joins two regions, the messages already waiting for the region that is
    /// absorbed are appended after the survivor's (inside a tick this cannot happen: inboxes
    /// are empty while the structure changes).
    pub fn spawn_all(&mut self, it: impl IntoIterator<Item = E>) {
        for e in it {
            let key = self.cfg.section_of(e.tile());
            self.movers.push(Mover { key, origin: NEW, from: RegionId(SectionKey::default()), e });
        }
        let mut st = TickStats::default();
        self.settle(false, &mut st);
    }

    /// Queues a message from outside the tick. It is routed when the next tick starts, after
    /// the messages routed at the end of the previous tick.
    pub fn post(&mut self, target: Target, msg: M) {
        self.posts.push(Envelope { from: None, target, msg });
    }

    /// Reserved buffer space (see [`Reserved`]).
    pub fn reserved(&self) -> Reserved {
        let mut region_elems = 0;
        let mut bytes = 0;
        for r in &self.slots {
            region_elems += r.reserved();
            bytes += r.reserved_bytes();
        }
        let stack_elems: usize = self.stacks.iter().map(Vec::capacity).sum();
        let engine_elems = self.free.capacity()
            + self.global_inbox.capacity()
            + self.posts.capacity()
            + self.spawns.capacity()
            + self.movers.capacity()
            + self.new_secs.capacity()
            + self.order.capacity()
            + self.slot_order.capacity()
            + self.uf.capacity()
            + self.uf_touched.capacity()
            + self.owners.capacity()
            + self.groups.capacity()
            + self.vacant.capacity()
            + self.changed.capacity()
            + self.released.capacity()
            + self.seeds.capacity()
            + self.lab.capacity()
            + self.lab_open.capacity()
            + self.stacks.capacity()
            + stack_elems
            + self.visited.capacity()
            + self.split_secs.capacity()
            + self.split_moves.capacity()
            + self.split_ents.capacity()
            + self.comp_count.capacity()
            + self.comp_slot.capacity()
            + self.recipients.capacity()
            + self.summaries.capacity()
            + self.canon.capacity()
            + self.by_id.capacity()
            + self.merge_members.capacity()
            + self.crossings.capacity()
            + self.crossing_keys.capacity();
        bytes += (self.global_inbox.capacity() + self.posts.capacity()) * size_of::<Envelope<M>>()
            + (self.spawns.capacity() + self.split_ents.capacity()) * size_of::<E>()
            + self.movers.capacity() * size_of::<Mover<E>>()
            + self.summaries.capacity() * size_of::<RegionSummary>()
            + self.crossings.capacity() * size_of::<Crossing>()
            + (self.canon.capacity() + self.crossing_keys.capacity() + self.released.capacity() + stack_elems)
                * size_of::<SectionKey>()
            + self.merge_members.capacity() * size_of::<(SectionKey, u32, usize)>()
            + self.stacks.capacity() * size_of::<Vec<SectionKey>>()
            + (self.new_secs.capacity() + self.seeds.capacity() + self.visited.capacity() + self.split_secs.capacity())
                * 16
            + (self.order.capacity() + self.comp_count.capacity()) * 8
            + (self.slot_order.capacity() + self.split_moves.capacity()) * 8
            + (self.free.capacity()
                + self.uf.capacity()
                + self.uf_touched.capacity()
                + self.owners.capacity()
                + self.vacant.capacity()
                + self.changed.capacity()
                + self.lab.capacity()
                + self.lab_open.capacity()
                + self.comp_slot.capacity()
                + self.recipients.capacity()
                + self.by_id.capacity())
                * 4
            + self.groups.capacity() * 8
            + self.map_cap_max * (size_of::<SectionKey>() + size_of::<Info>() + 1)
            + self.slots.capacity() * size_of::<Region<E, M>>();
        Reserved {
            slots: self.slots.len(),
            region_elems,
            engine_elems,
            map_capacity: self.map_cap_max,
            approx_bytes: bytes,
        }
    }

    /// Checks every structural invariant; returns the first violation found.
    ///
    /// - every live section is listed by exactly one live region, at the index the map says;
    /// - every entity stands in a section its region owns;
    /// - a section with no entity is lingering (ended empty for `1..=linger_ticks` ticks), and
    ///   a section with an entity has a linger count of 0;
    /// - sections within `merge_radius` of each other have the same owner;
    /// - every region is one connected group of sections, and owns at least one;
    /// - every region's id is its smallest section and its bounding box is exact;
    /// - the id-ordered list holds exactly the live regions, in order;
    /// - dead slots hold nothing and are exactly the free list.
    pub fn audit(&self) -> Result<(), String> {
        let rm = self.cfg.merge_radius as i32;
        let mut listed = 0usize;
        let mut alive = 0usize;
        let mut per_section: HashMap<SectionKey, u32> = HashMap::new();
        for (s, r) in self.slots.iter().enumerate() {
            let s32 = s as u32;
            if !r.alive {
                if !r.entities.is_empty() || r.sec.len() != 0 || !r.inbox.is_empty() {
                    return Err(format!("dead slot {s} still holds entities, sections or messages"));
                }
                continue;
            }
            alive += 1;
            let n = r.sec.len();
            if n == 0 {
                return Err(format!("region {s} owns no section"));
            }
            if r.sec.counts.len() != n || r.sec.arrived.len() != n || r.sec.idle.len() != n {
                return Err(format!("region {s}: section counters out of step with its list"));
            }
            for (l, &k) in r.sec.keys.iter().enumerate() {
                match self.map.get(&k) {
                    None => return Err(format!("region {s} lists {k:?}, which the map does not have")),
                    Some(i) if i.owner != s32 || i.local as usize != l => {
                        return Err(format!(
                            "region {s} lists {k:?} at {l}; the map says owner {} index {}",
                            i.owner, i.local
                        ));
                    }
                    Some(_) => {}
                }
                if k.x < r.min.x || k.y < r.min.y || k.x > r.max.x || k.y > r.max.y {
                    return Err(format!("region {s}: {k:?} is outside its bounding box"));
                }
            }
            listed += n;
            for e in &r.entities {
                let k = self.cfg.section_of(e.tile());
                match self.map.get(&k) {
                    Some(i) if i.owner == s32 => *per_section.entry(k).or_insert(0) += 1,
                    Some(i) => {
                        return Err(format!(
                            "an entity of region {s} stands in {k:?}, owned by region {}",
                            i.owner
                        ));
                    }
                    None => return Err(format!("an entity of region {s} stands in {k:?}, which is not live")),
                }
            }
            for (l, &k) in r.sec.keys.iter().enumerate() {
                let idle = r.sec.idle[l];
                if per_section.get(&k).copied().unwrap_or(0) == 0 {
                    if idle == 0 || idle > self.cfg.linger_ticks {
                        return Err(format!("region {s}: {k:?} is empty and not lingering (idle {idle})"));
                    }
                } else if idle != 0 {
                    return Err(format!(
                        "region {s}: {k:?} holds an entity but its linger count is {idle} (it restarts at 0)"
                    ));
                }
            }
            let own: HashSet<SectionKey> = r.sec.keys.iter().copied().collect();
            if own.len() != n {
                return Err(format!("region {s} lists a section twice"));
            }
            let mut seen = HashSet::new();
            let mut stack = vec![r.sec.keys[0]];
            seen.insert(r.sec.keys[0]);
            while let Some(k) = stack.pop() {
                for dy in -rm..=rm {
                    for dx in -rm..=rm {
                        let nk = k.offset(dx, dy);
                        if own.contains(&nk) && seen.insert(nk) {
                            stack.push(nk);
                        }
                    }
                }
            }
            if seen.len() != n {
                return Err(format!("region {s} is not connected ({} of {n} sections reachable)", seen.len()));
            }
        }
        if listed != self.map.len() {
            return Err(format!("the map has {} sections, regions list {listed}", self.map.len()));
        }
        for (k, i) in &self.map {
            for dy in -rm..=rm {
                for dx in -rm..=rm {
                    let nk = k.offset(dx, dy);
                    if let Some(j) = self.map.get(&nk) {
                        if j.owner != i.owner {
                            return Err(format!(
                                "{k:?} (region {}) and {nk:?} (region {}) are within the merge radius",
                                i.owner, j.owner
                            ));
                        }
                    }
                }
            }
        }
        let mut ids: Vec<(SectionKey, u32)> = Vec::new();
        for (s, r) in self.slots.iter().enumerate() {
            if r.alive {
                let want = min_key(&r.sec.keys);
                if self.canon[s] != want {
                    return Err(format!("region in slot {s}: id {:?}, smallest section {want:?}", self.canon[s]));
                }
                let lo = SectionKey::new(
                    r.sec.keys.iter().map(|k| k.x).min().unwrap_or(0),
                    r.sec.keys.iter().map(|k| k.y).min().unwrap_or(0),
                );
                let hi = SectionKey::new(
                    r.sec.keys.iter().map(|k| k.x).max().unwrap_or(0),
                    r.sec.keys.iter().map(|k| k.y).max().unwrap_or(0),
                );
                if r.stale || r.first != want || r.min != lo || r.max != hi {
                    return Err(format!("region in slot {s}: its kept smallest section or bounding box is out of date"));
                }
                ids.push((want, s as u32));
            }
        }
        ids.sort_unstable();
        if ids.iter().map(|&(_, s)| s).ne(self.by_id.iter().copied()) {
            return Err("the id-ordered region list is stale".into());
        }
        if !self.changed.is_empty() {
            return Err(format!("{} changed regions were never published", self.changed.len()));
        }
        for (s, r) in self.slots.iter().enumerate() {
            if r.listed != r.alive || r.queued {
                return Err(format!("slot {s}: bookkeeping flags out of step (listed {}, queued {})", r.listed, r.queued));
            }
        }
        let mut free = HashSet::new();
        for &f in &self.free {
            if !free.insert(f) {
                return Err(format!("slot {f} is on the free list twice"));
            }
            if self.slots[f as usize].alive {
                return Err(format!("live region {f} is on the free list"));
            }
        }
        if free.len() + alive != self.slots.len() {
            return Err(format!(
                "{} slots: {alive} alive and {} free",
                self.slots.len(),
                free.len()
            ));
        }
        Ok(())
    }

    /// A digest of the whole world state: tick, configuration, global state, every region in
    /// ascending id (id, sections in order with their linger counters, entities in order, inbox
    /// in order), the global inbox and queued posts. Storage slots and the free list are not
    /// state: no result depends on them.
    pub fn state_hash(&self) -> u64
    where
        E: StateHash,
        M: StateHash,
        G: StateHash,
    {
        let mut h = fold(0x6B6E_6F78_2D72_6567, self.tick);
        h = fold(
            h,
            self.cfg.section_shift as u64
                | (self.cfg.merge_radius as u64) << 8
                | (self.cfg.linger_ticks as u64) << 16,
        );
        h = fold(h, self.global.state_hash());
        for &s in &self.by_id {
            let r = &self.slots[s as usize];
            h = fold(fold(h, self.canon[s as usize].packed()), r.sec.len() as u64);
            for l in 0..r.sec.len() {
                h = fold(fold(h, r.sec.keys[l].packed()), r.sec.idle[l] as u64);
            }
            h = fold(h, r.entities.len() as u64);
            for e in &r.entities {
                h = fold(h, e.state_hash());
            }
            h = fold(h, r.inbox.len() as u64);
            for env in &r.inbox {
                h = hash_env(h, env);
            }
        }
        h = fold(h, self.global_inbox.len() as u64);
        for env in &self.global_inbox {
            h = hash_env(h, env);
        }
        h = fold(h, self.posts.len() as u64);
        for env in &self.posts {
            h = hash_env(h, env);
        }
        h
    }

    /// Puts slot `s` on this settle's list of changed slots (once).
    fn touch(&mut self, s: u32) {
        let r = &mut self.slots[s as usize];
        if !r.queued {
            r.queued = true;
            self.changed.push(s);
        }
    }

    /// Takes a free slot or makes a new one, and marks it alive.
    fn alloc(&mut self) -> u32 {
        let s = if let Some(s) = self.free.pop() {
            s
        } else {
            let s = self.slots.len() as u32;
            self.slots.push(Region::new());
            self.uf.push(s);
            self.canon.push(SectionKey::default());
            s
        };
        self.slots[s as usize].alive = true;
        self.touch(s);
        s
    }

    /// Kills slot `s` (its buffers must already be empty or disposable) and frees it.
    fn release_slot(&mut self, s: u32) {
        self.slots[s as usize].reset();
        self.free.push(s);
        self.touch(s);
    }

    /// The smallest section of the region in slot `s`, exact (rescanning it if a section on
    /// its edge left in this settle).
    fn first_key(&mut self, s: u32) -> SectionKey {
        let r = &mut self.slots[s as usize];
        self.walked += r.refresh();
        r.first
    }

    /// A fresh visit stamp for a split search.
    fn next_mark(&mut self) -> u32 {
        self.mark = self.mark.wrapping_add(1);
        if self.mark == 0 {
            for i in self.map.values_mut() {
                i.mark = 0;
            }
            self.mark = 1;
        }
        self.mark
    }

    /// Moves everything region `m` owns into region `s` and frees `m`.
    fn merge_into(&mut self, s: u32, m: u32) {
        {
            let (rs, rm) = pair(&mut self.slots, s as usize, m as usize);
            for l in 0..rm.sec.len() {
                let key = rm.sec.keys[l];
                let local = rs.add_section(key, rm.sec.counts[l], rm.sec.arrived[l], rm.sec.idle[l]);
                if let Some(i) = self.map.get_mut(&key) {
                    i.owner = s;
                    i.local = local;
                }
            }
            rm.sec.clear();
            rs.entities.append(&mut rm.entities);
            rs.inbox.append(&mut rm.inbox);
            rs.outbox.append(&mut rm.outbox);
            rs.leavers.append(&mut rm.leavers);
        }
        self.touch(s);
        self.release_slot(m);
    }

    /// Step 6: splits the regions that may have come apart. Connectivity can only break where
    /// a section was released, so the searches start from the live sections within the merge
    /// radius of the released ones (the seeds): every piece a region falls into holds at least
    /// one seed (the region was connected before, so each piece touched a released section).
    /// Each region's split touches only that region and takes fresh slots for its pieces, so
    /// the order the regions are taken in (by slot) decides only which free slots the pieces
    /// get, and no result depends on slots.
    fn split_from_seeds(&mut self, st: &mut TickStats) {
        if self.released.is_empty() {
            return;
        }
        let rm = self.cfg.merge_radius as i32;
        self.seeds.clear();
        for i in 0..self.released.len() {
            let key = self.released[i];
            for dy in -rm..=rm {
                for dx in -rm..=rm {
                    let nk = key.offset(dx, dy);
                    st.split_work += 1;
                    if let Some(info) = self.map.get(&nk) {
                        self.seeds.push((info.owner, nk));
                    }
                }
            }
        }
        // By owner, then by section: each region's seeds in one canonical run.
        self.seeds.sort_unstable();
        self.seeds.dedup();
        let mut a = 0;
        while a < self.seeds.len() {
            let owner = self.seeds[a].0;
            let mut b = a + 1;
            while b < self.seeds.len() && self.seeds[b].0 == owner {
                b += 1;
            }
            // One seed: the region is still connected.
            if b - a >= 2 {
                self.split_region(owner, a, b, st);
            }
            a = b;
        }
    }

    /// Splits region `c` if its seeds `self.seeds[a..b]` (sorted by section) fall into more
    /// than one piece.
    ///
    /// One search per seed runs, one section at a time in turn, and two searches that meet
    /// join. It stops as soon as all searches have joined (the region is whole) or all but one
    /// group of searches have run out: each exhausted group is then a whole piece, and the
    /// rest of the region is the last piece. So the search covers the pieces that break off,
    /// not the region they leave.
    ///
    /// The piece with the most entities keeps the slot and its entities' order (ties: the
    /// piece left unsearched, then the first seed's). The others move to new slots, keeping
    /// their sections and entities in their old relative order.
    fn split_region(&mut self, c: u32, a: usize, b: usize, st: &mut TickStats) {
        let rm = self.cfg.merge_radius as i32;
        let k = b - a;
        let stamp = self.next_mark();
        self.lab.clear();
        self.lab_open.clear();
        self.visited.clear();
        while self.stacks.len() < k {
            self.stacks.push(Vec::new());
        }
        for i in 0..k {
            let key = self.seeds[a + i].1;
            let info = self.map.get_mut(&key).expect("a seed is live");
            info.mark = stamp;
            info.comp = i as u32;
            let local = info.local;
            self.lab.push(i as u32);
            self.lab_open.push(1);
            self.stacks[i].clear();
            self.stacks[i].push(key);
            self.visited.push((key, i as u32, local));
        }
        let (mut groups, mut open) = (k, k);
        'search: while groups > 1 && open > 1 {
            let mut progressed = false;
            for i in 0..k {
                let Some(key) = self.stacks[i].pop() else { continue };
                progressed = true;
                let li = i as u32;
                for dy in -rm..=rm {
                    for dx in -rm..=rm {
                        let nk = key.offset(dx, dy);
                        if nk == key {
                            continue;
                        }
                        st.split_work += 1;
                        let Some(ni) = self.map.get_mut(&nk) else { continue };
                        if ni.owner != c {
                            continue;
                        }
                        if ni.mark != stamp {
                            ni.mark = stamp;
                            ni.comp = li;
                            let local = ni.local;
                            self.stacks[i].push(nk);
                            self.visited.push((nk, li, local));
                            continue;
                        }
                        let other = ni.comp;
                        let (ra, rb) = (uf_find(&mut self.lab, li), uf_find(&mut self.lab, other));
                        if ra == rb {
                            continue;
                        }
                        // Two searches met: one piece. (An exhausted group is never met: every
                        // neighbour of its sections already carries one of its labels.)
                        let (lo, hi) = if ra < rb { (ra, rb) } else { (rb, ra) };
                        let (oa, ob) = (self.lab_open[lo as usize], self.lab_open[hi as usize]);
                        self.lab[hi as usize] = lo;
                        self.lab_open[lo as usize] = oa + ob;
                        self.lab_open[hi as usize] = 0;
                        open -= (oa > 0) as usize + (ob > 0) as usize - (oa + ob > 0) as usize;
                        groups -= 1;
                        if groups == 1 {
                            break 'search;
                        }
                    }
                }
                if self.stacks[i].is_empty() {
                    let root = uf_find(&mut self.lab, li) as usize;
                    self.lab_open[root] -= 1;
                    if self.lab_open[root] == 0 {
                        open -= 1;
                    }
                }
                if open <= 1 {
                    break 'search;
                }
            }
            if !progressed {
                break;
            }
        }
        if groups == 1 {
            return;
        }
        st.splits += (groups - 1) as u32;

        // Each label's group, flattened; entities per exhausted group from the section counts.
        for i in 0..k {
            let r = uf_find(&mut self.lab, i as u32);
            self.lab[i] = r;
        }
        let total = self.slots[c as usize].entities.len() as u64;
        self.comp_count.clear();
        self.comp_count.resize(k, 0);
        let mut closed_sum = 0u64;
        for v in 0..self.visited.len() {
            let (_, label, local) = self.visited[v];
            let root = self.lab[label as usize] as usize;
            if self.lab_open[root] == 0 {
                let n = self.slots[c as usize].sec.counts[local as usize] as u64;
                self.comp_count[root] += n;
                closed_sum += n;
            }
        }
        let open_root = (0..k).find(|&i| self.lab[i] == i as u32 && self.lab_open[i] > 0);
        if let Some(o) = open_root {
            self.comp_count[o] = total.checked_sub(closed_sum).expect("knox-region: section counts out of step");
        }
        let mut keep = open_root.unwrap_or_else(|| (0..k).find(|&i| self.lab[i] == i as u32).expect("a group"));
        for i in 0..k {
            if self.lab[i] == i as u32 && self.lab_open[i] == 0 && self.comp_count[i] > self.comp_count[keep] {
                keep = i;
            }
        }

        // New slots for the pieces that move, in seed order.
        self.comp_slot.clear();
        self.comp_slot.resize(k, NEW);
        for i in 0..k {
            if self.lab[i] == i as u32 && i != keep {
                let s = self.alloc();
                self.comp_slot[i] = s;
            }
        }

        // The sections that move: the exhausted pieces' from the search, and the unsearched
        // piece's, if it moves, as every section of the region no exhausted piece holds.
        self.split_secs.clear();
        for v in 0..self.visited.len() {
            let (key, label, local) = self.visited[v];
            let root = self.lab[label as usize] as usize;
            if self.lab_open[root] == 0 && root != keep {
                self.split_secs.push((local, key, self.comp_slot[root]));
            }
        }
        if let Some(o) = open_root.filter(|&o| o != keep) {
            #[cfg(test)]
            {
                self.open_moved += 1;
            }
            let dest = self.comp_slot[o];
            for l in 0..self.slots[c as usize].sec.len() {
                let key = self.slots[c as usize].sec.keys[l];
                let i = self.map[&key];
                st.split_work += 1;
                let in_closed = i.mark == stamp && self.lab_open[self.lab[i.comp as usize] as usize] == 0;
                if !in_closed {
                    self.split_secs.push((l as u32, key, dest));
                }
            }
        }
        // In the region's list order: each moving piece keeps its sections' relative order.
        self.split_secs.sort_unstable();
        let mut moving = 0u64;
        for v in 0..self.split_secs.len() {
            let (l, key, dest) = self.split_secs[v];
            let (cnt, arr, idle) = {
                let sec = &self.slots[c as usize].sec;
                (sec.counts[l as usize], sec.arrived[l as usize], sec.idle[l as usize])
            };
            moving += cnt as u64;
            let local = self.slots[dest as usize].add_section(key, cnt, arr, idle);
            let i = self.map.get_mut(&key).expect("a moving section is live");
            i.owner = dest;
            i.local = local;
            st.split_work += 1;
        }
        // Out of the region, highest index first, so a swap_remove only ever moves a section
        // that stays.
        for v in (0..self.split_secs.len()).rev() {
            let l = self.split_secs[v].0 as usize;
            if let Some(moved) = self.slots[c as usize].remove_section(l) {
                if let Some(i) = self.map.get_mut(&moved) {
                    i.local = l as u32;
                }
            }
        }
        self.touch(c);

        // The entities that move: look from the last entity back until all `moving` of them
        // are found, then deal the tail out again in order (stayers back, so the region keeps
        // its order; movers to their pieces, in their old relative order).
        if moving == 0 {
            return;
        }
        self.split_moves.clear();
        let mut p;
        {
            let r = &self.slots[c as usize];
            p = r.entities.len();
            let mut last: Option<(SectionKey, u32)> = None;
            let mut found = 0u64;
            while found < moving {
                p = p.checked_sub(1).expect("knox-region: section counts out of step with the entities");
                let key = self.cfg.section_of(r.entities[p].tile());
                let owner = match last {
                    Some((lk, o)) if lk == key => o,
                    _ => {
                        let o = self.map.get(&key).expect("an entity's section is live").owner;
                        last = Some((key, o));
                        o
                    }
                };
                st.split_work += 1;
                if owner != c {
                    self.split_moves.push((p as u32, owner));
                    found += 1;
                }
            }
        }
        self.split_ents.extend(self.slots[c as usize].entities.drain(p..));
        let mut next = self.split_moves.len();
        for (j, e) in self.split_ents.drain(..).enumerate() {
            st.split_work += 1;
            if next > 0 && self.split_moves[next - 1].0 as usize == p + j {
                next -= 1;
                self.slots[self.split_moves[next].1 as usize].entities.push(e);
            } else {
                self.slots[c as usize].entities.push(e);
            }
        }
    }

    /// The reference for the incremental split: a full re-search of every live region (each
    /// one searched over all its sections, as the crate did before the incremental split).
    #[cfg(test)]
    fn split_all_fully(&mut self, st: &mut TickStats) {
        let n = self.slots.len();
        for s in 0..n {
            if self.slots[s].alive && self.slots[s].sec.len() > 0 {
                self.split_fully(s as u32, st);
            }
        }
    }

    /// Splits region `c` into its connected components by searching all of it. The component
    /// with the most entities keeps the slot (ties: the first found); every section is pushed
    /// again and every entity walked twice. Counts its work like the incremental split.
    #[cfg(test)]
    fn split_fully(&mut self, c: u32, st: &mut TickStats) {
        let rm = self.cfg.merge_radius as i32;
        let stamp = self.next_mark();
        let mut comps = 0u32;
        let n = self.slots[c as usize].sec.len();
        let mut queue = Vec::new();
        for l in 0..n {
            let key = self.slots[c as usize].sec.keys[l];
            {
                let i = self.map.get_mut(&key).expect("a listed section is in the map");
                if i.mark == stamp {
                    continue;
                }
                i.mark = stamp;
                i.comp = comps;
            }
            queue.push(key);
            while let Some(k) = queue.pop() {
                for dy in -rm..=rm {
                    for dx in -rm..=rm {
                        let nk = k.offset(dx, dy);
                        st.split_work += 1;
                        if let Some(ni) = self.map.get_mut(&nk) {
                            if ni.owner == c && ni.mark != stamp {
                                ni.mark = stamp;
                                ni.comp = comps;
                                queue.push(nk);
                            }
                        }
                    }
                }
            }
            comps += 1;
        }
        if comps <= 1 {
            return;
        }
        st.splits += comps - 1;
        let mut count = vec![0u64; comps as usize];
        for e in &self.slots[c as usize].entities {
            st.split_work += 1;
            count[self.map[&self.cfg.section_of(e.tile())].comp as usize] += 1;
        }
        let mut keep = 0usize;
        for i in 1..comps as usize {
            if count[i] > count[keep] {
                keep = i;
            }
        }
        let mut dest = Vec::new();
        for i in 0..comps as usize {
            dest.push(if i == keep { c } else { self.alloc() });
        }
        let secs: Vec<(SectionKey, u32, u32, u32)> = {
            let sec = &self.slots[c as usize].sec;
            (0..sec.len()).map(|l| (sec.keys[l], sec.counts[l], sec.arrived[l], sec.idle[l])).collect()
        };
        self.slots[c as usize].sec.clear();
        for (key, cnt, arr, idle) in secs {
            st.split_work += 1;
            let d = dest[self.map[&key].comp as usize];
            let local = self.slots[d as usize].add_section(key, cnt, arr, idle);
            let i = self.map.get_mut(&key).expect("a listed section is in the map");
            i.owner = d;
            i.local = local;
        }
        let mut taken = Vec::new();
        {
            let r = &mut self.slots[c as usize];
            let mut w = 0;
            for i in 0..r.entities.len() {
                st.split_work += 1;
                if self.map[&self.cfg.section_of(r.entities[i].tile())].owner == c {
                    r.entities.swap(w, i);
                    w += 1;
                }
            }
            taken.extend(r.entities.drain(w..));
        }
        for e in taken {
            st.split_work += 1;
            let d = self.map[&self.cfg.section_of(e.tile())].owner;
            self.slots[d as usize].entities.push(e);
        }
        self.touch(c);
    }

    /// Step 8: makes the ids and boxes of the changed regions exact and keeps `by_id` (the live
    /// slots, ascending id) in order. Regions that did not change cost nothing. Each changed
    /// one costs a binary search and a shift of the list; when many changed, the list is
    /// sorted again instead.
    fn publish(&mut self) {
        if self.changed.is_empty() {
            return;
        }
        for i in 0..self.changed.len() {
            let r = &mut self.slots[self.changed[i] as usize];
            if r.alive {
                self.walked += 1 + r.refresh();
            }
        }
        if self.changed.len() * 8 > self.by_id.len() {
            let slots = &self.slots;
            self.by_id.retain(|&s| !slots[s as usize].queued);
            for i in 0..self.changed.len() {
                let s = self.changed[i];
                let r = &mut self.slots[s as usize];
                if r.alive {
                    self.canon[s as usize] = r.first;
                    self.by_id.push(s);
                }
                r.listed = r.alive;
            }
            self.walked += self.by_id.len() as u64;
            let canon = &self.canon;
            self.by_id.sort_unstable_by_key(|&s| canon[s as usize]);
        } else {
            // Out with every old id first, so a new id equal to another region's old one can
            // never be matched against it; then in with the new ones.
            for i in 0..self.changed.len() {
                let s = self.changed[i] as usize;
                let r = &self.slots[s];
                if r.listed && !(r.alive && r.first == self.canon[s]) {
                    let canon = &self.canon;
                    let at = self
                        .by_id
                        .binary_search_by_key(&canon[s], |&t| canon[t as usize])
                        .expect("knox-region: a listed region is in the id list");
                    debug_assert_eq!(self.by_id[at] as usize, s);
                    self.by_id.remove(at);
                    self.walked += (self.by_id.len() - at) as u64 + 1;
                    self.slots[s].listed = false;
                }
            }
            for i in 0..self.changed.len() {
                let s = self.changed[i] as usize;
                let r = &mut self.slots[s];
                if r.alive && !r.listed {
                    r.listed = true;
                    self.canon[s] = r.first;
                    let canon = &self.canon;
                    let at = match self.by_id.binary_search_by_key(&canon[s], |&t| canon[t as usize]) {
                        Ok(_) => panic!("knox-region: two regions share the id {:?}", canon[s]),
                        Err(at) => at,
                    };
                    self.by_id.insert(at, s as u32);
                    self.walked += (self.by_id.len() - at) as u64;
                }
            }
        }
        for i in 0..self.changed.len() {
            self.slots[self.changed[i] as usize].queued = false;
        }
        self.changed.clear();
    }

    /// Brings the structure back to a partition after changes.
    ///
    /// `full` (after a region phase): movers are the regions' leavers, section counts are
    /// fresh, and emptied sections are released and regions split. Otherwise (spawns only)
    /// sections can only be added, so only creation and merging run.
    fn settle(&mut self, full: bool, st: &mut TickStats) {
        let rm = self.cfg.merge_radius as i32;
        let linger = self.cfg.linger_ticks;

        // 1. A mover into a live section restarts its linger count (the section holds an
        //    entity again) and, after a region phase, keeps it from being released. Sections
        //    that are not live yet are queued.
        self.new_secs.clear();
        for j in 0..self.movers.len() {
            let key = self.movers[j].key;
            let origin = self.movers[j].origin;
            match self.map.get(&key) {
                Some(i) if i.owner != NEW => {
                    let (o, l) = (i.owner as usize, i.local as usize);
                    let sec = &mut self.slots[o].sec;
                    sec.idle[l] = 0;
                    if full {
                        sec.arrived[l] = sec.arrived[l].saturating_add(1);
                    }
                }
                Some(_) => {}
                None => {
                    let local = self.new_secs.len() as u32;
                    self.map.insert(key, Info { owner: NEW, local, mark: 0, comp: 0 });
                    self.new_secs.push((key, origin));
                }
            }
        }

        // 2. Release sections that ended the region phase empty, got no mover and are past
        //    their linger (descending index, so a swap_remove never moves a section still to be
        //    looked at). Only the live regions are visited, not every slot ever made.
        self.released.clear();
        if full {
            for i in 0..self.by_id.len() {
                let s = self.by_id[i] as usize;
                self.walked += 1;
                let r = &mut self.slots[s];
                let mut lost = false;
                for idx in (0..r.empty.len()).rev() {
                    let l = r.empty[idx] as usize;
                    if r.sec.arrived[l] > 0 {
                        continue;
                    }
                    r.sec.idle[l] = r.sec.idle[l].saturating_add(1);
                    if r.sec.idle[l] <= linger {
                        continue;
                    }
                    let key = r.sec.keys[l];
                    self.map.remove(&key);
                    if let Some(moved) = r.remove_section(l) {
                        if let Some(i) = self.map.get_mut(&moved) {
                            i.local = l as u32;
                        }
                    }
                    self.released.push(key);
                    lost = true;
                    st.sections_released += 1;
                }
                r.empty.clear();
                if lost {
                    if !r.queued {
                        r.queued = true;
                        self.changed.push(s as u32);
                    }
                    if r.sec.len() == 0 {
                        self.vacant.push(s as u32);
                    }
                }
            }
        }

        // 3. Create the new sections in the order they were first entered. Each joins every
        //    region with a live section within the merge radius (they are united), or the
        //    region its first entity came from if that region was left with no sections, or
        //    a new region.
        for k in 0..self.new_secs.len() {
            let (key, origin) = self.new_secs[k];
            self.owners.clear();
            let mut first_owner = None;
            for dy in -rm..=rm {
                for dx in -rm..=rm {
                    let nk = key.offset(dx, dy);
                    if nk == key {
                        continue;
                    }
                    if let Some(i) = self.map.get(&nk) {
                        if i.owner != NEW {
                            first_owner.get_or_insert(i.owner);
                            let root = uf_find(&mut self.uf, i.owner);
                            if !self.owners.contains(&root) {
                                self.owners.push(root);
                            }
                        }
                    }
                }
            }
            let origin_vacant = origin != NEW && {
                let r = &self.slots[origin as usize];
                r.alive && r.sec.len() == 0
            };
            // The section goes to the region owning the first neighbour in scan order (a
            // geometric choice, not a slot number), and every neighbouring region is united.
            let owner = if let Some(first) = first_owner {
                for i in 0..self.owners.len() {
                    let o = self.owners[i];
                    uf_union(&mut self.uf, &mut self.uf_touched, first, o);
                }
                first
            } else if origin_vacant {
                origin
            } else {
                st.regions_created += 1;
                self.alloc()
            };
            // No entity of any region's list stands in a new section yet (movers are placed
            // at the end), so its count starts at 0.
            let local = self.slots[owner as usize].add_section(key, 0, 0, 0);
            self.touch(owner);
            if let Some(i) = self.map.get_mut(&key) {
                i.owner = owner;
                i.local = local;
            }
            st.sections_created += 1;
        }

        // 4. Merge the united regions. The one with the most entities survives (ties: smallest
        //    section); the others are appended to it in ascending order of smallest section.
        //    Slot numbers only group them. Only the regions that are absorbed (and the
        //    survivor on a tie) need their smallest section.
        if !self.uf_touched.is_empty() {
            self.groups.clear();
            for i in 0..self.uf_touched.len() {
                let t = self.uf_touched[i];
                let root = uf_find(&mut self.uf, t);
                self.groups.push((root, t));
            }
            self.groups.sort_unstable();
            self.groups.dedup();
            let mut i = 0;
            while i < self.groups.len() {
                let root = self.groups[i].0;
                let mut j = i;
                while j < self.groups.len() && self.groups[j].0 == root {
                    j += 1;
                }
                if j - i > 1 {
                    self.merge_members.clear();
                    let mut most = 0usize;
                    for g in i..j {
                        let s = self.groups[g].1;
                        let n = self.slots[s as usize].entities.len();
                        most = most.max(n);
                        self.merge_members.push((SectionKey::default(), s, n));
                    }
                    let mut surv: Option<(SectionKey, u32)> = None;
                    for m in 0..self.merge_members.len() {
                        let (_, s, n) = self.merge_members[m];
                        if n == most {
                            let k = self.first_key(s);
                            if surv.is_none_or(|(sk, _)| k < sk) {
                                surv = Some((k, s));
                            }
                        }
                    }
                    let surv = surv.expect("a merge group has members").1;
                    self.merge_members.retain(|m| m.1 != surv);
                    for m in 0..self.merge_members.len() {
                        let s = self.merge_members[m].1;
                        self.merge_members[m].0 = self.first_key(s);
                    }
                    self.merge_members.sort_unstable();
                    for m in 0..self.merge_members.len() {
                        let s = self.merge_members[m].1;
                        self.merge_into(surv, s);
                        st.merges += 1;
                    }
                }
                i = j;
            }
            for i in 0..self.uf_touched.len() {
                let t = self.uf_touched[i] as usize;
                self.uf[t] = t as u32;
            }
            self.uf_touched.clear();
        }

        // 5. Free the regions left with no sections that step 3 did not reuse. They hold no
        //    entities: an entity that stayed kept its section live.
        for i in 0..self.vacant.len() {
            let s = self.vacant[i];
            let (alive, empty, none_left) = {
                let r = &self.slots[s as usize];
                (r.alive, r.sec.len() == 0, r.entities.is_empty())
            };
            if alive && empty {
                assert!(none_left, "knox-region: a region with no sections still held entities");
                self.release_slot(s);
                st.regions_freed += 1;
            }
        }
        self.vacant.clear();

        // 6. Split the regions that came apart.
        if full {
            #[cfg(test)]
            {
                if self.full_split {
                    self.split_all_fully(st);
                } else {
                    self.split_from_seeds(st);
                }
            }
            #[cfg(not(test))]
            {
                self.split_from_seeds(st);
            }
        }

        // 7. Place the movers, in order, with the final owner of their section.
        let n_movers = self.movers.len() as u32;
        for mv in self.movers.drain(..) {
            let owner = self.map.get(&mv.key).expect("a mover's section is live").owner;
            if full {
                // `to` is filled in at the end of the tick, from the section.
                let c = Crossing { tick: self.tick, entity: mv.e.id(), from: mv.from, to: mv.from };
                self.crossings.push(c);
                self.crossing_keys.push(mv.key);
            }
            self.slots[owner as usize].entities.push(mv.e);
        }
        if full {
            st.moved += n_movers;
        } else {
            st.spawned += n_movers;
        }

        // 8. Ids and boxes of the regions that changed; the id order.
        self.publish();
        self.map_cap_max = self.map_cap_max.max(self.map.capacity());
    }
}

impl<E: Entity, M: Clone + Send, G: Sync> Regions<E, M, G> {
    /// Runs one tick with no global phase. See [`Regions::tick_with_global`].
    pub fn tick<F>(&mut self, threads: usize, f: F) -> TickStats
    where
        F: Fn(&mut RegionCtx<'_, E, M>, &G) + Sync,
    {
        self.tick_with_global(threads, f, |_, _| {})
    }

    /// Runs one tick:
    ///
    /// 1. routes messages posted from outside since the last tick;
    /// 2. **region phase**, in parallel on up to `threads` threads (`std::thread::scope`,
    ///    the calling thread included): `f` runs once on every region;
    /// 3. **settle**, serial: leavers are handed to the owners of their sections, emptied
    ///    sections released, regions merged and split;
    /// 4. **global phase**, serial: `g` runs with `&mut G`, the global inbox, a view of the
    ///    regions, an outbox and a spawner; its spawns are placed right after;
    /// 5. **routing**, serial: the regions' messages (ascending region id, each in send
    ///    order), then the global phase's, go to the owners of their targets as they are now.
    pub fn tick_with_global<F, H>(&mut self, threads: usize, f: F, g: H) -> TickStats
    where
        F: Fn(&mut RegionCtx<'_, E, M>, &G) + Sync,
        H: FnOnce(&mut G, &mut GlobalCtx<'_, E, M>),
    {
        let mut st = TickStats { tick: self.tick, ..TickStats::default() };
        self.crossings.clear();
        self.crossing_keys.clear();
        if !self.posts.is_empty() {
            self.route(&mut st);
        }

        let t0 = Instant::now();
        st.threads_used = self.region_phase(threads, &f);
        let t1 = Instant::now();

        self.collect();
        self.settle(true, &mut st);
        let t2 = Instant::now();

        self.summaries.clear();
        for &s in &self.by_id {
            let r = &self.slots[s as usize];
            self.summaries.push(RegionSummary {
                id: RegionId(self.canon[s as usize]),
                entities: r.entities.len() as u32,
                sections: r.sec.len() as u32,
                min: r.min,
                max: r.max,
            });
        }
        {
            let mut ctx = GlobalCtx {
                inbox: &self.global_inbox,
                out: Outbox { from: None, buf: &mut self.posts },
                spawn: Spawner { buf: &mut self.spawns },
                world: WorldView {
                    tick: self.tick,
                    regions: &self.summaries,
                    map: &self.map,
                    canon: &self.canon,
                    cfg: self.cfg,
                },
            };
            g(&mut self.global, &mut ctx);
        }
        self.global_inbox.clear();
        if !self.spawns.is_empty() {
            for e in self.spawns.drain(..) {
                let key = self.cfg.section_of(e.tile());
                self.movers.push(Mover { key, origin: NEW, from: RegionId(SectionKey::default()), e });
            }
            self.settle(false, &mut st);
        }
        for (c, k) in self.crossings.iter_mut().zip(&self.crossing_keys) {
            let owner = self.map.get(k).expect("a crossed-into section is live").owner;
            c.to = RegionId(self.canon[owner as usize]);
        }
        let t3 = Instant::now();

        self.route(&mut st);
        let t4 = Instant::now();

        st.region_ns = (t1 - t0).as_nanos() as u64;
        st.settle_ns = (t2 - t1).as_nanos() as u64;
        st.global_ns = (t3 - t2).as_nanos() as u64;
        st.route_ns = (t4 - t3).as_nanos() as u64;
        st.regions = self.region_count() as u32;
        st.sections = self.map.len() as u32;
        st.entities = self.entity_count() as u64;
        self.tick += 1;
        st
    }

    /// The parallel phase. Returns the number of threads used.
    fn region_phase<F>(&mut self, threads: usize, f: &F) -> u32
    where
        F: Fn(&mut RegionCtx<'_, E, M>, &G) + Sync,
    {
        self.order.clear();
        for &s in &self.by_id {
            self.order.push((self.slots[s as usize].entities.len(), s));
        }
        self.walked += self.order.len() as u64;
        match self.cfg.schedule {
            Schedule::LargestFirst => {
                let c = &self.canon;
                self.order.sort_unstable_by_key(|&(n, s)| (Reverse(n), c[s as usize]))
            }
            Schedule::Reversed => {
                let c = &self.canon;
                self.order.sort_unstable_by_key(|&(n, s)| (n, Reverse(c[s as usize])))
            }
            Schedule::Shuffled(seed) => {
                let t = mix64(seed ^ self.tick.wrapping_mul(0x9E37_79B9_7F4A_7C15));
                let c = &self.canon;
                self.order.sort_unstable_by_key(|&(_, s)| mix64(t ^ c[s as usize].packed()));
            }
        }
        let workers = threads.clamp(1, self.order.len().max(1));
        let env = Env { map: &self.map, canon: &self.canon, cfg: self.cfg, tick: self.tick };
        let global = &self.global;
        if workers == 1 {
            for &(_, s) in &self.order {
                run_one(&mut self.slots[s as usize], s, &env, global, f);
            }
            return 1;
        }
        // Hand each region to whichever worker asks next, in `order`. The `&mut` to the live
        // slots are taken in one pass over the storage by slot (skipping to each live one, so
        // dead slots cost nothing), put in `order`, and served through one queue whose lock is
        // held only to take the next region.
        self.slot_order.clear();
        for (k, &(_, s)) in self.order.iter().enumerate() {
            self.slot_order.push((s, k as u32));
        }
        self.slot_order.sort_unstable();
        let mut in_order: Vec<Option<(u32, &mut Region<E, M>)>> = Vec::with_capacity(self.order.len());
        in_order.resize_with(self.order.len(), || None);
        let mut rest = self.slots.iter_mut();
        let mut at = 0u32;
        for &(s, k) in &self.slot_order {
            let r = rest.nth((s - at) as usize).expect("knox-region: a live slot is in the storage");
            at = s + 1;
            in_order[k as usize] = Some((s, r));
        }
        let queue = Mutex::new(in_order.into_iter().flatten());
        let work = || {
            loop {
                let next = queue.lock().unwrap_or_else(PoisonError::into_inner).next();
                let Some((s, r)) = next else { break };
                run_one(r, s, &env, global, f);
            }
        };
        std::thread::scope(|sc| {
            for _ in 1..workers {
                // A worker that fails to start only means fewer workers: the calling
                // thread takes whatever is left.
                let _ = std::thread::Builder::new().name("knox-region".into()).spawn_scoped(sc, work);
            }
            work();
        });
        workers as u32
    }

    /// Moves region outboxes into the routing queue and leavers into the movers, ascending by
    /// region id; clears the inboxes the region phase consumed.
    fn collect(&mut self) {
        for &s in &self.by_id {
            let r = &mut self.slots[s as usize];
            let from = RegionId(self.canon[s as usize]);
            r.inbox.clear();
            self.posts.append(&mut r.outbox);
            for e in r.leavers.drain(..) {
                let key = self.cfg.section_of(e.tile());
                self.movers.push(Mover { key, origin: s, from, e });
            }
        }
    }

    /// Delivers every queued post, in queue order, to the owners of its target as they are now.
    fn route(&mut self, st: &mut TickStats) {
        let mut posts = std::mem::take(&mut self.posts);
        for env in posts.drain(..) {
            st.messages += 1;
            match env.target {
                Target::Global => {
                    self.global_inbox.push(env);
                    st.to_global += 1;
                }
                Target::Tile(t) => match self.map.get(&self.cfg.section_of(t)) {
                    Some(i) => {
                        self.slots[i.owner as usize].inbox.push(env);
                        st.deliveries += 1;
                    }
                    None => {
                        self.global_inbox.push(env);
                        st.to_global += 1;
                    }
                },
                Target::Area { center, radius } => {
                    // The square's corner tiles, clamped to the plane, mapped like any tile.
                    let clamp = |v: i64| v.clamp(i32::MIN as i64, i32::MAX as i64) as i32;
                    let r = radius as i64;
                    let lo = self.cfg.section_of(Tile::new(clamp(center.x as i64 - r), clamp(center.y as i64 - r)));
                    let hi = self.cfg.section_of(Tile::new(clamp(center.x as i64 + r), clamp(center.y as i64 + r)));
                    self.msg_stamp += 1;
                    let stamp = self.msg_stamp;
                    self.recipients.clear();
                    // Up to 2^32 per side: the product can overflow u64, so saturate.
                    let cells = ((hi.x as i64 - lo.x as i64 + 1) as u64).saturating_mul((hi.y as i64 - lo.y as i64 + 1) as u64);
                    if cells <= self.map.len() as u64 {
                        for sy in lo.y..=hi.y {
                            for sx in lo.x..=hi.x {
                                if let Some(i) = self.map.get(&SectionKey::new(sx, sy)) {
                                    let reg = &mut self.slots[i.owner as usize];
                                    if reg.stamp != stamp {
                                        reg.stamp = stamp;
                                        self.recipients.push(i.owner);
                                    }
                                }
                            }
                        }
                    } else {
                        for &s in &self.by_id {
                            let reg = &self.slots[s as usize];
                            if reg.max.x < lo.x || reg.max.y < lo.y || reg.min.x > hi.x || reg.min.y > hi.y {
                                continue;
                            }
                            if reg.sec.keys.iter().any(|k| k.x >= lo.x && k.x <= hi.x && k.y >= lo.y && k.y <= hi.y) {
                                self.recipients.push(s);
                            }
                        }
                    }
                    match self.recipients.len() {
                        0 => {
                            self.global_inbox.push(env);
                            st.to_global += 1;
                        }
                        n => {
                            for i in 0..n - 1 {
                                let s = self.recipients[i] as usize;
                                self.slots[s].inbox.push(env.clone());
                            }
                            let s = self.recipients[n - 1] as usize;
                            self.slots[s].inbox.push(env);
                            st.deliveries += n as u32;
                        }
                    }
                }
            }
        }
        self.posts = posts;
    }
}

/// One region's share of the parallel phase: run the closure, then sort its entities into
/// stayers (in order) and leavers, and count stayers per section.
fn run_one<E: Entity, M, G, F>(r: &mut Region<E, M>, s: u32, env: &Env<'_>, global: &G, f: &F)
where
    F: Fn(&mut RegionCtx<'_, E, M>, &G),
{
    let id = RegionId(env.canon[s as usize]);
    {
        let mut ctx = RegionCtx {
            entities: &mut r.entities,
            inbox: &r.inbox,
            out: Outbox { from: Some(id), buf: &mut r.outbox },
            region: RegionInfo { id, slot: s, tick: env.tick, sections: &r.sec.keys, map: env.map, cfg: env.cfg },
        };
        f(&mut ctx, global);
    }
    let n_sec = r.sec.len();
    r.sec.counts.clear();
    r.sec.counts.resize(n_sec, 0);
    r.sec.arrived.clear();
    r.sec.arrived.resize(n_sec, 0);
    let mut keep = 0usize;
    let mut last: Option<(SectionKey, Option<u32>)> = None;
    for i in 0..r.entities.len() {
        let key = env.cfg.section_of(r.entities[i].tile());
        let local = match last {
            Some((k, l)) if k == key => l,
            _ => {
                let l = match env.map.get(&key) {
                    Some(info) if info.owner == s => Some(info.local),
                    _ => None,
                };
                last = Some((key, l));
                l
            }
        };
        if let Some(l) = local {
            r.sec.counts[l as usize] += 1;
            r.entities.swap(keep, i);
            keep += 1;
        }
    }
    r.leavers.extend(r.entities.drain(keep..));
    r.empty.clear();
    for l in 0..n_sec {
        if r.sec.counts[l] == 0 {
            r.empty.push(l as u32);
        } else {
            r.sec.idle[l] = 0;
        }
    }
}

#[cfg(test)]
mod tests;
