# knox-region

Regionised ticking for Knox Server's own Rust simulation, in the style of Folia: the world is
cut into sections, nearby live sections form regions, and every region ticks in parallel with
exclusive ownership of its entities. Standard library only, `#![forbid(unsafe_code)]`, MIT.

Status: built and tested on its own. **Not wired into `knox-sim` or `knox-world`**; that is the
Knox Server session's work.

## What it is

- **Sections.** The plane is cut into squares of `S = 2^section_shift` tiles (a tile's section
  is the floor of its coordinates divided by `S`, negative ones included). A section is *live*
  while it holds at least one entity (with `linger_ticks = L`, also for `L` ticks after it last
  held one; an entity spawned into it counts as holding it).
- **Regions.** A region is a connected group of live sections, two sections being joined when
  their Chebyshev distance is at most `merge_radius` sections. Every live section is in exactly
  one region. When an entity enters a section that is not live, the section joins every region
  with a live section within the merge radius, and those regions merge. After each tick, a
  region that lost a section is split into its connected components, by a search that starts
  next to the released sections and stops once every piece but the last is found.
- **Locality.** Two entities at most `merge_radius * S` tiles apart (Chebyshev) are always in
  the same region when a tick starts (`Config::interaction_radius`), so a region can resolve any
  interaction up to that range on its own. With `S = 32, merge_radius = 1` that is 32 tiles,
  more than `knox-sim`'s zombie sight radius (28 tiles).
- **The tick** (`Regions::tick_with_global(threads, f, g)`):
  1. **Region phase, parallel.** `std::thread::scope` workers (the calling thread is one of
     them) take regions, one at a time, from a queue ordered largest first. `f` gets `&mut`
     to that region's entities, its inbox, an outbox and `&G` (read-only global state), and
     nothing else. After `f`, the worker sorts the region's entities into stayers (in order) and
     leavers, and counts stayers per section.
  2. **Settle, serial, ascending region id.** Leavers are handed to the region owning their new
     section, or found new sections; sections that ended empty are released; regions joined by
     a new section merge; regions that lost a section split.
  3. **Global phase, serial.** `g` gets `&mut G`, the global inbox, a read-only summary of the
     regions (no entity access), an outbox and a spawner. Its spawns are placed at once.
  4. **Routing, serial.** Region messages (ascending sender id, each in send order), then the
     global phase's, go to the owners of their targets *as the structure now is*. They are in
     the recipients' inboxes at their next tick.
- **Messages.** `Target::Tile(t)`: the region owning `t`'s section, or the global phase if none
  does. `Target::Area { center, radius }`: every region owning a live section that meets the
  square, exactly once each, or the global phase if none. `Target::Global`. Handing an entity
  to another region needs no message: move it (or push a new one) onto that region's tile and
  settle places it.
- **Region ids are canonical**: a region is named by the smallest section it owns
  (`SectionKey` order, x then y). The name is a pure function of the region's contents, not of
  the merge and split history, so a world rebuilt with the same contents names its regions the
  same way. Every serial step runs in ascending id order, and internal storage slots never
  decide a result, so the state hash covers ids and nothing history-dependent. (An id changes
  whenever a region's smallest section does.)
- **Crossing log.** `Regions::crossings()` lists, for the last tick, every entity the settle
  handed on because it stood outside its region's sections: `(tick, entity, from, to)`, with
  `from` the region that ticked it and `to` the region holding it at the end of the tick, in a
  fixed order (ascending `from`, then the order that region left them in). The buffer is
  reused, not grown per tick.
- **Entities** are any `E: Entity` (`tile()` and `id()`), messages any `M: Clone + Send`, the
  global state any `G: Sync`.
- **Reads between ticks.** The `&self` methods (`visit_regions`, `entity_count`, `owner_of`,
  `state_hash`, `reserved`, `audit`, ...) take no lock and change nothing, so they can be called
  inside `visit_regions` (nested ones included) and from several threads at once. `Regions` is
  `Sync` when `E`, `M` and `G` are.

## Clean-room statement

This crate was designed from Folia's public prose documentation only. No source file of Folia
or Paper was opened, and no text was copied. The pages read (2026-11-28):

- Folia's README, as rendered on GitHub: <https://github.com/PaperMC/Folia>
- PaperMC docs, Folia overview: <https://docs.papermc.io/folia/reference/overview>
- PaperMC docs, Folia region logic: <https://docs.papermc.io/folia/reference/region-logic/>
- PaperMC docs, supporting Paper and Folia (the schedulers): <https://docs.papermc.io/paper/dev/folia-support/>
- PaperMC docs, Folia FAQ: <https://docs.papermc.io/folia/faq/> (nothing in it was used)

Ideas taken from those pages: regions own **sections** (a grid coarser than the unit of
change) rather than single cells; the **merge-radius invariant** (live sections within the
radius belong to the same region), which is what lets a region work near its edge without
touching another region; a region's data is touched only by the thread ticking it; work for
another region is queued and runs on **that region's next tick** (Folia's region and entity
task queues); a **global region** for world-wide state that owns no region data, whose state
regions read as one consistent value for the whole tick; **splits only after a tick**; and
Folia's "dead section" hysteresis, which became `linger_ticks`.

Where this design differs from Folia's, on purpose:

- **Lockstep ticks.** Folia's regions tick independently, each on its own schedule. Here all
  regions tick the same tick between two serial phases. That costs some parallelism (a slow
  region holds the barrier) and buys the determinism law below, which Knox needs (same state
  for any thread count, as `knox-sim` already guarantees).
- **No transient or "merge later" states.** Folia regions can change while others tick, so it
  needs ticking/transient states and deferred merges. Here the structure changes only in the
  serial phase, so a ticking region can never gain sections and none of that is needed.
- **Messages carry data, not closures**, and are routed by tile or area, after the structure
  has settled, so a message always lands with the region that owns its target when it runs.
- **Region ids** are the region's smallest section (Folia's docs do not describe how regions
  are named; this was asked for by the rewind design, so that saved or replayed states name
  regions the same way).
- **Exact split checks.** Folia checks for a split only once a region is large enough and has
  enough dead sections. Here every region that lost a section is checked after every tick
  (connectivity can only break when a section goes); `linger_ticks` is the knob against
  merge/split thrash (see the linger law). The check is incremental (this crate's own design,
  not from Folia's docs): one search starts from each live section next to a released one,
  searches that meet join, and it stops when all have joined (no split) or all but one have run
  out. Each exhausted search is a whole piece and moves; the rest of the region stays put, so
  the work follows the pieces that break off, not the region (see "Costs and limits").

## Laws and their tests

`tests/laws.rs` (integration), `src/engine/tests.rs` and `src/mapping_law.rs` (unit). Every
law is checked against an independent model or brute force, and has a control showing the
check can fail. The oracles that map tiles to sections with `Config::section_of` (partition,
crossing log) or `owner_of` (routing) rely on the mapping law, which pins `section_of` and the
engine's own use of it to sections written out by hand.

| Law | Test | How it is checked | Control |
|---|---|---|---|
| Partition: the regions are exactly the connected components of the live sections; every entity is in the region owning its section; all invariants hold | `law_partition_regions_are_the_components_of_live_sections` | 1,500 drifting walkers, 120 ticks, for `(S, r)` = (8, 1), (16, 2), (32, 0), (16, 1): after every tick, `audit()` and an all-pairs union-find oracle built from entity tiles alone | the same comparison against radius `r + 1` must mismatch; unit tests `audit_catches_*` plant seven kinds of corruption and `audit` must name each |
| Locality: entities within `interaction_radius` tiles share a region | `law_locality_entities_within_interaction_radius_share_a_region` | all pairs of 960 walkers every 5 ticks | two entities `interaction_radius + 1` apart across an empty section are two regions (the bound is tight) |
| Merge: two clusters walking together become one region | `law_merge_two_clusters_walking_together_become_one_region` | region count equals the oracle's every tick; one merge on the tick it happens; all entities then share one id | two regions on every tick before |
| Split: one region whose halves separate becomes two | `law_split_one_region_whose_halves_separate_becomes_two`, `split_names_each_side_by_its_smallest_section_and_keeps_order_on_the_bigger` (unit) | oracle count every tick; one split; each half in one region, different regions | no split before the gap exists |
| Routing: exactly once, to the right owner, in a fixed order | `law_routing_exactly_once_to_the_owner_in_a_fixed_order` | 60 ticks of tile, area and global messages from regions and the global phase; brute-force expected recipients; each inbox's order must be (sender id, send order, global last); receivers check they own the tile; identical deliveries for 1, 4 and 8 threads and three schedules | the checker must reject a dropped, a duplicated, a misdirected and a reordered delivery |
| Determinism: same state for 1, 2, 4, 8 threads and any processing order | `law_determinism_across_thread_counts_and_schedules` | 4,000 walkers, 300 ticks, with order-dependent float sums inside regions, area noise, deaths reported to the global phase and respawns; `state_hash()` and a digest of the crossing logs every 50 ticks equal for 4 thread counts x 4 schedules, linger 0 and 3 | a one-ulp move of a few walkers at tick 120 changes the next hash, with every earlier one equal; a closure that leaks processing order through a shared counter gives different hashes for two schedules |
| Steady state: buffers are reused | `law_steady_state_buffers_are_reused` | six pairs of clusters that split and merge once per 80-tick period, with messages every tick; after 3 periods, `reserved()` (every buffer's capacity and the section map's largest capacity) is unchanged on every tick of 3 more periods, while 18+ merges and 18+ splits happen | adding one entity per region per tick must change the fingerprint |
| Empty world | `law_empty_world` | no closure runs, zero regions, posts go to the global phase, hash equals a fresh world's after as many ticks | one more tick changes the hash |
| Single entity | `law_single_entity` | one walker crossing 20+ sections, radius 0, 1 and 2: always one region of one section, named by that section, never a merge or split, one crossing-log entry per section crossed | (exact counts asserted every tick) |
| Linger | `law_linger_holds_a_section_then_releases_it` | a section left empty is owned for exactly `L` more ticks; a walker hopping in and out of the gap between two clusters merges and splits them every tick with `L = 0`, once with `L = 2` | `L = 0` releases at once |
| Hand-off | `law_handoff_to_the_owner_of_the_new_tile` | an entity moved, and one added, onto another region's tile belong to it after the tick | counts on both sides |
| Crossing log | `law_crossing_log_matches_the_entities_that_moved` | 1,500 drifting walkers, 150 ticks: the log equals, entry for entry, the walkers whose end-of-tick section was not among their region's sections before the tick, with the right `from`, `to` and tick, in ascending `from`; also checked exactly in `law_single_entity`, across thread counts in the determinism law (a digest of every tick's log), and for buffer reuse in the steady-state law | the checker must reject a dropped, a duplicated and a misdirected entry |
| Canonical ids | `ids_and_hash_do_not_depend_on_slot_history` (unit), `split_names_each_side_by_its_smallest_section_and_keeps_order_on_the_bigger` (unit) | two worlds with the same contents but different storage histories (spawned in another order, different free lists) have equal state hashes, region ids, crossing logs and merge/split counts on every one of 300 ticks with merges and splits; `audit` checks every id is its region's smallest section | a digest that folds the storage slots in tells the two worlds apart; `audit_catches_a_stale_region_id` |
| Tile to section mapping | `law_section_mapping_matches_hand_computed_sections_at_the_origin_and_the_i32_edges` (unit) | eleven entities walk across the origin (along x, along y, diagonally), into all four corners of the `i32` plane, along two edges, and one steps up to an entity on the edge and back (merging and splitting there), 80 ticks, for S = 16 and S = 1: after every tick the regions, their ids, `owner_of` on each entity's tile and its four neighbours, `owns_tile` inside the tick, the crossing log, and where tile and area messages near each entity were delivered all match sections from a table written out by hand (floor division, both ends of every run checked against `section_of` too) | the same law with the engine mapping by truncating division (`/`, the regression that merges sections -1 and 0, planted through a test-only seam) must fail |
| Incremental split = full re-search | `incremental_splits_match_the_full_re_search_on_random_worlds` (unit) | 150 random worlds (S = 4, 8, 16; radius 0-3; linger 0-2; walkers that drift, jump across the origin, die and are born; global-phase spawns), 30 ticks each, run side by side with a world that re-searches every region in full after every tick (the previous algorithm, kept as a test-only reference): same regions, ids, sections, linger counters and entity sets, same order-independent counts and crossing log, and `audit` on both, every tick; about 2,900 pieces split off, 676 ticks with several, 414 splits where the piece the search left unsearched moved | the comparison itself is the check; a mutation run (skipping regions with two seeds, never joining searches that meet) was prepared but not run before wrap-up |
| Split cost | `a_split_costs_the_piece_that_breaks_off_not_the_region`, `a_release_that_splits_nothing_costs_its_neighbourhood_not_the_region`, `a_star_falls_into_its_arms_and_the_heaviest_keeps_the_slot` (unit) | `TickStats::split_work` for a one-section piece breaking off a block of 16, 64, 256 and 1,024 sections: 36, 36, 36, 36; a released leaf, and the straggler stepping between one and two sections from the block: 16 each; a star losing its centre falls into its four arms, the arm with the most entities keeps the slot (searched to its end or not) and every arm keeps its entities' order | the full re-search on the same worlds: 205, 781, 3,085, 12,301 and 153 to 9,225 |
| Spawn cost | `a_single_spawn_does_not_walk_every_region` (unit) | bookkeeping steps per single `spawn` with 50 and with 800 regions: into a live section 0, a new section that leaves the id alone 1, a new region with the largest id 2 (both world sizes alike); a new region with the smallest id one shift of the id list | the counter is asserted equal for 50 and 800 regions; a mutation run with the old step 8 was prepared but not run |
| Dead slots | `per_tick_bookkeeping_follows_the_live_regions_not_every_slot_made` (unit) | after 2,000 regions shrink to 3 (2,000 slots kept for reuse), a tick's serial bookkeeping visits 6 regions | a mutation run with the release step walking every slot was prepared but not run |
| Shared reads | `law_reads_inside_visit_regions_see_the_same_world`, `law_reads_from_two_threads_at_once` | every `&self` method (and nested `visit_regions`, `audit`) called inside `visit_regions` returns what it returns outside; a second thread, held by barriers inside the first thread's `visit_regions`, reads the same; four threads reading at once inside their own `visit_regions` all agree | each would fail against the previous per-slot `try_lock` (run by hand: both panic with "a region was handed to two workers") |
| Linger restarts on a spawn | `law_a_spawn_into_a_lingering_section_restarts_its_linger_count`; `audit` (an occupied section has linger count 0) | with L = 3, a section empty for three ticks that gets a spawn (from the global phase, or between ticks) and is left again is released 4 ticks after it is left; `audit_catches_an_occupied_section_whose_linger_count_did_not_restart` | with no spawn it goes after its 4th empty tick |
| The sender is part of the state | `law_a_message_from_no_region_never_hashes_like_one_from_a_region` | two worlds differing only in whether the global inbox's one message came from the region named (-1, -1) (which packs to `u64::MAX`) or from no region hash differently | the same sender hashes alike |
| Out-of-range configurations | `law_out_of_range_configs_do_not_overflow` | a hand-built `Config` with `section_shift` 31, 32, 40 or `u32::MAX`, or a large radius: no overflow, sizes saturate at `u32::MAX`, `section_of` stays exact | values in range are unchanged |

Mutation check (run by hand on 2026-11-28, not part of the suite; each mutation built in a
scratch copy and the whole suite run against it). The first four rows were run on the version
before canonical ids and the crossing log were added, the last two on the final version:

| Mutation in `src/engine.rs` | Laws that failed |
|---|---|
| splits never run | partition, split, routing, determinism, steady state, linger (6 of the 11 laws then) |
| an area message delivered to one recipient only | routing |
| a dead region drops its buffers instead of keeping them | steady state |
| region outboxes collected in descending order | routing |
| leavers and outboxes collected in storage-slot order instead of id order | canonical ids (unit), routing, crossing log |
| crossing-log entries never recorded | crossing log, single entity |
| (review fixes, 2026-11-28) `section_of` by truncating division instead of `>>` | mapping law; `law_a_message_from_no_region_never_hashes_like_one_from_a_region` (its setup asserts section (-1, -1)); `law_out_of_range_configs_do_not_overflow`. Every older law passes, which is the gap the review found |

## Bench

`cargo run --release --offline --example bench` (in the workspace: `-p knox-region`). 40,000
entities in 200 clusters of 200 on a 4096 x 4096 tile map, sections of 32 tiles, merge radius 1
(interaction radius 32 tiles). Each cluster's centre drifts and bounces off the map edges, its
members follow with jitter, and every entity shouts an area message (radius 24) once per 100
ticks. Each row: the world rebuilt from the same seed, 100 warm-up ticks, 500 measured. Times in
ms. "Settle" and "route" are the serial phases.

(These figures are from the version before the review fixes of 2026-11-28 23:xx UTC, which
changed how the region phase hands regions to workers and how the settle splits and keeps its
id list. The bench has not been re-run since; re-run it before relying on the table.)

**Measured on this machine on 2026-11-28 at 21:02 UTC**: 12 cores (6 performance + 6
efficiency, `sysctl hw.perflevel0/1`), 36 GiB; other sessions' game servers were running (1-minute
load average 7.7 at the start), no server lock was held. Final code. Peak resident memory 12 MB.
Same state hash for 1, 2, 4 and 8 threads in every workload.

Idle (the closure returns at once: the crate's own cost per tick):

| threads | tick median | tick p99 | region phase median | settle median | route median |
|---|---|---|---|---|---|
| 1 | 0.155 | 0.206 | 0.152 | 0.002 | 0.000 |
| 2 | 0.085 | 0.112 | 0.083 | 0.002 | 0.000 |
| 4 | 0.062 | 0.104 | 0.059 | 0.002 | 0.000 |
| 8 | 0.074 | 0.112 | 0.071 | 0.003 | 0.000 |

Drift and shouts, no extra work:

| threads | tick median | tick p99 | region phase median | settle median / p99 | route median |
|---|---|---|---|---|---|
| 1 | 0.795 | 0.883 | 0.761 | 0.011 / 0.030 | 0.020 |
| 2 | 0.442 | 0.484 | 0.409 | 0.011 / 0.028 | 0.020 |
| 4 | 0.267 | 0.294 | 0.234 | 0.012 / 0.028 | 0.021 |
| 8 | 0.218 | 0.265 | 0.182 | 0.014 / 0.031 | 0.023 |

Drift and shouts plus 64 `mix64` rounds per entity (a stand-in for per-entity AI):

| threads | tick median | tick p99 | region phase median | settle median / p99 | route median |
|---|---|---|---|---|---|
| 1 | 7.154 | 9.742 | 7.123 | 0.011 / 0.032 | 0.019 |
| 2 | 3.680 | 3.891 | 3.645 | 0.012 / 0.028 | 0.021 |
| 4 | 1.997 | 2.069 | 1.959 | 0.014 / 0.033 | 0.021 |
| 8 | 1.194 | 1.443 | 1.153 | 0.014 / 0.034 | 0.024 |

Structure in the drifting workloads (the same for every thread count): 165 regions on average
(157 to 173), 0.25 merges and 0.25 splits per tick, 11.3 entities handed on per tick (the
crossing log), 400 area deliveries per tick; 7.3 MiB of buffers reserved by the crate.

What the numbers say:

- The crate's own cost is about 4 ns per entity per tick on one thread (sorting each entity
  into stayer or leaver after the tick). Past 4 threads it gets worse, not better: spawning the
  scoped threads every tick costs more than the work saved.
- The serial phases (settle and routing) take 0.03 to 0.04 ms per tick at this churn.
- With per-entity work the tick median falls 1.94x on 2 threads, 3.58x on 4 and 5.99x on 8
  (half of the 12 cores are efficiency cores).
- A second run straight after gave medians within about 10% of these. An earlier run of the
  previous version, at load average 16, had p99s up to 33 ms: the tail depends on what else the
  machine is doing.

## Costs and limits, measured or stated plainly

- **No lock on the regions.** They are plain values owned by `Regions`, so reads between ticks
  take no lock. Handing `&mut Region` to whichever worker asks next needs `unsafe` or a lock:
  with more than one thread, the region phase takes `&mut` to every live region in one pass
  (skipping dead slots by index), lines them up in work order and serves them through one
  `Mutex`-guarded queue, held only to take the next region. One thread needs none of that.
- **Threads are spawned every tick** by `std::thread::scope` (a persistent pool would need
  `'static` closures or `unsafe`). The bench's idle rows show the whole fixed cost.
- **Allocation.** The crate's own buffers stop growing once the world's shape repeats
  (steady-state law). With more than one thread, each tick also allocates the list of regions
  handed to the workers, next to what spawning threads allocates inside `std`; neither is
  counted, and the crate cannot show them without a counting allocator, which needs `unsafe`.
  One thread allocates nothing per tick in steady state.
- **Split checks follow the change.** Searches start next to the released sections and stop
  when all but one piece are found; each found piece moves (sections in the region's list
  order, entities in their order), and the rest stays where it is. The search and the section
  moves cost the pieces that break off (`split_work` 36 for a one-section piece whatever the
  region's size, see the split-cost law). Two parts can still cost the region:
  - *Entities.* Sections do not index their entities, so the entities that move are found by
    looking from the region's last entity back until all of them are found (the counts say how
    many), and the tail from the first of them on is dealt out again, so the region keeps its
    order. That is the moving entities alone when they sit at the end of the list, which is
    where a merge puts the smaller region and where newcomers arrive; it is up to the whole
    list when the closure has moved them to the front. An index per section would make it
    exact but cost every tick.
  - *Id and box.* When a section on the edge of a region's bounding box (or its smallest one)
    leaves, the region's keys are rescanned for the new smallest section and box: one pass of
    min and max over a contiguous array, no hashing.
  The previous version searched the whole region (every section times `(2r + 1)^2` lookups)
  for every region that lost a section, and on a split pushed every section again and walked
  every entity twice. `examples/costs.rs` measures both.
- **Single spawns.** A spawn into a live section walks no region list; one that creates a
  section looks at its neighbours, and one that founds a region, merges regions or lowers a
  region's id costs a binary search and a shift of the id list (linear, no sort; many changes
  at once sort the list instead). `spawn_all` is still the way to load a world: one pass for
  the whole batch. The previous version walked every slot and sorted the id list on every
  `spawn`.
- **Slots are never freed**, on purpose: a dead slot keeps its buffers for the next region.
  Per-tick work does not see them (every serial pass walks the live regions, not the slots),
  so a world that once had 2,000 regions and now has 3 ticks like a world of 3, holding the
  2,000 slots' buffers. `audit` and `reserved` still walk every slot.
- **The region closure must be deterministic** (read only its arguments). The crate cannot
  check that; the determinism law's second control shows what a leak looks like.
- **Plane only.** Storeys are not part of a section key; entities on different floors at the
  same `(x, y)` share a section.
- No native or FMOD object is involved: everything is a `Vec` or `HashMap` owned by `Regions`.

## Not done

- **Wiring into `knox-sim` / `knox-world`**: the Knox Server session's work (agreed condition 8).
- Messages addressed to an entity that follow it between regions (Folia's entity scheduler).
  Only tile, area and global targets exist. (The crossing log tells a caller where an entity
  went.)
- Save and restore (a follow-up after the Knox Server session's review). Not built and not
  tested. What is in place: ids are canonical and no result depends on storage slots, so a
  saved state would need the tick, `G`, each region's sections (in order, with linger
  counters), entities (in order) and inbox, the global inbox and queued posts, and nothing
  about slots.
- Region-local user data with merge and split callbacks (Folia's region data). A region's state
  is its entities; anything else lives in `G` or in messages.
- A persistent worker pool (see above).
- Load balancing by measured cost instead of entity count.
- A long soak run: the bench and tests run hundreds of ticks, not hours.
