# Getting Project Zomboid to MMO scale

Status: 2026-11-28. Everything below about the stock server was either measured on this machine
with `./mmo_probe.sh` (the real 42.22.2 dedicated server, the game's own load tester as clients)
or read from the 42.22.2 bytecode with `javap` (signatures, constants and control flow only; no
game code is copied here). Raw run outputs: `<notes>/knox-server-runs/` (`<notes>` is the shared
notes folder named in `HANDOFF.md`). Numbers are from one machine (12 cores, 36 GB) with the
load-tester JVMs on the same machine as the server, so server timings are pessimistic.

## Short answer

**Where it stands (2026-11-29, measured):** one stock 42.22.2 server process, with every Knox
fix, held **500 players at 10 Hz**: world update median 66.6 ms, 5 late ticks of 300. Stock
cannot hold 10 Hz at 254 (median 132 ms). Tick time grows on a straight line, 0.11 ms per
player, so one process tops out at about 450 players smoothly and about 810 at most. Past that,
the route is one process per map region behind a Rust front door
([500 players on one server](#500-players-on-one-server-and-where-one-server-stops)).
`./play-server.sh` runs that setup. The rest of this section is the original plan.

One stock `GameServer` process cannot be tuned into an MMO server. It has limits written into its
code, and its world update grows faster than the player count: at 64 players the p99 crossed the
100 ms tick budget in four of the five completed 64-player runs here. **Half of that tick is
one loop**: for every player,
`IsoPlayer.updateLOS` walks every moving object on the whole server (all zombies, animals and
players) and asks for each whether the player's LOS window contains it. 10.1–14.4 ms per tick
at 32 players, 25.8–30.0 ms at 64 (profiles below). Part of that is a spatial query written as a
full scan; the rest is per-visible-zombie AI. Getting to MMO scale takes, in this order:

1. **Fix the in-process walls.** Built and tested on the real server here, all off by default:
   the `updateLOS` scan is replaced by a grid lookup (`KNOX_FERRIC_LOS_GRID=1`: same objects as
   the stock loop in 15 million checks at 16 players; at 32, 2–3 misses per run, all players whose
   first position after joining arrived after the tick's snapshot, now fixed and awaiting its
   server run; `updateLOS` 30–39% faster; [wall 0](#wall-0-built-the-updatelos-grid)),
   zombie network IDs no longer land on live zombies after the 16-bit wrap
   (`KNOX_FERRIC_ID_GUARD=1`, [wall 4](#wall-4-built-network-ids-that-skip-live-objects)), and
   the population manager's 64-cell list is coalesced (works, players saw no difference,
   [wall 1](#wall-1-the-population-manager-hears-about-64-cells)). The grid showed what is under
   the scan: `IsoZombie.isVehicleBetween`, a walk of every vehicle for every (player, visible
   zombie) pair, now filtered the same way (`KNOX_FERRIC_VEH_FILTER=1`, [wall 0b](#wall-0b-every-zombie-a-player-sees-checks-every-vehicle-on-the-server)).
   Two more of the same shape followed: every animal scanning every moving object
   (`KNOX_FERRIC_ANIMAL_FILTER=1`, [wall 0c](#wall-0c-every-animal-scans-every-moving-object-on-the-server):
   same end state, checked 77.8 million times on the server) and every connection walking every
   zombie update (`KNOX_FERRIC_PACKER_FILTER=1`, [wall 0e](#wall-0e-every-connection-walks-every-zombie-update):
   same choices, checked 18.3 million times on the server, control 828,198). Hard caps still in place: 64
   player areas (wall 2), 255 connections (wall 3; the acoustics session's ferric shows an
   int-literal patch makes the server allocate 1,024 slots, against 255 unpatched:
   `~/knox-acoustics-rebuild/ferric/sandbox/results/conn-{patched,control}.results`; not yet
   that more than 254 clients can play), 10 Hz (wall 5).
   **Owner direction (2026-11-28): any vanilla subsystem that is slow, animals included, may be
   replaced outright by Knox's own in-depth Rust simulation**, not only patched in place. So for
   each remaining cost the choice is a fix inside the stock code (as for walls 0, 0b and 4) or a
   Knox-owned simulation in Rust (as Knox already does for zombies, step 2).
2. **Move the zombie world to Knox, server-authoritative.** Stock multiplayer hands each zombie to
   one client to simulate ("Player 0 owns 17 zombies of 32 known"). Knox already runs 4 million
   zombies with 2,000 players inside a 60 Hz budget in Rust (`./check.sh` step 7). That
   needs a client-side mod too: every player installs it, which is also what makes protocol
   changes possible at all.
3. **Split the map over several server processes behind one Rust front door**, with Knox as the
   shared world, so a player crosses from one region to the next without a loading screen.

Step 1 is under way: five walls fixed in place (0, 0b, 0c, 0e and 4, each checked on the real
server against the stock code), each off by default with a verify mode and a negative control. With all
five on, the 64-player world-update median fell from 54.7 to 22.8 ms and from 60.7 to 24.1 ms in
two alternating pairs. The p99 fell from 98 to 55 ms and from 121 to 69, which the earlier
three-fix pairs had not shown ([below](#the-three-fixes-together)). The slowest fixed ticks
(60–112 ms) grew in no profiled method and held no GC pause: every run names its slowest ticks,
and a Flight Recorder run is next. A sixth, every zombie checking every connection for its owner
([wall 0f](#wall-0f-every-zombie-checks-every-connection-for-its-owner)), is built and checked
on the real server: the stock loop walks about 1.1 connections per zombie instead of 64, with 0
misses in 109.6 million checks (control 841,677). Its timing runs are next. More than 64 players has not been
run: the game's load tester takes one JVM per client, so going past 64 here waits on the Rust
load client being built in another session. Steps 2 and 3 are designs. None of it has run with a
real game client yet.

## The walls

| # | Wall | Where (42.22.2) | Effect | Evidence |
|---|---|---|---|---|
| 0 | **Every player scans the whole world for line of sight, every tick** | `IsoPlayer.updateLOS()` iterates `getCell().getObjectList()` (every moving object on the server) and asks `ServerLOS.isCouldSee` about each; only objects inside the player's 96 x 96 LOS window can pass. **Knox fix built** (`KNOX_FERRIC_LOS_GRID=1`, [below](#wall-0-built-the-updatelos-grid)) | Cost is players x objects: about half the world update at 32 and at 64 players | measured: of the distance checks `updateLOS` made, 0.33% (32 players: 40,538 of 12,147,232) and 0.16% (64 players: 45,851 of 29,354,299) were within its 20-tile range; timing hooks (table below); bytecode |
| 0b | **Every zombie a player sees checks every vehicle on the server** | `IsoZombie.isVehicleBetween` (from `spotted`, once per player and visible zombie) iterates `IsoCell.vehicles` and runs `getIntersectPoint` on each. **Knox fix built** (`KNOX_FERRIC_VEH_FILTER=1`, [below](#wall-0b-every-zombie-a-player-sees-checks-every-vehicle-on-the-server)) | 61–75% of `updateLOS` once wall 0 is fixed; per call 14.8 µs at 32 players, 39.5 at 64 | profile slots inside `spotted`; bytecode |
| 0c | **Every animal scans every moving object on the server, every tick** | `IsoAnimal.updateLOS()` iterates `getCell().getObjectList()` and calls `BaseAnimalBehavior.spotted` for every zombie on its floor and every visible player, at any distance. **Knox fix built** (`KNOX_FERRIC_ANIMAL_FILTER=1`, [below](#wall-0c-every-animal-scans-every-moving-object-on-the-server)) | animals x objects; with walls 0 and 0b fixed, animals were the largest item left at 64 players (6.1 ms for 85) | profile slots inside `IsoAnimal.update`; bytecode |
| 0d | `ServerLOS.isCouldSee` finds the player's data by a linear search | `findData(player)` walks `playersMain` (one entry per player) on every call, and `updateLOS` calls `isCouldSee` once per object it is handed | players² x objects per window: small at 64 players (about 2,600 calls a tick x 32 comparisons), tens of ms a tick at 1,000. Not fixed: a cache in front of `findData` cannot be a redirect target, because its return type `ServerLOS$PlayerData` is package-private and the game jar is signed, so no class can join `zombie.network` from another jar. A route that works with public types only is noted [below](#wall-0d-the-route-left) | bytecode (not measured) |
| 0e | **Every connection walks every zombie update received this tick** | `NetworkZombiePacker.getZombieData(connection, packet)` (from `postupdate` → `send`, once per connection) iterates `zombiesProcessing` (every zombie whose owner reported it this tick) and calls `UdpConnection.RelevantTo(x, y, range)` on each; `NetworkZombieList.getNetworkZombie` finds the connection's entry by a linear search. A `BufferOverflowException` while filling the packet is caught and printed, so an over-full packet is cut short without telling anyone | connections x zombie updates; `NetworkZombiePacker.postupdate` was 4.6 ms at 64 players with walls 0 and 0b fixed. **Knox fix built** (`KNOX_FERRIC_PACKER_FILTER=1`, [below](#wall-0e-every-connection-walks-every-zombie-update)): `getZombieData` is handed only the zombies inside the connection's `RelevantTo` boxes, in the same order; on the real server 0 violations in 18,334,612 left-out updates, control 828,198 | bytecode; profile slot `zombie_packer_post` |
| 0f | **Every zombie checks every connection for its owner, every tick** | `NetworkZombiePacker.updateAuth()` calls `NetworkZombieManager.updateAuth(zombie)` for every zombie in the cell. Unless the zombie's owner changed in the last 2 s, that walks every connection and every player slot and asks `IsoPlayer.getRelevantAndDistance`, finite only inside a square box around the player (half side `(relevantRange - 2) x 8` tiles), keeping the nearest player (a new owner must be 1.618x nearer). **Knox fix built** (`KNOX_FERRIC_AUTH_FILTER=1`, [below](#wall-0f-every-zombie-checks-every-connection-for-its-owner)): the stock loop sees only each zombie's candidate connections, in the same order; on the real server 0 misses in 109,624,653 checks at 64 players, control 841,677 | zombies x connections: 1.6–2.1 ms a tick at 64 players (about 1,000 zombies x 64 connections), so about 1,000 x 1,000 at 1,000 players | bytecode; profile slot `packer_update_auth` |
| 0g | **Every entity a chunk unload removes is found by scanning every entity** | `EngineEntityManager.removeEntityInternal` takes the entity out of `entities` (every ECS entity in the loaded world) with `Array.removeValue(entity, true)`, a linear identity scan, and `EntityBucketManager.updateBucketMembership` does the same in every bucket that holds it. A chunk unload removes thousands of entities (`IsoChunk.removeFromWorld` → `IsoObject.removeFromWorldToMeta` → `GameEntityManager.UnregisterEntity`). **Knox fix built, not yet run on the server** (`KNOX_FERRIC_ENTITY_INDEX=1`, [below](#wall-0g-entity-removal-scans-every-entity)) | removals x entities. In the 64-player JFR run with every other fix on, 13 of 69, 37 of 78 and 19 of 45 samples of the three slowest ticks (118, 106 and 66 ms); 1.6% of the main thread over the whole recording | JFR (`probe-jfr-all-64`, [below](#what-fills-the-slowest-ticks)); bytecode |
| 1 | Population manager hears about at most 64 loaded cells | `LoadedAreas.MAX_AREAS = 64`; `add()` returns silently once full; the server offers one area per loaded 64 x 64-tile cell | Cells past the 64th never reach `libPZPopMan`. **What that changes for players is not shown**: with the Knox fix every cell reaches it and as many players see no zombies (below) | measured: 16 players offered 103 cells, 64 sent; 64 players offered 310–332 |
| 2 | Same 64 cap on the per-player area list | `LoadedAreas.set()` adds one area per player plus each connection's connect area | Breaks at 64+ players | read from bytecode; 64 players offered exactly 64 (not past it yet) |
| 3 | 255 connections, 254 players | `new UdpEngine(port, udpPort, 255, ...)`, `SlotToConnection = new UdpConnection[255]`, `MaxPlayers` option bounded `1..254`, `getMaxPlayers()` = `min(254, ..)`, the vehicle sound manager's `Connection[256]`. **Knox: 300 players in at once** ([wall 3 on the server](#wall-3-on-the-server-300-players)) | Hard player cap | read from bytecode. Not a protocol limit: a player's online ID is `(short)(slot * 4 + playerIndex)`, room for about 8,191 slots |
| 4 | Zombie network IDs wrap | `IsoObjectID.allocateID()` is a 16-bit counter that skips only `-1` and never checks whether the ID is still in use. **Knox fix built** (`KNOX_FERRIC_ID_GUARD=1`, [below](#wall-4-built-network-ids-that-skip-live-objects)) | After 65,535 zombies created, a new zombie can take a live zombie's ID and replace it in `ServerMap.zombieMap` | read from bytecode; measured creation rate 1.6–7 IDs/s (49–208 per 30 s) in these runs, so a wrap every 2.6–11 hours of play at this load. With the counter aimed at live IDs: 62 of 63 new zombies took a live zombie's ID (stock), 0 with the guard |
| 5 | 10 Hz tick | `GameServer.FPS = 10` is a compile-time constant. The loop's use of it is inlined: the main loop ticks when `limit.Check()` passes, `limit = new UpdateLimit(100L)` made once in `GameServer.main`. `setLockFPS(10)` only seeds the loop's FPS estimate. **Knox gate built and run on the server**: 20 Hz with every fix kept a 49.9 ms median and 55.7 ms p99 period at 64 players (`KNOX_FERRIC_TICK_HZ`, [below](#wall-5-the-tick-rate)) | Every client sees the world at 10 updates per second | bytecode; 20 Hz runs with only a `setLockFPS` hook kept a 100 ms period |
| 6 | Zombies simulated by clients | `NetworkZombieManager` gives each zombie an owning connection; clients report their zombies back | Server CPU stays low, but zombie AI is only as good as the owning client's machine and connection, and a client can lie | fake-client logs: "Player 0 owns N zombies of M known" |
| 7 | World update grows faster than players | single-threaded main loop; wall 0 is most of it | p99 past 100 ms at 64 players in 4 of 5 runs | measured, tables below |
| 8 | Heap | 64 players at server-chosen spawn points exhausted a 6 GB heap once (`OutOfMemoryError` in `UdpEngine` and `PathfindNativeThread`); with 12 GB the same count ran; the game's own client launcher uses `-Xmx3072m` | Memory as well as the tick limits one process | `<notes>/knox-server-runs/probe-stock-series/spread-64/server.log` |

### Stock server under load (`./mmo_probe.sh N`)

The load tester's clients log in as plain users, so the server places most of them at its own
spawn points anywhere on the map, whatever the probe's layout asks for. Every row is therefore
"N players at server-chosen spawn points", the realistic case for a public server. A crowd in one
town was **NOT RUN** (it needs admin clients that may teleport).

World update = `ServerMap.preupdate` entry to `postupdate` exit, every tick (packet handling
before it is not included). Late tick = main-loop period over 110 ms (the target is 100 ms).
300 measured ticks after a 90 s warm-up unless noted.

| players | heap | world update median / p99 / max (ms) | late ticks | server CPU (ps) | cells offered / sent to popman | clients seeing 0 zombies |
|---|---|---|---|---|---|---|
| 1 | 6 GB | 2.1 / 11.1 / 19.1 (100 ticks) | 0 | — | — | — |
| 8 | 6 GB | 4.4 / 28.6 / 73.9 (200 ticks) | 0 | — | — | — |
| 8 | 6 GB | 5.0 / 29.2 / 40.1 | 0 | 26% | 62 / 62 | 0 of 8 |
| 16 | 6 GB | 6.3 / 24.5 / 33.4 | 0 | 41% | 103 / 64 | 3 of 16 |
| 32 | 6 GB | 23.6 / 53.1 / 71.9 | 0 | 107% | 200 / 64 | 5 of 32 |
| 32 | 6 GB | 28.5 / 53.5 / 90.9 | 0 | 87% | 176 / 64 | 2 of 32 |
| 32 | 12 GB | 29.7 / 54.4 / 58.3 | 0 | 53% | 188 / 64 | 6 of 32 |
| 64 | 6 GB | 58.6 / 120.5 / 198.7 | **9 of 300** | 139% | 242 / 64 | 3 of 64 |
| 64 | 6 GB | **server ran out of heap**, no telemetry | — | 300% | — | — |
| 64 | 12 GB | 41.9 / 79.6 / 90.3 | 0 | 144% | 310 / 64 | 9 of 64 |

(`ps` CPU is a decaying average and only a rough guide.) Across all five completed 64-player
runs (the two above, the merge run and two profiled runs below) the world-update median was
41.9–58.9 ms and the p99 79.6–133.0 ms, over 100 ms in four of them. Every run spawns players at
different server-chosen points, so the spread between runs is large.

What it says: the world update grows faster than the player count (the profile below shows why),
the p99 is already past the 100 ms budget at 64 players in most runs, and the median would reach
it somewhere near 100 players (an extrapolation from 8, 32 and 64; not run). A 6 GB heap did
not survive 64 spread players once. The 254-player cap is never the first limit here; the tick
and the heap are.

### Where the stock tick goes (`KNOX_PROBE_PROFILE=1 ./mmo_probe.sh N`)

`knox-ferric` times the server's main subsystems with hooks: inclusive time per tick, outermost
call only (a method's recursion and a subclass's `update` calling its superclass's are not
counted twice). Each hooked call adds about 0.3 µs, so the rows with hundreds of calls per tick
carry up to about 0.1 ms of hook cost. Medians per tick, 12 GB heap, one run each (the 8-player
row is from the first profile run, which had fewer hooks).

| | 8 players | 32 players | 64 players |
|---|---|---|---|
| world update (`preupdate` to `postupdate`) | 4.08 ms | 20.6 ms | 57.6 ms |
| `IngameState.update` | 3.28 | 17.05 | 46.96 |
| `IsoCell.update` | 2.45 | 14.86 | 42.34 |
| `IsoPlayer.update`, players and animals (calls) | 1.47 (35) | 11.25 (85) | 32.35 (163) |
| of which `IsoAnimal.update` (calls) | — | 2.36 (53) | 7.02 (99) |
| **of which `IsoPlayer.updateLOS`** (calls) | — | **10.09 (32)** | **30.01 (47)** |
| `IsoGameCharacter.update` (all characters) | — | 0.65 | 1.37 |
| `BodyDamage.Update` / `StateMachine.update` / `Moodles.Update` | — | 0.23 / 0.15 / 0.07 | 0.50 / 0.30 / 0.17 |
| `NetworkZombiePacker.postupdate` | 0.31 | 1.75 | 5.66 |
| packet handling (`mainLoopDealWithNetData`, calls) | 0.33 (8) | 1.15 (31) | 2.72 (63) |
| `PlayerDownloadServer.update` (p99) | 0.01 (2.6) | 0.45 (2.4) | 1.76 (7.8) |
| `ZombiePopulationManager.updateMain` | 0.04 | 0.11 | 0.19 |
| `IsoZombie.update` | 0 calls | 0 calls | 0 calls |

Read this way:

- **`updateLOS` is the scaling wall.** 32 to 64 players doubled the players and tripled its
  cost (10.1 to 30.0 ms): every player pays for every object on the server. Counted directly
  (`KNOX_PROBE_COUNT_LOS=1`, which hooks `IsoUtils.DistanceTo` and counts the calls made inside
  `updateLOS`, including any its callees make, and how many return under 20 tiles; that hook
  slows the server, so those runs give counts, not timings): about 50,700 checks per tick at 32
  players and 124,500 at 64, of which 0.33% and 0.16% were within range, about 135 and 153
  objects per tick. (Correction to an earlier version of this page, which said the loop "ignores"
  the rest: it does not. The 20-tile count only feeds a local counter. For every object the loop
  fetches its square, asks `ServerLOS.isCouldSee(player, square)` and writes that player's render
  alpha; `isCouldSee` is false for every square outside the player's 96 x 96 `ServerLOS` window,
  and for those objects the alpha write is all that happens on a server.) So the per-player cost
  is a walk of every object on the server, about 0.5–0.6 ms per player per tick at 64 players,
  to do game-state work for the few inside one window. A grid built once per tick (O(objects))
  and queried per player (O(nearby)) removes the players x objects term; what the loop does for
  the objects in the window (`isCouldSee`, `TestZombieSpotPlayer`, the visible-zombie stats)
  stays. That is what `KNOX_FERRIC_LOS_GRID=1` does ([wall 0, built](#wall-0-built-the-updatelos-grid)).
- The character simulation itself is cheap: body damage, moodles, state machines and inventory
  together are under 1.5 ms at 64 players.
- The server does not run zombie AI at all (`IsoZombie.update` is never called): the owning
  clients do. Moving zombies to Knox (step 2) adds work to the server, which Knox's measured
  budget covers (`./check.sh` step 7), and takes it off the players' machines.
- Next after the scan: the zombie packer (5.7 ms at 64), animals (7.0 ms for 99), packets (2.7).

## Wall 0, built: the updateLOS grid

`KNOX_FERRIC_LOS_GRID=1` (`crates/knox-ferric/src/los.rs`, `los_hook.rs`, `jni.rs`; off by
default). What the bytecode says the loop does with an object, on a dedicated server
(`GameServer.server` true):

- every object: fetch its square, then `ServerLOS.isCouldSee(player, square)`. That returns false
  for any square outside `[px - 48, px + 48) x [py - 48, py + 48)`, where `px, py` are the ints
  the LOS thread stored when it last ran (`PZMath.fastfloor` of the player's position);
- `isCouldSee` true (and the player awake): `TestZombieSpotPlayer`, `TestIfSeen`, the visible and
  chasing zombie counts, the jump-scare logic: all game state;
- `isCouldSee` false: `setTargetAlpha(playerIndex, 0)` (1 for the player's own attached animals),
  and some `setAlphaAndTarget` branches (see-everyone admins, invisible characters, grappled
  corpses). Per-player render values. The one server-side reader of target alpha found,
  `MovingObjectUpdateScheduler`, returns `FULL` on a server before it reads it. Every
  server-side player has `playerIndex` 0 (counted below), so the stock server keeps one alpha slot
  per object that whichever player updates last overwrites.

So the grid hands the loop the objects that can be inside that window and leaves the rest out:

- `IsoPlayer.updateLOS` hook: reads the player's position and `ServerLOS`'s stored window centre
  (`findData`, through JNI), takes a snapshot of `IsoCell.objectList` (one `toArray` and one
  position read per object, once per tick, or again when the set's `HashMap.modCount` says an
  object was added or removed), queries a sorted bucket grid for the union of two boxes (around
  the player and around the stored centre, half-side 49 tiles plus a 16-tile margin for movement
  within the tick), and fills one reused `LinkedHashSet` in the stock set's iteration order.
- `IsoCell.getObjectList` hook: the first call inside that `updateLOS` (the loop's own; nothing
  earlier in the method calls it) returns the filtered set. All other calls pass through.
- Any JNI failure, another thread, or nesting falls back to the stock set and is counted (0 in
  every run below).

**Same objects, checked on the real server** (`KNOX_PROBE_LOS_VERIFY=1`: for every object a call
leaves out, the hook asks the stock `ServerLOS.isCouldSee` itself):

| run (16 players, town) | objects left out and checked | `isCouldSee` true on a left-out object | kept objects with `isCouldSee` true | snapshot length vs live `size()` mismatches | `playerIndex != 0` |
|---|---|---|---|---|---|
| default box (49 + 16 tiles) | 15,143,314 | **0** | 163,819 | not counted in this run | 0 |
| control: box 10 + 16 tiles | 18,984,369 | **85,634** | 69,824 | 0 | 0 |
| default box again, ABI-4 agent and mod, ID guard on too | 13,852,857 | **0** | 153,372 | 0 | 0 |
| 32 players, walls 0b, 0c, 0e and 4 and the hand-off on too (`probe-handoff-verify-32`) | 52,893,316 | **2** | 383,663 | 0 | 0 |
| the same, with the violation log (`probe-losverify-handoff-32`, build `8414c315`) | 51,335,356 | **2** | 400,711 | 0 | 0 |
| the same without the hand-off (`probe-losverify-nohandoff-32`) | 36,203,933 | **3** | 286,942 | 0 | 0 |
| 32 players, every fix, hand-off, joining characters relocated (`probe-losverify-relocate-32`, build `98d012a4`; 24 relocated) | 39,186,164 | **0** | 265,319 | 0 | 0 |
| 64 players, the same (`probe-losverify-relocate-64`; 63 relocated) | 87,066,539 | **0** | 530,325 | 0 | 0 |

**Not exact at 32 players, and why.** Three runs gave 2, 2 and 3 left-out objects that the
stock check would have accepted. Each is one (player, object, tick) case where the stock loop
would have done its per-object work and the filtered loop did not. Verify mode now logs each
violation, and all seven are the same kind:

- a *character* (a player) whose snapshot position is a square centre such as (8197.5, 11557.5),
  that is, a spawn point;
- that within the same tick is 127–2,970 tiles away, at its first real position, such as
  (10609.389, 9772.994);
- next to the observing player.

A player that has just joined gets its real position after the tick's snapshot was taken, far
past the 16-tile margin. The next tick's snapshot has it right, so each miss lasts one tick. The
hand-off is not the cause: 3 of the 7 came from the run without it, and its one-call read
matched the per-element JNI reads on all 1,978,539 elements compared.

**Fix built** (on the hand-off path, `los.rs` `LosGrid::relocate`, `los_hook.rs`): every
`updateLOS` query first re-reads the snapshot's characters in one Java call
(`Snapshot.readSome`). Any that moved more than half the margin are tested at their current
position for the rest of the tick. Not every player calls `updateLOS` every tick (38 of 64 calls
per tick at 64 players), so a player cannot relocate itself; this costs one call per query and
is exact for players. A unit test checks that relocated objects are answered where they are now;
its control, a grid that was not told, misses them in more than 100 of 200 cases. On the real
server (part 4 series 4, the last two rows of the table) the relocation fired (24 characters at
32 players, 63 at 64) and the violations went to 0, in 39.2 and 87.1 million left-out objects.
The three earlier 32-player runs of the same set-up without it had 2, 2 and 3. Those runs are the
control, from earlier builds: the same build with relocation switched off was not run. Without the hand-off the old path does not re-read; that path is kept
only as the fallback.

The control shows the check can fail: a box smaller than the window leaves out objects the stock
loop would have done game-state work on, and the hook sees them. Per player the loop was handed
42 objects of the 1,063 in the cell (16 players: 667 of 17,008 per tick).

**Timing, stock vs grid** (`KNOX_PROBE_PROFILE=1 [KNOX_PROBE_LOS_GRID=1] KNOX_PROBE_HEAP=12288m
./mmo_probe.sh N`, run back to back, one run each; raw: `<notes>/knox-server-runs/probe-los-*`):

| players | `updateLOS` ms per tick, p50 (calls) | per call | objects handed to the loop per call | world update median / p99 (ms) | late ticks | load average at start |
|---|---|---|---|---|---|---|
| 32 stock | 13.2 (32) | 413 µs | all (about 1,800) | 25.3 / 50.5 | 0 | 6.2 |
| 32 grid | **8.0** (32) | 251 µs | 55 of 1,813 | 21.3 / 52.6 | 0 | 5.7 |
| 64 stock | 25.8 (37) | 699 µs | all (about 3,000) | 53.7 / 114.9 | 7 of 300 | 8.8 |
| 64 grid | **18.1** (41) | 442 µs | 65 of 3,052 | 50.9 / 95.4 | 2 of 300 | 12.0 |

What that shows, and what it does not:

- The grid takes 30–39% off `updateLOS` and the loop walks 3% of the objects. The world-update
  median moved 16% at 32 players and 5% at 64; the 64-player p99 and late ticks improved, but
  one run each on a machine whose load differed between runs (another VM uses about one core
  throughout) is not enough to claim the p99 change.
- **The target was not met: time per call still grows with the player count** (251 µs at 32,
  442 µs at 64), while the objects handed to each loop grew only from 55 to 65. So most of what
  is left is not the scan. Candidates: the work done for the objects each player can see
  (`TestZombieSpotPlayer`, which on a server may send a `ZombieControl` packet to the zombie's
  owner or call the zombie's `spotted`; `TestIfSeen`), the hook's own snapshot (once per tick,
  about 3,000 objects at 64 players, charged to the first call of each tick), and CPU contention
  from 64 load-tester JVMs on the same machine. Measured below: it is mostly `spotted`.
- Hook cost not in `updateLOS`: the global `getObjectList` hook adds about 0.3 µs to each of the
  other 860 (32 players) to 1,500 (64) calls per tick, so 0.3–0.5 ms per tick.

**Where the rest of `updateLOS` goes** (32 players, profile slots added for the calls made once
per visible object; `probe-los-{stock,grid}-prof2-32`, p50 per tick, calls in brackets):

| | stock | grid |
|---|---|---|
| `IsoPlayer.updateLOS` | 14.4 ms (32) | 10.8 ms (32) |
| of which `TestZombieSpotPlayer` | 9.6 ms (293) | 9.0 ms (268) |
| of which `IsoZombie.spotted` | 9.4 ms (248) | 8.8 ms (237) |
| `TestIfSeen` | 0.14 ms (293) | 0.13 ms (268) |
| the grid hook's own work (snapshot, query, filling the set) | — | 1.1 ms (p99 1.7) |
| everything else in `updateLOS`, mostly the scan | about 4.7 ms | about 0.8 ms |

So at 32 players the scan the grid removes was about a third of `updateLOS`, and its
replacement costs 1.1 ms (about 0.6 µs per object in the once-per-tick snapshot: five JNI calls
per object). **Two thirds is `IsoZombie.spotted`: about 38 µs each time a zombie is told that a
player it can see is there**, once per (player, visible zombie) pair per tick. That cost grows
with players x zombies each can see, which is why `updateLOS` per player keeps growing with the
grid on. On a server `spotted` (`spottedNew` or `spottedOld`, picked by a sandbox option) can
retarget the zombie and call `pathToCharacter`, a path request; which part costs the 38 µs is
not measured yet. That is the next wall (0b): it is the zombie AI the server still runs for
zombies the clients own.

## Wall 0b: every zombie a player sees checks every vehicle on the server

Profile slots inside `IsoZombie.spotted` (grid on, so the scan is gone; `probe-spotted-grid-prof-{32,64}`,
p50 per tick, calls in brackets):

| | 32 players | 64 players |
|---|---|---|
| `IsoPlayer.updateLOS` | 7.29 ms (32) | 18.55 ms (37) |
| `IsoZombie.spotted` (all of it `spottedNew`; `spottedOld` 0 calls) | 5.18 ms (309) | 14.95 ms (369) |
| **of which `IsoZombie.isVehicleBetween`** | **4.45 ms (300): 14.8 µs a call** | **13.87 ms (351): 39.5 µs a call** |
| `NetworkZombieManager.canSpotted` | 0.15 ms | 0.23 ms |
| `setTarget` / `PolygonalMap2.lineClearCollide` / `pathToCharacter` | 0.007 / 0.018 / 0 ms | 0.007 / 0.010 / 0 ms |

`isVehicleBetween(px, py, pz)` walks every vehicle in the cell (`IsoCell.vehicles`, which holds
every parked car in every loaded chunk) and runs `BaseVehicle.getIntersectPoint` on each: the
segment from the player to the zombie, moved into the vehicle's frame and tested against its
script box. Once per (player, visible zombie) pair per tick. Its cost per call nearly tripled
from 32 to 64 players because more players load more chunks and so more parked cars; it is
86–93% of `spotted` and 61–75% of `updateLOS` with the grid on. A second full scan where a
spatial query was meant.

**Knox fix** (`KNOX_FERRIC_VEH_FILTER=1`, `crates/knox-ferric/src/vehicles.rs`, `vehicle_hook.rs`):
hook `isVehicleBetween`; keep a per-tick snapshot of vehicle positions in the same bucket grid as
wall 0 and the largest reach of any vehicle's tested box (`0.5 * extents + |centerOfMassOffset|`,
corner distance); test only the vehicles whose origin lies within that reach (plus 4 tiles of
slack) of the segment's bounding box, each with the stock `getIntersectPoint`, and answer as the
stock loop would (true at the first hit). The geometric claim has a unit test against an
independent segment-rectangle oracle with a control (half the reach misses hits), and two
mutations.

**Same answers, checked on the real server** (`KNOX_PROBE_VEH_FILTER=1 KNOX_PROBE_VEH_VERIFY=1`:
the stock method also runs on every call and its answer is returned; 32 players, grid on;
`probe-veh-{verify,control}-32`):

| run | calls compared | stock answered "a vehicle is in the way" | filtered answer differed | vehicles tested per tick (of the cell's, summed over calls) | hook time per tick |
|---|---|---|---|---|---|
| default (largest reach 3.28 tiles, + 4 slack) | 204,158 | 8,474 | **0** | 63 of 39,788 | 0.40 ms |
| control: reach x 0, slack 0 (the bare segment box) | 205,131 | 11,176 | **1,649** | 30 of 47,000 | 0.39 ms |

The control shows the comparison catches a box that is too small. For scale: the stock method
took 4.45 ms per tick at 32 players in the profile above; the filter's whole hook, stock
`getIntersectPoint` calls included, took 0.40 ms (verify mode, where the stock method also runs,
is not a timing run).

**Timing at 64 players** (profile on, one run each, back to back; `probe-veh-{grid,gridveh,stock}-prof-64`;
the machine's load rose across the three, 7.9 → 11.1 → 13.3 at the start of each, mostly the 64
load-tester JVMs, so the stock run here is worse than the earlier stock runs at 64):

| | stock | grid | grid + vehicle filter |
|---|---|---|---|
| world update median / p99 (ms) | 89.0 / 215.9 | 39.2 / 133.5 | **28.5 / 75.9** |
| late ticks (> 110 ms) of 300 | 106 | 7 | **1** |
| `IsoPlayer.updateLOS` (ms per tick, p50) | 46.8 | 9.7 | **4.2** |
| `IsoZombie.spotted` | 20.3 | 6.8 | 1.3 |
| `IsoZombie.isVehicleBetween` | 18.8 (307 calls) | 6.1 (175) | **0.53 (263)** |
| vehicle filter hook, all of it | — | — | 0.51 ms; 82 vehicles tested per tick of 50,540 |

Against the earlier stock runs at 64 players (world update median 41.9–58.9 ms, `updateLOS`
25.8–30.0 ms), the two fixes together take `updateLOS` to 4.2 ms and the world update to
28.5 ms. Repeated without the profile's hooks: [headline below](#the-three-fixes-together).

## Wall 0c: every animal scans every moving object on the server

With walls 0 and 0b fixed, the largest item left at 64 players was animals: `IsoAnimal.update`,
6.1 ms per tick for 85 animals (about 72 µs each; 3.2 ms for 44 at 32 players). Stock
`IsoAnimal.updateLOS()` (`javap -c`) is wall 0 again: it walks `getCell().getObjectList()`,
every moving object on the server, for every animal on every tick, computes the distance with two
`Math.pow` calls, and calls `BaseAnimalBehavior.spotted(object, false, distance)` for every zombie
on its floor (`|dz| <= 1`, with a square, not grapple-only) and every visible non-animal player,
**at any distance**.

What a far zombie's call does, read from `spotted`'s bytecode: on the server it always runs a
prefix, `spottedChr = null; if (lastAlerted > 0) lastAlerted -= multiplier; if (lastAlerted < 0)
lastAlerted = 0;`, and everything after that needs `distance < 3`, `distance <= 10` or a `seen`
flag only the `<= 10` branch sets for a zombie. So beyond 10 tiles a zombie's call is the prefix
and nothing else. (That prefix runs for every zombie on the animal's floor anywhere on the server,
so the stock alert cool-down, set to 1000 by `respondToSound`, is used up within a tick on any
populated server. Stock behaviour, kept as it is.)

**The fix** (`KNOX_FERRIC_ANIMAL_FILTER=1`, [`animals.rs`](../crates/knox-ferric/src/animals.rs),
[`animal_hook.rs`](../crates/knox-ferric/src/animal_hook.rs)): the loop is handed every player,
every other character, the animal itself, and only the zombies within 10 tiles plus a margin
(default 8, for movement since the per-tick snapshot), in the stock set's order. Other animals,
vehicles and physics objects are dropped (the loop calls nothing for them). The dropped zombies'
prefixes are accounted for exactly:

- `lastAlerted` is raised only by `IsoAnimal.respondToSound` (called from `updateInternal`, not
  from `spotted`) and `AnimalAlertedState.execute` (a state-machine update), so nothing inside the
  loop raises it. When it is zero (or NaN) at the start, no prefix step changes it. When it is
  not, that animal gets the stock set for that tick (counted as `stock set (lastAlerted
  unsettled)`).
- `spottedChr`: every call clears it first and sets it only to its own object. The hook clears it
  before the loop if any dropped zombie is eligible (the stock loop clears it at that zombie's call
  at the latest, and nothing in the loop reads it before a call of its own sets it). After the
  loop, if it holds an object, that object's call was the last one, and the hook clears it if an
  eligible dropped zombie came after that object in the stock order.

The unit test replays 20,000 random loops through a model of the stock loop and of the filtered
loop with both fixes and requires the same end state; dropping the far zombies with no fix
changes the end state in a large share of them, and leaving out either fix alone fails too
(controls in the same test).

**On the real server** (32 players, town, with walls 0, 0b and 4 on; verify mode reads every
dropped zombie's live position, floor, square and grapple flag the stock way before each loop;
`probe-animal-verify-32`, `probe-animal-control-32`):

| run | dropped eligible zombies checked | of them within 10 tiles (violations) | kept zombies eligible within 10 tiles | `spottedChr` cleared after the loop | animals handed the stock set |
|---|---|---|---|---|---|
| filter (10 + 8 tiles) | 77,817,493 | **0** | 10,423 | 3 | 0 |
| control (4 + 0 tiles) | 65,134,492 | **29,315** | 3,521 | 55 | 0 |

Each animal's loop was handed about 33 objects instead of about 1,523 (1,775 of 80,719 per tick
over 53 animals). The after-loop clear fired 3 times in the verify run: cases where the stock
loop would have ended with `spottedChr` cleared by a far zombie and the filtered loop alone would
not. Rerun:

```bash
KNOX_PROBE_LOS_GRID=1 KNOX_PROBE_VEH_FILTER=1 KNOX_PROBE_ID_GUARD=1 KNOX_PROBE_ANIMAL_FILTER=1 KNOX_PROBE_ANIMAL_VERIFY=1 KNOX_PROBE_HEAP=12288m ./mmo_probe.sh 32 town
```

```bash
KNOX_PROBE_LOS_GRID=1 KNOX_PROBE_VEH_FILTER=1 KNOX_PROBE_ID_GUARD=1 KNOX_PROBE_ANIMAL_FILTER=1 KNOX_PROBE_ANIMAL_VERIFY=1 KNOX_PROBE_ANIMAL_RADIUS=4 KNOX_PROBE_ANIMAL_MARGIN=0 KNOX_PROBE_HEAP=12288m ./mmo_probe.sh 32 town
```

**Cost at 64 players** (profile hooks on, walls 0, 0b and 4 on in both; `probe-animal-prof-off-64`
and `probe-animal-prof-on-64`, one run each). The number of animals differs between runs (79 and
94 here, 45 to 94 across this session's runs: the server spawns them with the cells the players
load), so the comparison is per animal:

| run | animals | `IsoAnimal.update` per tick (p50) | per animal | `updateLOS` inside it | per animal | hook's own time per tick |
|---|---|---|---|---|---|---|
| stock loop | 79 | 8.19 ms | 104 µs | 6.83 ms | 86 µs | — |
| filtered | 94 | 5.62 ms | 60 µs | 4.08 ms | 43 µs | 3.44 ms (inside the 4.08) |

Each animal's loop was handed 68 of 3,185 objects. Most of what is left is the hook itself:
about 37 µs per animal, nearly all of it one JNI round trip per handed-on object
(`array_element`, `LinkedHashSet.add`, release), plus the once-per-tick snapshot. That cost is
the next target (a set view over the snapshot, filled with one array copy per call).

Timing runs without profile hooks (three fixes + animal filter against three fixes, 64 players,
alternating): 26.3 ms against 42.4 ms world-update median in pair A, but a 6.5 s build of mine
ran during that three-fix run (17:33Z), so pair A is not a clean comparison. In pair B the
filtered run gave 28.7 ms and the three-fix run 102.8 ms, with 156 late ticks: far outside every
other run of the session (26–42 ms), so I treat that run as disturbed and do not use it. Pair C
(`probe-animal-fix4-64-c` 20:43Z and `probe-animal-fix3-64-c` 20:48Z, load 6.4 and 5.8 at the
start, `knox-server-runs/series/part4-series-2.sh`) is clean: **28.2 ms with the filter against
28.0 ms without**, p99 74.7 against 70.2, no late ticks in either. On this path the filter gains
nothing net at 64 players: its own hook cost (2.45 ms a tick, one JNI round trip per handed-on
object) cancels what it saves the stock loop. The hand-off below removes most of that cost (the
animal hook went from 2,596 to 363 µs a tick in the profiled runs). Its unprofiled on/off pairs
are in series 3.

### The hand-off: the hooks' own cost (`KNOX_FERRIC_HANDOFF=1`)

Most of what the LOS and animal filters still cost was their own JNI traffic: one round trip
per object handed to a loop (`GetObjectArrayElement`, `LinkedHashSet.add`, `DeleteLocalRef`) and
about six per object at every snapshot. The hand-off ([`handoff.rs`](../crates/knox-ferric/src/handoff.rs),
`java/knox/ferric/{Subset,Snapshot}.java`) hands the loop a read-only `Set` view of the
snapshot array instead (the chosen indices written with one `SetIntArrayRegion`) and reads the
whole snapshot with one Java call. Same objects in the same order; in verify mode the one-call
read matched the old JNI reads on all 4,297,306 elements compared (`probe-handoff-verify-32`).

64 players, profile on, every other fix on in both, one run each (`probe-packer-prof-on-64`,
`probe-handoff-prof-64`), p50 per tick. Both may have shared their first minute (server start-up,
before the measured ticks) with another session's build or bench: the load client's test builds
waited for no timing marker then, and knox-region's first bench may have overlapped the start of
the 20:13:58Z run (both sessions' reports). The unprofiled pairs below are the cleaner evidence:

| | old JNI path | hand-off |
|---|---|---|
| LOS hook (snapshot + query + fill) | 1,450 µs | **337 µs** |
| animal hook | 2,596 µs (85 animals: 30.5 µs each) | **363 µs** (71 animals: 5.1 µs each) |
| `IsoAnimal.updateLOS` per animal (the stock loop was 86 µs) | 35.7 µs | **9.5 µs** |
| `IsoAnimal.update` per animal (stock 104 µs) | 46 µs | **20.5 µs** |
| `IsoPlayer.updateLOS` per tick | 4.35 ms (run without the packer filter) | **2.60 ms** |
| world update median | 22.6 ms | **18.8 ms** |

**Without profile hooks**: every fix on (walls 0, 0b, 0c, 0e, 4) in all four runs, with and
without the hand-off, alternating. 64 players, town, build `8414c315`, 21:22–21:47Z
(`probe-handoff-{on,off}-64-{a,b}`, `knox-server-runs/series/part4-series-3.sh`); load 5.8–9.7 at
the starts:

| run | world update median | p99 | late ticks | LOS hook | animal hook | packer hook |
|---|---|---|---|---|---|---|
| hand-off A | **20.6 ms** | 63.3 ms | 1 | 0.34 ms | 0.82 ms | 0.26 ms |
| old path A | 26.6 ms | 66.5 ms | 0 | 1.71 ms | 4.46 ms | 1.35 ms |
| hand-off B | **20.7 ms** | 67.0 ms | 1 | 0.33 ms | 0.53 ms | 0.25 ms |
| old path B | 24.2 ms | 71.6 ms | 0 | 1.66 ms | 2.40 ms | 1.44 ms |

The median falls by 6.0 and 3.5 ms. In pair A that matches what the three hooks stopped costing
(6.1 ms), and in pair B too (4.4 ms, with fewer animals in the old-path run: 62 against 80). The
p99 moves little. Rerun with and without `KNOX_PROBE_HANDOFF=1`:

```bash
KNOX_PROBE_LOS_GRID=1 KNOX_PROBE_VEH_FILTER=1 KNOX_PROBE_ID_GUARD=1 KNOX_PROBE_ANIMAL_FILTER=1 KNOX_PROBE_PACKER_FILTER=1 KNOX_PROBE_HANDOFF=1 KNOX_PROBE_HEAP=12288m ./mmo_probe.sh 64 town
```

## Wall 0e: every connection walks every zombie update

Stock `NetworkZombiePacker.postupdate` (`javap -c`) runs once per tick and, for every connection,
`send(connection)` → `getZombieData(connection, packet)`. That method walks `zombiesProcessing`,
every zombie whose owning client reported it this tick, and queues each one another connection
owns, with an online ID, for which `connection.RelevantTo(x, y, (relevantRange - 2) * 10)` holds.
`RelevantTo` looks only at the connection's four `connectArea` boxes (chunk squares around where
its players connected) and four `releventPos` points (its players), so the work is connections x
zombie updates, almost all of it rejected.

**The fix** (`KNOX_FERRIC_PACKER_FILTER=1`, [`relevance.rs`](../crates/knox-ferric/src/relevance.rs),
[`packer_hook.rs`](../crates/knox-ferric/src/packer_hook.rs)): a hook on `getZombieData` snapshots
`zombiesProcessing` once per tick (positions from the stock `getX`/`getY`), builds the boxes
`RelevantTo` can accept for this connection (each grown by 2 tiles for float rounding and movement
since the snapshot), and hands the stock method a list of only the zombies inside them, in the
stock order, by swapping it into `this.zombiesProcessing` for the call and putting the original
back afterwards (a throw is set aside, the field restored, and the throw re-raised). The stock
loop still does all the choosing and queueing, so a packet that overflows its buffer overflows at
the same zombie as before. Verify mode asks the stock `RelevantTo` about every zombie a call left
out; the control shrinks every box (`KNOX_FERRIC_PACKER_SHRINK`).

**On the real server** (32 players, town, walls 0, 0b, 0c and 4 on; verify mode asks the stock
`RelevantTo` about every zombie update a call leaves out; `probe-packer-verify-32`,
`probe-packer-control-32`, build `1acd491d`, 19:44–19:56Z):

| run | left-out updates checked | of them accepted by stock `RelevantTo` (violations) | kept and accepted |
|---|---|---|---|
| filter (boxes + 2 tiles) | 18,334,612 | **0** | 902,208 |
| control (boxes shrunk 30 tiles) | 28,432,347 | **828,198** | 511,279 |

Each connection's loop was handed about 28 of 614 zombie updates (907 of 19,648 per tick over
32 connections). The animal verify ran in the same filter run, on this build: 36,573,874 dropped
zombies checked, 0 violations. Rerun:

```bash
KNOX_PROBE_LOS_GRID=1 KNOX_PROBE_VEH_FILTER=1 KNOX_PROBE_ID_GUARD=1 KNOX_PROBE_ANIMAL_FILTER=1 KNOX_PROBE_ANIMAL_VERIFY=1 KNOX_PROBE_PACKER_FILTER=1 KNOX_PROBE_PACKER_VERIFY=1 KNOX_PROBE_HEAP=12288m ./mmo_probe.sh 32 town
```

```bash
KNOX_PROBE_LOS_GRID=1 KNOX_PROBE_VEH_FILTER=1 KNOX_PROBE_ID_GUARD=1 KNOX_PROBE_ANIMAL_FILTER=1 KNOX_PROBE_PACKER_FILTER=1 KNOX_PROBE_PACKER_VERIFY=1 KNOX_PROBE_PACKER_SHRINK=30 KNOX_PROBE_HEAP=12288m ./mmo_probe.sh 32 town
```

**Cost at 64 players** (profile hooks on, walls 0, 0b, 0c and 4 on in both; one run each,
`probe-packer-prof-off-64` 20:04Z and `probe-packer-prof-on-64` 20:09Z, p50 per tick; the 20:09Z
run's first minute may have shared the machine with another session's build, see the hand-off
section):

| run | `NetworkZombiePacker.postupdate` | `send` (64 calls) | `getZombieData` (64 calls) | zombie updates handed per connection |
|---|---|---|---|---|
| stock loop | 5.71 ms | 3.36 ms | 3.10 ms | all (~874) |
| filtered | **3.49 ms** | **1.60 ms** | **1.37 ms** | 36 of 874 |

The hook's own work is about 1.0 ms of the 1.37 (it must be inside it: `send`, which calls
`getZombieData`, took 1.60 in all): snapshot, boxes, and one JNI `ArrayList.add` per handed-on
update, the same kind of per-element JNI cost the hand-off removed from the LOS and animal hooks.
What is left of `postupdate` is mostly `updateAuth` (1.6–2.1 ms; not read yet). "Zombies known" by the fake clients is no check on this
filter: it did not fall even in the control run, which really drops relevant updates (828,198),
so those clients learn of zombies through another path; the verify run is the evidence.

## Wall 0d: the route left

`IsoPlayer.updateLOS` calls `ServerLOS.isCouldSee(this, square)` once per object it looks at
(pc 448). `isCouldSee` starts with the private `findData(player)`: a walk over `playersMain` from
index 0 until `entry.player == player`. `playersMain` changes only in `addPlayer` and
`removePlayer`, both under its lock. The LOS thread copies it under the same lock and computes
each player's view in that order. Two routes were ruled out by reading the jar:

- a redirect target that returns the cached entry needs `ServerLOS$PlayerData` in its descriptor,
  and that class is package-private;
- a class in `zombie.network` itself fails the class loader's signer check, because
  `projectzomboid.jar` is signed (`META-INF/PROJECTZ.SF`).

What remains, with public types only: redirect that one `isCouldSee` call to a helper that moves
the calling player's entry to index 0 of `playersMain` (under its lock, found by a field
`MethodHandle`), then calls the stock `isCouldSee`. Its `findData` then stops at the first entry.
That costs one walk per player per tick instead of one per object. It changes only the order
the LOS thread visits players in. Not built: at 64 players the walk costs about 0.1 ms a tick.
It is worth building once more than about 200 players can be tested.

## Wall 0f: every zombie checks every connection for its owner

Stock `NetworkZombiePacker.updateAuth()` (`javap -c`, 42.22.2) runs once per tick, in
`postupdate`, and calls `NetworkZombieManager.updateAuth(zombie)` for every zombie in the cell.
That method returns at once only when the zombie has an owner that changed less than 2 s ago.
Otherwise, after two cases that pick a player directly (one grappling the zombie, or its target
player when in range), it walks every connection in `GameServer.udpEngine.connections`. For each
one other than the current owner and not being disconnected, it asks every alive player slot
`getRelevantAndDistance(zx, zy, relevantRange - 2)`. That is finite only when the zombie is in a
square box of half side `(relevantRange - 2) x 8` tiles around the player. A player replaces the
best so far only when it is 1.618 times nearer, and the first one found wins a tie. If nobody
qualifies and the zombie is a reanimated player, a second walk over every connection looks for
the dead player whose corpse it is. The common case, an owner kept for more than 2 s, is
therefore zombies x connections every tick.

**The fix** (`KNOX_FERRIC_AUTH_FILTER=1`; [`auth.rs`](../crates/knox-ferric/src/auth.rs),
[`auth_hook.rs`](../crates/knox-ferric/src/auth_hook.rs),
[`AuthRedirect.java`](../crates/knox-ferric/java/knox/ferric/AuthRedirect.java),
[`AuthView.java`](../crates/knox-ferric/java/knox/ferric/AuthView.java)). ferric's
`redirect_call` patches four kinds of call site, with the counts checked by `javap`:

- the per-zombie call in the packer's loop (1 site);
- `List.size()` (5) and `List.get(int)` (4) in `updateAuth(IsoZombie)`, all on the connection
  list;
- its one `isReanimatedPlayer()` (1), where the view switches off before the walk that needs
  every connection.

Once a tick, the hook on `NetworkZombiePacker.updateAuth()` takes one Java call that copies every
zombie's and player's position, and Rust computes each zombie's candidate connections: those
with a player whose box, grown by 1 tile, holds the zombie, in ascending list order. While one
zombie is decided, the stock code's `size()` and `get(i)` on the connection list see only its
candidates. It visits the same connections in the same order, minus ones whose players all give
an infinite distance, which add nothing to its choice. All the deciding is still stock code. The
filter stays in probe mode (counting, filtering nothing) until one tick shows every redirect in
place. `SwitchZombiesOwnershipEachUpdate` (a round-robin over all connections) turns it off for
the tick.

**Tests.** `java/check/AuthCheck.java` (in `check.sh`) checks the view's behaviour:

- the view itself, a re-sync after a zombie is removed mid-loop, other threads, a changed list
  size, and probe mode;
- 4,736 random decisions written in the stock loop's shape, which pick the same owner through
  the view as through the full list;
- a control that drops one finite connection, which changed 1,678 of them.

Four deliberately broken views (`get` ignoring the candidates, a size one too large, no re-sync,
never switching on) all fail it. `auth.rs`'s tests run 180 random worlds at map coordinates
near 0, 10,000 and 19,000, with half the zombies on or one rounding step off a box edge:
margin 0 gives exactly the stock test's set for every zombie, a 1-tile margin gives a superset,
always ascending and with no repeats, and the control (boxes shrunk 4 tiles) misses stock
candidates.

**On the real server** (64 players, town, every other fix and the hand-off on, build `8414c315`,
`probe-authverify-64`, 21:02Z). For every filtered zombie, verify mode asks the stock
`getRelevantAndDistance` about every alive player of every left-out connection that the stock
loop would have looked at; a finite answer is a miss.

- ferric applied all four patches (1, 1, 5 and 4 sites), and the filter went live after 43 probe
  ticks.
- Per tick it handled about 2,082 zombies, all of them filtered, none passed to the stock list.
- The stock loop walked 2,253 candidate connections a tick in place of 133,248 zombie x
  connection pairs: about 1.1 per zombie instead of 64.
- The hook cost 117 µs a tick (p50).

| run | left-out players asked the stock test | finite (misses) | kept players finite | candidate lists out of order |
|---|---|---|---|---|
| filter (boxes + 1 tile) | 109,624,653 | **0** | 1,095,983 | 0 |
| control (boxes shrunk 24 tiles, `probe-authctl-64`) | 116,304,151 | **841,677** | 155,998 | 0 |

Rerun:

```bash
KNOX_PROBE_LOS_GRID=1 KNOX_PROBE_VEH_FILTER=1 KNOX_PROBE_ID_GUARD=1 KNOX_PROBE_ANIMAL_FILTER=1 KNOX_PROBE_PACKER_FILTER=1 KNOX_PROBE_HANDOFF=1 KNOX_PROBE_AUTH_FILTER=1 KNOX_PROBE_AUTH_VERIFY=1 KNOX_PROBE_HEAP=12288m ./mmo_probe.sh 64 town
```

The control is the same with `KNOX_PROBE_AUTH_SHRINK=24`.

**Cost** (profile hooks on, every other fix and the hand-off on in both; one run each,
`probe-auth-on-prof-64` 21:12Z and `probe-auth-off-prof-64` 21:17Z, p50 / p99 per tick):

| run | `NetworkZombiePacker.updateAuth` | `NetworkZombiePacker.postupdate` | zombies in the cell |
|---|---|---|---|
| stock connection walk | 2.00 / 3.88 ms | 3.15 / 6.55 ms | (not counted) |
| filtered | **1.13 / 1.54 ms** | **2.28 / 3.68 ms** | 2,443 |

The filter's own hook is 0.13 ms of the 1.13. The rest is the stock per-zombie work outside the
connection walk (the 2-second check, the grapple and target cases, the owner's own distance,
`moveZombie`), about 0.4 µs per zombie. What scaled with players is gone: the walk per zombie is
now about one connection instead of 64. At 64 players that saves 0.9 ms a tick; at N players,
with zombies growing with N, the stock walk grows as N squared and the filtered one as N.

**Without profile hooks** (every other fix and the hand-off on in all four, alternating, 64 players,
town, `knox-server-runs/series/part4-series-4.sh`, 22:28–22:59Z, load 6.4–9.8 at the starts):

| run | world update median | p99 | max | late ticks | zombies in the cell | filter's hook p50 |
|---|---|---|---|---|---|---|
| filtered A | 17.05 ms | 67.6 ms | 112.1 ms | 1 | 2,180 | 0.12 ms |
| stock walk A | 17.58 ms | 64.9 ms | 89.7 ms | 0 | (not counted) | |
| filtered B | 21.33 ms | 67.4 ms | 99.3 ms | 0 | 2,697 | 0.15 ms |
| stock walk B | 21.48 ms | 65.3 ms | 121.7 ms | 1 | (not counted) | |

The median falls by 0.5 and 0.15 ms, less than the 0.9 ms the profiled pair measured, and less
than the 4 ms the medians move between pair A and pair B. At 64 players these runs cannot resolve
the saving; the profiled pair and the scaling above are the case for the fix. The p99 and the
maximum do not improve. In verify mode the filter changed no owner (0 misses, above).

## The three fixes together

Stock against walls 0, 0b and 4 switched on together (`KNOX_PROBE_LOS_GRID=1
KNOX_PROBE_VEH_FILTER=1 KNOX_PROBE_ID_GUARD=1`), 64 players, town layout, no profile hooks,
alternating with a 60 s pause between runs, same pinned ABI-4 agent and mod
(`knox-server-runs/final-series.sh`; results `probe-final-*`). Load average 5–7 at each start
(a VM on this machine and the 64 client JVMs).

| run | world update median | p99 | max | late ticks (> 110 ms) of 300 | loop period p99 |
|---|---|---|---|---|---|
| fixed A | **26.0 ms** | 85.5 ms | 150.6 ms | 3 | 108.0 ms |
| stock A | 54.1 ms | 99.5 ms | 125.4 ms | 2 | 104.3 ms |
| fixed B | **29.0 ms** | 153.9 ms | 344.2 ms | 9 | 161.8 ms |
| stock B | 45.6 ms | 123.5 ms | 168.5 ms | 9 | 135.0 ms |

The median world update halves (2.08× and 1.57× in the two pairs; 27.5 against 49.9 ms on
average). **The tail does not improve reliably:** p99 was better in pair A and worse in pair B,
and the fixed B run had the worst single tick (344 ms). The spikes are not explained yet (no
profile in these runs; candidates are the machine's load, GC and the subsystems below). Rerun:

```bash
KNOX_PROBE_LOS_GRID=1 KNOX_PROBE_VEH_FILTER=1 KNOX_PROBE_ID_GUARD=1 KNOX_PROBE_HEAP=12288m ./mmo_probe.sh 64 town
```

```bash
KNOX_PROBE_HEAP=12288m ./mmo_probe.sh 64 town
```

**Every built fix together** (walls 0, 0b, 0c, 0e and 4: `KNOX_PROBE_LOS_GRID=1
KNOX_PROBE_VEH_FILTER=1 KNOX_PROBE_ID_GUARD=1 KNOX_PROBE_ANIMAL_FILTER=1
KNOX_PROBE_PACKER_FILTER=1`, no hand-off, no profile hooks) against stock. 64 players, town, two
alternating pairs, build `1acd491d`, 20:23–20:43Z (`knox-server-runs/series/part4-series-2.sh`,
results `probe-all-64-*`, `probe-stock-64-*`):

| run | load at start | world update median | p99 | max | late ticks (> 110 ms) of 300 |
|---|---|---|---|---|---|
| all fixes A | 7.0 | **22.8 ms** | 55.2 ms | 71.1 ms | 0 |
| stock A | 6.8 | 54.7 ms | 97.8 ms | 111.7 ms | 3 |
| all fixes B | 4.6 | **24.1 ms** | 69.3 ms | 112.1 ms | 1 |
| stock B | 17.1 | 60.7 ms | 121.3 ms | 156.5 ms | 8 |

The median is 2.4 times lower in pair A and 2.5 in pair B. Stock B started under another
session's build (load 17), so its numbers are probably pessimistic and pair A is the cleaner one.
Unlike the three-fix pairs above, the tail improved in both pairs as well: p99 fell from 98 to 55
ms and from 121 to 69. In these runs none of the slowest ticks held a GC or safepoint pause longer than 0.04 ms
(the gc.log check of the slowest ticks). The slowest ticks of the fixed runs grew in no profiled
series or hook either: their cause is still open (JFR run in series 3). Rerun:

```bash
KNOX_PROBE_LOS_GRID=1 KNOX_PROBE_VEH_FILTER=1 KNOX_PROBE_ID_GUARD=1 KNOX_PROBE_ANIMAL_FILTER=1 KNOX_PROBE_PACKER_FILTER=1 KNOX_PROBE_HEAP=12288m ./mmo_probe.sh 64 town
```

The same set with the redirect (`KNOX_PROBE_REDIRECT=1`, the LOS and animal sets through
`redirect_call` instead of a `getObjectList` hook) ran once (`probe-redirect-all-64`, 20:18Z).
Every one of the 113,479 `updateLOS` calls took the filtered set through the redirected call site,
and none got the stock set. That is the redirect proven on the real server with 64 players. Its
world update median of 26.2 ms came from a run that started at load 17, so it says nothing yet
about the redirect's cost against the hook. It also overlapped another session's work: the load
client's 1,000-client mock run went from 20:18:44 to 20:19:37Z, the first 50 s of this run, during
server start-up and before the measured ticks (that session's own report). The call counts
above do not depend on timing; its times are not used anywhere.


What is left in the 64-player tick with walls 0 and 0b fixed (profile, `probe-veh-gridveh-prof-64`,
p50 per tick; the world update was 18.5 ms by `IsoWorld.update`): animals 6.1 ms for 85
(`IsoAnimal.update`, about 72 µs each), the zombie packer 4.6 ms (`NetworkZombiePacker.postupdate`),
`updateLOS` 4.2 ms, packets 3.0 ms, player downloads 1.4 ms (p99 5.3). (`updateRemotePlayer`,
4.5 ms for 64, is not extra: it calls `ServerLOS.updateLOS`, which calls `IsoPlayer.updateLOS`,
and the profile's times are inclusive, so 4.2 of its 4.5 ms is `updateLOS`.) Animals are now
looked inside ([wall 0c](#wall-0c-every-animal-scans-every-moving-object-on-the-server)); the
packer, packets and downloads not yet. Per the owner's
direction each is a candidate for a Knox-owned Rust simulation in place of the vanilla one, not
only an in-place fix; animals are named explicitly (the stock server runs every animal's
`IsoPlayer`-derived update at about 72 µs each). A replacement the clients must agree with
(animal positions and states, zombies) needs the client mod of step 2.

## What fills the slowest ticks

With walls 0 to 0e fixed and the hand-off on, a 64-player run (`probe-jfr-all-64`, part 4 series
3) had a world-update median of 19.5 ms, a p99 of 61.7 ms and a maximum of 118.0 ms. Java Flight
Recorder sampled the main thread (`KNOX_PROBE_JFR=1`: the profile settings with method sampling
at its fastest), and `jfr_slow_ticks.py` lines the samples up with the mod's tick times:

- the three slowest ticks (118.0, 106.1 and 66.2 ms) had no blocking event, no GC pause and no
  safepoint over 0.06 ms inside them. They are work on the main thread;
- their leaf frames are chunk loading and unloading: `zombie.entity.util.Array.removeValue` (13
  of 69, 37 of 78 and 19 of 45 samples), then `HashMap.getNode`,
  `TilePropertyAliasMap.getIDFromPropertyName`, `PropertyContainer.AddProperties`,
  `IsoObject.couldBePoweredByGenerator`, `ServerMap$ServerCell.Unload` and
  `IsoGridSquare.setBlockedGridPointers`;
- over the whole recording, 875 of the main thread's 55,020 samples end in `removeValue`: 586
  through `EntityBucket.updateMembership` ← `EntityBucketManager.updateBucketMembership` ←
  `EngineEntityManager.removeEntityInternal`, and 289 in `removeEntityInternal` itself. The whole
  chain (565 and 278 of them): `GameServer.main` → `ServerMap.postupdate` →
  `ServerMap$ServerCell.Unload` → `IsoChunk.removeFromWorld` → `IsoObject.removeFromWorldToMeta`
  → `IsoObject.removeFromWorld` → `GameEntity.removeFromWorld` →
  `GameEntityManager.UnregisterEntity` → `Engine.removeEntity` → ... → `removeValue`. A few come
  from items removed over the network (`RemoveItemFromSquarePacket`). `ServerMap.postupdate`
  unloads every cell that has fallen out of every player's reach in the same tick (`javap`);
- over the measured ticks, the main thread's samples fall under `IsoWorld.update` 36% (97% of
  that `updateWorld`), `GameServer.mainLoopDealWithNetData` 16% (77% parsing packets,
  `INetworkPacket.parseServer`; 14% `PacketsCache.isLimitExceeded`),
  `NetworkZombiePacker.postupdate` 14% (81% `updateAuth`,
  [wall 0f](#wall-0f-every-zombie-checks-every-connection-for-its-owner), which was off in this
  run) and `IsoPlayer.updateLOS` 3%.

**Correction (same session):** the first reading of this recording said 4, 3, 2 and 1% for those
roots and that JFR had cut most stacks at 64 frames. Both were wrong. `jfr print` cuts every
stack to **5 frames** unless it is given `--stack-depth`, so roots deeper than that were not seen.
`jfr_slow_ticks.py` and `<notes>/knox-server-runs/jfr_callers.py` now ask for 256 frames. Both
now stream `jfr`'s output: the first version loaded it whole, which for this recording meant a
JSON text of more than 2 GB. The streaming one reproduces the earlier counts exactly (875 of
55,020; 586 and 289) and peaks at 516 MB resident. The recording itself held the stacks: JFR
records 64 frames by default, and the probe now records 256 (`probe-jfr-deep-64`, series 4).

Rerun: `KNOX_PROBE_LOS_GRID=1 KNOX_PROBE_VEH_FILTER=1 KNOX_PROBE_ID_GUARD=1
KNOX_PROBE_ANIMAL_FILTER=1 KNOX_PROBE_PACKER_FILTER=1 KNOX_PROBE_HANDOFF=1 KNOX_PROBE_JFR=1
KNOX_PROBE_HEAP=12288m ./mmo_probe.sh 64 town`, then `python3 -I jfr_slow_ticks.py
sandbox/probe/town-64-grid-idguard-veh-animal-packer-handoff-jfr`.

### With full stacks and the ownership filter on (`probe-jfr-deep-64`, series 4)

All of walls 0 to 0f plus the hand-off, 64 players, town, JFR recording 256 frames a stack.
World update median 20.8 ms, p99 59.8 ms, max 91.1 ms, 0 late ticks. The measured window was
22:58:18–22:58:48Z. Another session's game client ran on this machine from 22:55:20 to 22:57:42Z,
during this run's start-up and join, and had ended before the measured ticks began. The main
thread gave 5,412 samples over the 300 measured ticks, 18 a tick. Only 1 of them was in the loop's
sleep and 18 in native code: JFR all but never samples a sleeping thread. So the shares below are
shares of the thread's working time. (The first version of `jfr_slow_ticks.py` divided by
wall-clock time and printed "3.8 samples in a median tick", which was wrong; fixed.)

| under | share of the thread | what is inside |
|---|---|---|
| `IsoWorld.update` | 45% | `updateWorld` 97%: `IsoCell.update` 77%, `MovingObjectUpdateScheduler.postupdate` 23% |
| — per-object updates (`MovingObjectUpdateSchedulerUpdateBucket.update`) | 26% | players' `IsoPlayer.update` 49%, animals 26%, vehicles 18%, ECS `frameStep` 7% |
| — per-object post-updates (`...UpdateBucket.postupdate`) | 10% | `IsoPlayer.postupdate` 89%, `BaseVehicle.postupdate` 10% |
| `GameServer.mainLoopDealWithNetData` | 17% | packet handlers: `parseServer` 71%, `PacketsCache.isLimitExceeded` 17% |
| `ServerMap.postupdate` | 16% | chunk unload (the `removeValue` chain, [wall 0g](#wall-0g-entity-removal-scans-every-entity)) |
| `NetworkZombiePacker.postupdate` | 8% | `updateAuth` 60% (filtered), `send` 32% |
| `IsoPlayer.updateLOS` | 5% | the stock loop over the grid's subset |
| outside those roots | 20% | `GameEntityManager.Update` → `Engine.update` → `UsingPlayerUpdateSystem.update` 6%, `ConcurrentLinkedDeque` (`BitHeader` pools) 2.5%, `AnimalSynchronizationManager.sendUpdateToClient`, `IsoObject.save` (chunk saves), `vehicleNetworkSound.server.Manager.getVehiclesRelevantToConnection` (`javap`: `update` calls it for every connection, and it walks every vehicle in the cell, so connections × vehicles: a candidate wall like 0b) |

The players' own update and post-update are now the largest per-player cost on the main thread.
Together they come to about 22% of the working time: 690 samples directly under the bucket's
update and about 480 under its post-update, of 5,412. Applied to the 20.8 ms median tick that is
about 4.5 ms for 64 players, about 70 µs per player; applied to the mean tick, a little more. With
the ECS's `UsingPlayerUpdateSystem` (6%) the per-player share is nearer 28%. Inside `IsoGameCharacter.update` (the shared part):
`BodyDamage.Update` 46%, `StateMachine.update` 17%, `Moodles.Update` 16%, `calculateStats` 11%.
Zombies cost almost nothing on the server's main thread: no sample has `IsoZombie.updateInternal`
in it. In 42.22.2 multiplayer, clients own and simulate zombies. Vehicles spend 7% of the bucket in
`BaseVehicle.couldSeeIntersectedSquare`.

What it means for scale: about 70 µs per player and tick is 70 ms a tick at 1,000 players on one
thread, before packets, LOS and chunk work. No in-place fix to a single loop gets a 10 Hz tick
there. The per-player body, moodle and stat updates have to leave the main thread: run in
parallel per region, or done by Knox's own Rust player simulation. Per the owner's direction both
are open (step 3, regions).

Rerun: the series 4 command with `KNOX_PROBE_AUTH_FILTER=1 KNOX_PROBE_JFR=1`, then `python3 -I
jfr_slow_ticks.py sandbox/probe/town-64-grid-idguard-veh-animal-packer-auth-handoff-jfr`. The roots
used here are now all in the script's `ROOTS`. `IsoGameCharacter.update`'s breakdown came from a
scratch copy that also listed it.

## Wall 0g: entity removal scans every entity

Stock 42.22.2 (`javap -c`): `EngineEntityManager.removeEntityInternal(entity)` calls
`entities.removeValue(entity, true)`, and `EntityBucket.updateMembership(entity)` calls
`entities.removeValue(entity, true)` on each bucket the entity leaves. `removeValue` walks the
array until it finds the same object, then calls `removeIndex`. The engine's array holds every
ECS entity in the loaded world, so removing k entities costs k times that array. A chunk unload
removes thousands.

What makes a constant-time fix exact: both arrays are built `new Array(false, 16)`, unordered,
so `removeIndex(i)` moves the last element into slot `i`. Each holds an entity at most once:
`addEntityInternal` throws if the entity is already in `entitySet`, and a bucket adds an entity
only while its bucket bit is clear and removes it only while the bit is set. So the scan finds the
entity's only position. If that position is known, `removeIndex` there leaves exactly the array
the scan would have left, element for element and in the same order.

The fix (`KNOX_FERRIC_ENTITY_INDEX=1`, `crates/knox-ferric/java/knox/ferric/EntityIndex.java`,
`entity_hook.rs`): four `redirect_call` patches send the only writers of those arrays, the
`Array.add` and `Array.removeValue` calls in `addEntityInternal`, `removeEntityInternal` and
`updateMembership` (one each, `javap`), to `EntityIndex`. The fields are private and their
`ImmutableArray` views read-only. `EntityIndex` keeps each entity's position in an identity map
and calls the same `removeIndex`. It serves nothing until it is armed (the first
`ServerMap.preupdate`, on the main thread) and has seen each of the four sites once, so a redirect
that did not apply leaves the game stock. A position is used only after checking that the array
holds the entity there. Anything unexpected takes the stock call, and that array's index is
rebuilt from its contents before it is used again. That covers a stale or missing position, a
second copy, a call from another thread, an ordered array and an equality removal. This one is
Java, not Rust: the work is a map update of tens of nanoseconds per add and remove, and a JNI
round trip for each would cost more than the map.

Tests (`./check.sh`, `java/check/EntityIndexCheck.java`, against the game's own `Array`):

- random add / remove sequences on four arrays, once through the stock calls and once through the
  four targets, compared after every call: 202,935 indexed removals, 0 differences. Arrays filled
  before arming, absent entities, equality removals, other threads and second copies are each
  exercised, and verify mode (every position against the stock scan) saw 0 differences;
- nothing is indexed before arming, or before every site was seen;
- control: positions left stale on purpose (`CONTROL`) are caught by the checks (same results).
  With the checks off, the same control gives 18,777 differences, so the comparison catches a
  wrong position;
- mutations (`<notes>/knox-server-runs/mutate_java.py`): the five `EntityIndex` mutations
  (moved element not updated, positions unchecked, a second copy unnoticed, live before every
  site, rebuild keeping the last copy) all fail the check;
- timing, printed only: removing 12,500 of 50,000 entities in random order took 94.9 ms stock and
  4.5 ms indexed.

**On the real server** (64 players, town, every other fix, the hand-off and the ownership filter
on; part 4 series 5, `probe-entity-verify-64` 23:03Z and `probe-entity-control-64` 23:10Z):

| run | live | removals indexed | stock path | missing / stale / duplicates | rebuilds (elements) | verify checked / differed | largest array |
|---|---|---|---|---|---|---|---|
| verify | yes | 48,199 | 0 | 0 / 0 / 0 | 7 (262) | 48,199 / **0** | 39,545 |
| control (moved positions left stale) | yes | 49,613 | 0 | 0 / **635** / 0 | 642 (13,770,842) | 49,613 / **635** | 40,375 |

In the verify run, every indexed removal's position was compared with the stock scan's, and none
differed. The 7 rebuilds are the first indexing of each array (the engine's and six buckets'),
done from their contents at arming. In the control run the index did not update the element moved
into a gap. Verify saw 635 wrong positions, and the checks caught all 635 before use (stale 635).
Each one cost a full rebuild, 13.8 million elements in all. The server kept going with all 64
players: the index fell back to an exact array, as designed. So the comparison can see a wrong
position, and the checks keep the game right when one happens. Rerun:

```bash
KNOX_PROBE_LOS_GRID=1 KNOX_PROBE_VEH_FILTER=1 KNOX_PROBE_ID_GUARD=1 KNOX_PROBE_ANIMAL_FILTER=1 KNOX_PROBE_PACKER_FILTER=1 KNOX_PROBE_HANDOFF=1 KNOX_PROBE_AUTH_FILTER=1 KNOX_PROBE_ENTITY_INDEX=1 KNOX_PROBE_ENTITY_VERIFY=1 KNOX_PROBE_HEAP=12288m ./mmo_probe.sh 64 town
```

The control adds `KNOX_PROBE_ENTITY_CONTROL=1`.

**Does it reach the slow ticks?** Yes. JFR with the index on (`probe-jfr-entity-64`, series 5, the
same set and 64 players) against the index-off JFR run of series 4 (`probe-jfr-deep-64`). Over the
measured ticks, `Array.removeValue` was on the main thread's stack in 80 of 5,412 samples with
the index off and in **0 of 4,713** with it on. `knox.ferric.EntityIndex` itself appears in 4. The
three slowest ticks with the index on were 100.9, 45.8 and 45.4 ms (91.1, 84.0 and 65.7 ms off).
The 100.9 ms tick is a Lua event (`Lua.Event.trigger`, 59 of its 77 samples) and erosion's timer.
The two 45 ms ones are chunk loading (`IsoGridSquare.setBlockedGridPointers`,
`PropertyContainer.AddProperties`, `TilePropertyAliasMap.getIDFromPropertyName`). None of the
three holds a removal. Count rerun: `<scratchpad>/jfr_count.py` reads both recordings the way
`jfr_slow_ticks.py` does.

**Unprofiled on / off pairs** (series 5, 23:18–23:41Z; every other fix, the hand-off and the
ownership filter on in all four):

| run | world update median | p99 | max | late ticks | zombies in the cell |
|---|---|---|---|---|---|
| index on A | 19.8 ms | 66.5 ms | 84.2 ms | 0 | 2,524 |
| index off A | 14.7 ms | 48.2 ms | 60.0 ms | 0 | 2,089 |
| index on B | 17.9 ms | 37.6 ms | 47.7 ms | 0 | 2,890 |
| index off B | 15.9 ms | 46.3 ms | 55.3 ms | 0 | 2,199 |

These pairs cannot show the effect. Both index-on runs happened to get 15–30% more zombies. The
tail was better in pair B and worse in pair A. Removals are 1.5% of the main thread's samples
(index off), so the median should not move by more than about 0.3 ms either way. The direct
measure is the time inside the removal path. `KNOX_FERRIC_ENTITY_TIMED=1` does that: it times every
removal on both sides, through the same redirects, and with the index off every call takes the
stock scan. Tests: `EntityIndexCheck` (timed without the index stays on the stock path,
unmeasured ticks are not counted, other threads' tick calls are ignored) and 3 more Java
mutations, all caught.

**Timed on the server** (series 6, 64 players, every other fix, the hand-off and the ownership
filter on; `probe-entity-timed-on-64` 00:39Z, `probe-entity-timed-off-64` 00:44Z; 299 measured
ticks each):

| | removals | time in the removal path | per removal | per tick (mean) | slowest tick's removals | slowest single removal |
|---|---|---|---|---|---|---|
| stock scan | 10,866 | 121.1 ms | 11,141 ns | 405 µs | **19.6 ms** | 311 µs |
| index | 9,474 | 4.8 ms | **502 ns** | 16 µs | **1.1 ms** | 19 µs |

Each removal is 22 times cheaper. The 502 ns includes the timer's own two `nanoTime` calls. The
worst tick spent 19.6 ms removing entities with the stock scan, and 1.1 ms with the index. In
this one pair the run with the index also had the lower tail: p99 40.3 against 66.6 ms, max 47.0
against 109.6 ms, 0 against 1 late tick. It is one pair, but it agrees with the JFR reading.

## Wall 5: the tick rate

The 42.22.2 dedicated server ticks when `limit.Check()` passes in its main loop (`javap -c
zombie.network.GameServer`, `main`): `limit` is `new UpdateLimit(100L)` (pc 2706 to 2713, `ldc2_w`
long 100), and between checks the loop sleeps
`clamp((5,000,000 - (nanoTime - start)) / 1,000,000, 0, 100)` ms. `setLockFPS(10)` (pc 2720) only
seeds the loop's FPS estimate. The first attempt hooked `setLockFPS`, and its two 20 Hz runs (part
4 series 3, 600 ticks each) kept a 100 ms loop period: `probe-hz20-all-64` (every fix) and
`probe-hz20-stock-64` (stock). As a 10 Hz pair they say what 20 Hz would ask: with every fix the
world update took 18.8 ms median (p99 55.9), stock 44.8 ms (p99 86.3), against a 50 ms budget.

`UpdateLimit.Check()` (bytecode) passes when more than `delay` ms passed since `last`. It then
adds `delay` to `last`, so a late tick is caught up, or resets `last` after three periods. Its
public `setUpdatePeriod(long)` sets `delay`. The gate (`KNOX_FERRIC_TICK_HZ`, `tick_gate.rs`,
`java/knox/ferric/TickGate.java`) redirects the four `UpdateLimit.Check()` calls in
`GameServer.main` to `TickGate.check`. The tick limiter is the one whose delay is the stock 100 ms
(the other three are static limiters of 2000, 1000 and 1000 ms). It gets `round(1000 / hz)` ms
through its own `setUpdatePeriod`, and the stock `Check` does the rest.

What a faster tick must not change is the game per real second:

- the clock and movement already follow the measured period. `GameServer.main` sets
  `GameTime.fpsMultiplier = 60 / fps` every tick, `fps` being its estimate of the real tick rate
  (it moves 5% of the way to `1000 / dt` per tick, rising by at most 1 a tick);
- `Rand.AdjustForFramerate(n)` does not. On the server it is `(int) (n * 0.33333334f)` at any
  rate (a 1-in-n chance per 30 fps frame becomes 1-in-n/3 per 10 Hz tick), so at 20 Hz those
  events would come twice as often. Its one `RandStandard.AdjustForFramerate` call is redirected
  to `TickGate.adjust`, which first scales `n` by `hz / 10`. All 47 Java callers go through
  `Rand.AdjustForFramerate` (`javap` over the jar), and no vanilla Lua calls it;
- vanilla server-side Lua `OnTick` handlers (`forageServer.relevanceTick`, the radio cooldowns in
  `ISRadioInteractions`) count with `getTimestampMs` or `getMultiplier`, so they hold;
- the 29 classes that read `getLockFPS` (`javap` over the jar): most are client UI and
  rendering. On the server, `IsoZombie.updateInternal` adds `1000 / getLockFPS()` ms per tick to
  a remote zombie's `lastRemoteUpdate` (its timeout), so the `setLockFPS` hook's rewrite to the
  asked rate keeps that per second. `IsoPhysicsObject.update` (thrown and flying objects) uses
  `GameServer.server ? 10 : getLockFPS()` and steps by `30 / fps`, so that literal 10 is patched
  to the rate too (`tick_gate::INT_SITES`). `ThumpState`, `GameTime` and
  `IsoGameCharacter.doSleepSpeech` read it only while all players sleep (single player);
- not audited: other per-tick counters in Java, mods' Lua, what clients do with twice as many
  updates, and the bandwidth of twice as many packets.

Each half waits for proof of the other: the period changes only after `adjust` was called once,
and `adjust` scales only after the tick limiter came through `check`. A redirect that did not
apply leaves the server at the stock 10 Hz. `KNOX_FERRIC_TICK_GATE=1` installs the gate at 10 Hz
for the control run: it changes nothing and counts the world clock the same way (game ms per real
second over the measured ticks).

Tests (`./check.sh`, `java/check/TickGateCheck.java`, against the game's own `UpdateLimit`):

- only the first 100 ms limiter gets the period, and only after `adjust` was seen. The 1000 and
  2000 ms limiters keep theirs, and so does a second 100 ms one;
- over one real second the armed 20 Hz limiter passed 19 checks; the control (a stock limiter
  polled the same way) passed 10;
- scaled chances through the server's formula give the 10 Hz events per second at 15, 20, 30 and
  60 Hz (worst case a third of the rounding allowance). Control: unscaled chances at 20 Hz are off
  at 4,282 of 4,282 values tried;
- three mutations (period set before `adjust`, every 100 ms limiter taken, chances not scaled) all
  fail it.

**On the real server** (64 players, town; part 4 series 6, 00:49–01:04Z; 90 s of warm-up and 30 s
measured at both rates, i.e. 300 measured ticks at 10 Hz and 600 at 20 Hz):

| run | loop period median / p99 | late ticks (> 110% of the period) | world update median / p99 / max | world clock, game ms per real s |
|---|---|---|---|---|
| 10 Hz, gate as the control, every fix | 100.0 / 104.7 ms | 0 of 300 | 18.5 / 45.3 / 82.4 ms | 15,885 |
| **20 Hz, every fix** | **49.9 / 55.7 ms** | **16 of 600 (2.7%)** | 14.3 / 42.2 / 79.3 ms | 15,672 (−1.3%) |
| 20 Hz, stock | 51.3 / 86.6 ms | 89 of 600 (14.8%) | 41.1 / 82.6 / 168.6 ms | 15,081 (−5.1%) |

At 20 Hz with every fix the server keeps its 50 ms period: p99 55.7 ms, and 2.7% of ticks run over
55 ms (none over 110 ms). The control's counters show the gate did nothing at 10 Hz (no period
set, no chance scaled). At 20 Hz it set the period once and scaled 4.2 million chances. Stock at
20 Hz misses one tick in seven. The world clock runs within 1.3% of 10 Hz with the fixes, and
5.1% slow on stock. A tick that runs late advances the clock by one period, not by the time it
took, so a late tick loses game time. The clock's loss tracks the late ticks.

**Correction:** part 4 series 5 also ran these three with the probe's default warm-up of 900
ticks, which is only 45 s at 20 Hz. Clients were still joining when the measured ticks began (59
of 64 were in at 60 s), so those 20 Hz runs had p99s of 216–236 ms and a world clock 14% slow.
They measured joins, not the tick rate. The series 6 runs above replace them.

Not checked yet: a real game client at 20 Hz, mods' Lua, and bandwidth. `play-server.sh` stays
at 10 Hz by default, and `KNOX_PLAY_TICK_HZ=20` is there to try it. Rerun the 20 Hz row:

```bash
KNOX_PROBE_LOS_GRID=1 KNOX_PROBE_VEH_FILTER=1 KNOX_PROBE_ID_GUARD=1 KNOX_PROBE_ANIMAL_FILTER=1 KNOX_PROBE_PACKER_FILTER=1 KNOX_PROBE_HANDOFF=1 KNOX_PROBE_AUTH_FILTER=1 KNOX_PROBE_ENTITY_INDEX=1 KNOX_PROBE_TICK_HZ=20 KNOX_PROBE_WARMUP=1800 KNOX_PROBE_TICKS=600 KNOX_PROBE_HEAP=12288m ./mmo_probe.sh 64 town
```

The stock row keeps only `KNOX_PROBE_TICK_HZ=20`, the warm-up, the ticks and the heap. The control
replaces the rate with `KNOX_PROBE_TICK_GATE=1` at the default warm-up.

## Wall 1: the population manager hears about 64 cells

`LoadedAreas.set()` on the server builds two lists for `libPZPopMan`
(`ZombiePopulationManager.n_loadedAreas`): one area per player, and one area per loaded server
cell, `(wx * 8, wy * 8, 8, 8)` in chunks. Both are capped at 64 entries by `add()`. Each player
keeps 6–8 cells loaded here (8 players: 62 cells; 16: 103), so the cell list overflows at around
nine or ten players who are not standing together. Of the two lists, only the player list is
read on the Java side (`isOnEdge`); the cell list goes to the native side only.

**Knox fix (in `knox-ferric`, `KNOX_FERRIC_MERGE_CELLS=1`, off by default):** the cell list is
replaced by an exact rectangle cover of the same cells (`crates/knox-ferric/src/areas.rs`). A
block of cells around a player becomes one area. The cover never adds a chunk that was not
offered and never leaves one out (unit tests with random cell sets and negative controls; 3
mutations caught). The hook cannot add calls of its own, so the cover is computed from one update
and written into the next update's `add` calls: the native side gets the same cells one update
(100 ms) late. Hook cost: two hooked calls per cell per update, about 0.3 µs each.

### Stock vs merge

`KNOX_PROBE_HEAP=12288m KNOX_PROBE_MERGE=0|1 ./mmo_probe.sh N spread`, one run each. The probe
maps each client's spawn chunk (from its own log) onto the areas that reached `add` on the last
update, and counts the zombies the client knows about at its last report.

| players | merge | cells offered | areas sent | clients with 0 zombies | median zombies known | world update median / p99 (ms) |
|---|---|---|---|---|---|---|
| 16 | off | 103 | 64 | 3 of 16 | 20 | 6.3 / 24.5 (6 GB heap) |
| 16 | on | 120 | 17 | 5 of 16 | 21 | 8.5 / 32.5 |
| 32 | off | 188 | 64 | 6 of 32 | 40 | 29.7 / 54.4 |
| 32 | on | 183 | 27 | 7 of 32 | 26 | 14.0 / 38.9 |
| 64 | off | 310 | 64 | 9 of 64 | 39 | 41.9 / 79.6 |
| 64 | on | 332 | 53 | 9 of 64 | 40 | 58.9 / 103.3 |

With merge on, every client's spawn cell is inside an area that was sent, no update ran short of
calls, nothing was refused, and the parity check against `n_loadedAreas`'s flag never failed.
But the number of players who see no zombies did not go down.

In the stock 64-player run the 9 players with no zombies were all among the 35 whose cell was
dropped (0 of the 29 whose cell was sent), which looks like the cap at work. It is not: the cell
list is in loading order, so players who joined later have their cells past the 64th, and in the
merge run, where every cell is sent, the later half of the players still saw far fewer zombies
(7 of 32 with none, median 30.5 known, against 2 of 32 and 50.5 for the first half). Join order
explains the stock-run pattern; the dropped cells do not. What `libPZPopMan` uses the cell list
for remains unknown (closed native code). The world-update differences go both ways between runs
because every run spawns players at different server-chosen points; they are not an effect of
the merge.

So: the overflow is real and removable, and removing it is not the fix players would notice.
The 64-entry cap on the **player** list (wall 2), which the Java side does read, is the one to
test next, at more than 64 players.

## The other walls: designs

- **Wall 0 (`updateLOS` scan):** built, [above](#wall-0-built-the-updatelos-grid). What is left:
  the `getObjectList` hook is global, so every other caller pays about 0.3 µs per call for
  nothing (450–600 calls per tick at 16 players); ferric's ABI 4 call-site patch (a call turned
  into a static call, being built in the acoustics project) would redirect only the call inside
  `updateLOS` and drop that cost.
- **Wall 2 (player list):** same cover trick does not apply directly, because player areas
  overlap and the Java side reads this list (`isOnEdge`). On the Java side the cap is three `int`
  literals in 42.22.2 (`javap -c zombie.popman.LoadedAreas`): `new int[256]` twice in the
  constructor (64 areas x 4) and `count >= 64` in `add()`; `copy`, `setPrev` and
  `compareWithPrev` loop by `count`. ferric's `patch_int` can change all three. What it cannot
  show is how much the native side (`ZombiePopulationManager.n_loadedAreas(int count, int[] areas,
  boolean)`, in libPZPopMan) can hold: handing it more than 64 could overrun a fixed buffer
  without crashing, so a larger list is not handed to libPZPopMan. The route below removes the
  question instead.
- **Walls 1 and 2, the Rust route: a Knox population manager in place of libPZPopMan (design,
  not built).** The Java side talks to libPZPopMan only through static native calls made from
  `ZombiePopulationManager` (42.22.2, `javap`): `n_init`, `n_config*`, `n_setSpawnOrigins`,
  `n_updateMain`, `n_getAddZombieCount` and `n_getAddZombieData(i, ByteBuffer)` (the spawn
  records: x, y, z, direction, state flags and four ints, which `updateMain` turns into real
  zombies through the stock `addZombieStanding` / `addZombieMoving`), `n_loadedAreas`,
  `n_loadChunk`, `n_addZombie` (a real zombie becoming virtual), `n_registerZombie` /
  `n_releaseZombie`, `n_aggroTarget`, `n_save` / `n_saveCell`, `n_stop` and the radar calls. Each
  is an `invokestatic` call site, which ferric's `redirect_call` can point at a static method of
  a knox-ferric Java class whose body knox-ferric hooks (a call redirected into that jar
  loads and verifies in 42.22.2, the acoustics session's `ferric/engine_redirect.sh`, 0 players;
  with players it is run `probe-redirect-all-64`; hooking a method of a class in the jar is not
  yet tried). Then
  libPZPopMan never runs. Knox's horde tier (4 million zombies
  inside a 60 Hz budget, `./check.sh` step 7) is the virtual population, the loaded areas are
  Knox's own (any number of players), and real zombies near players are still made by the stock
  Java code, so clients see and own ordinary zombies and need no mod. Not a parity fix: the stock
  spawn rules live in native code that is not read here, so Knox's own rules replace them and
  have to be written down and tested as such (conservation: every zombie is virtual in Knox or
  real in the cell, never both or neither; no spawn in a player's view; density per chunk inside
  the sandbox options' bounds).
- **Wall 3 (255 connections): more than literals.** The literal sites in 42.22.2 (`javap -c`):
  `new UdpEngine(defaultPort, udpPort, 255, ...)` in `GameServer.startServer` (pc 35),
  `SlotToConnection = new UdpConnection[255]` in `GameServer.<clinit>` (pc 165),
  `connectionArray = new UdpConnection[256]` in `UdpEngine.<init>` (pc 62), and the `MaxPlayers`
  option's bound `(1, 254, 32)` in `ServerOptions.<init>` (pc 544). ferric's `patch_int` can
  change all four. The other eleven `sipush 255` sites in `UdpEngine` and `GameServer` are byte
  masks or an IP-octet check. The catch: the native RakNet layer reports a new connection's
  index to Java in **one byte**. `UdpEngine.decode`, case 19 (new incoming connection), does
  `index = getByte() & 255`, then `addConnection(index, guid)` and `connectionArray[index]`.
  Past 256 connections, two would share an index. So a Java-side index is needed too: redirect
  `addConnection`'s index to one Java allocates (connections are also mapped by RakNet GUID, in
  `connectionMap`). That works only if no native call takes the index back. Of
  `RakNetPeerInterface`'s native methods only `getGuidFromIndex(int)` takes one, and only
  `zombie.core.raknet.TestServer` calls it (a string scan of the jar). Sends (`sendNative`),
  disconnects and pings go by GUID. **Built and run on the server: 300 players at once**,
  [below](#wall-3-on-the-server-300-players).
- **Wall 4 (zombie IDs):** built, [below](#wall-4-built-network-ids-that-skip-live-objects).
- **Wall 5 (10 Hz):** a gate is built, [above](#wall-5-the-tick-rate). Not yet known: what
  the clients do with updates twice as often (their interpolation was written for 10 Hz) and
  what the doubled packet rate costs. Step 2, where Knox sends zombie and player state at its
  own rate (Knox's tick is 60 Hz), is still the end state.
- **Walls 6–8:** step 2 (server-authoritative Knox zombies), then step 3.

## Wall 3 on the server: 300 players

`KNOX_FERRIC_CONN_CAP=1024` (`crates/knox-ferric/src/conn_slots.rs`). It has two hooks and six
literals:
- **The hooks.** `UdpEngine.addConnection(index, guid)` gets the lowest free Java slot in place of
  the native one-byte index, and `removeConnection(guid)` frees it.
- **The literals,** each one site in 42.22.2 (`javap -c`):
  - `startServer`'s 255 (maxConnections);
  - `SlotToConnection[255]`;
  - `connectionArray[256]`;
  - the MaxPlayers option's bound of 254;
  - `ServerOptions.getMaxPlayers()`'s `Math.min(254, ...)`;
  - `vehicleNetworkSound.server.Manager`'s `Connection[256]`.
- **The first-tick read.** It reads every array's length and grows the slot table only to the
  smallest of them, so a literal that was not applied can't leave a slot past its array.

The players are the load-client session's Rust client (r4): one process, one socket per player,
town layout. Every other fix is on, at 10 Hz.

| run | players in the world | refused | server exceptions | world update median / p99 / max | late (> 110 ms) |
|---|---|---|---|---|---|
| 128 (stock cap) | 128 of 128 | 0 | 0 | 24.1 / 53.4 / 70.8 ms | 0 of 300 |
| 254 (stock cap) | 254 of 254 | 0 | 0 | 38.1 / 64.8 / 84.3 ms | 1 of 300 |
| 254 again (series 9) | 254 of 254 | 0 | 0 | 36.8 / 69.8 / 151.4 ms | 1 of 300 |
| **254, stock, every fix off** (series 9) | 254 of 254 | 0 | 0 | **132.4 / 231.5 / 297.9 ms** | **236 of 300** |
| 300, cap 1024, first four literals only | **251** of 300 | 44 `ServerFull`, 5 login timeouts | 1,169 `ArrayIndexOutOfBounds` | 36.0 / 60.4 / 158.6 ms | 1 of 300 |
| **300, cap 1024, all six** | **300 of 300** | **0** | **0** | 41.2 / 85.5 / 166.4 ms | 2 of 300 |

The third row is the control for the last two literals. It is the same command as the fourth,
without them:
- **`getMaxPlayers` clamps at 254.** The 255th login got `AccessDenied ServerFull` (the clients'
  own logs say so for all 44), though the ini's MaxPlayers was 1023.
- **The vehicle-sound array.** The one connection that got slot 256 threw in `Manager.connect`.
  It then threw on every tick in `Manager.updateConnection`, which aborts the rest of
  `IngameState.UpdateStuff` for that tick.

Both were found from that run's logs, then searched for across all 5,125 classes in the jar:
- arrays allocated with 254–257 elements;
- every read of `UdpConnection.index` or `getIndex()`: 12 in 5 classes, and only `connectionArray`
  and this `Manager` index arrays with it;
- `SlotToConnection`'s users, which loop up to `getMaxConnections()`.

In the fourth run, the first tick read 1024 / 1025 / 1024 / 1025 and `getMaxPlayers` 1023. The
native index is one byte: its highest value was 255. For 44 connections it collided with a live
connection, and the hook gave each a free slot (highest slot 299). The one server-log error
besides join noise, a WorldGen `WindowShape` property lookup, is in the control too.

Tests:
- `conn_slots` unit tests: slots, growth, a full table, and the literals. The controls: at the
  stock cap every literal keeps its stock value, and the native byte collides for 344 of 600
  connections.
- Mutations, all caught: either new literal left at its stock value; the vehicle-sound site
  dropped.

Rerun (series 7):
```bash
KNOX_PROBE_LOS_GRID=1 KNOX_PROBE_VEH_FILTER=1 KNOX_PROBE_ID_GUARD=1 KNOX_PROBE_ANIMAL_FILTER=1 KNOX_PROBE_PACKER_FILTER=1 KNOX_PROBE_HANDOFF=1 KNOX_PROBE_AUTH_FILTER=1 KNOX_PROBE_ENTITY_INDEX=1 KNOX_PROBE_CLIENT=rust KNOX_PROBE_RUST_CLIENT=$HOME/knox-loadclient/dist/r4/knox-loadclient KNOX_PROBE_CONN_CAP=1024 KNOX_PROBE_HEAP=16384m KNOX_PROBE_WARMUP=2100 KNOX_PROBE_TIMEOUT=1000 ./mmo_probe.sh 300 town
```

**Stock against every fix at 254 players** (series 9, both runs with the server's own player
count at 254 on every measured tick):

| 254 players | world update median / p99 / max | loop period median / p99 | late ticks |
|---|---|---|---|
| stock | 132.4 / 231.5 / 297.9 ms | 140.6 / 242.6 ms | 236 of 300 |
| every fix | 36.8 / 69.8 / 151.4 ms | 100.1 / 105.6 ms | 1 of 300 |

So stock PZ cannot hold 10 Hz with 254 players: it misses 79% of its ticks and runs at about
7 Hz (152 ms a frame over the whole run). With the fixes it holds 10 Hz, and the median world
update is 3.6 times faster.

**Correction: a stock run that measured an empty server.** Series 8's first stock 254 run reported
a median of 1.4 ms. It measured nothing:
- The stock server ran at about 208 ms a frame while the players were on.
- So its warm-up of 1,800 frames took about 6 minutes, longer than the load client's lifetime
  (240 s, computed for 10 Hz).
- All 254 clients finished and left in one frame (231 "connection is null" lines). The measured
  ticks came after that.
- JFR showed no player, animal or packet work on the main thread then (1 sample a tick, against
  30 with the fixes).

Two changes stop that happening again:
- `mmo_probe.sh` now keeps the Rust client for its whole timeout.
- knox-ferric reads the server's own player count (`GameServer.getPlayerCount()`) on every
  measured tick. The probe prints `INVALID` and exits 3 when the count is ever below the clients
  asked for.

The control is the old 240 s lifetime: it gave a player count of 0 and `INVALID`, exit 3. Every
fixed run on this page held 10 Hz (100 ms a frame in its server log), and the probe stopped each
of its clients only after the results were written, with no "connection is null" in its log. So
those numbers stand.

What this does not show:
- **No stock control at 128 or 300.** 300 cannot be run on stock (its cap is 254 players). At 64
  and 254 the fixes' effect is measured (above).
- **No real game client past 255.** The Rust client is a load client. A real client's view of a
  300-player server (player list, chat, map) is not checked.
- **Memory did not cap the next size.** The server held 17.4 GiB resident at 300 with a 16 GiB
  heap, but only 9.4–10.6 GiB was live after a collection. 500 then ran in the same 16 GiB heap
  ([below](#500-players-on-one-server-and-where-one-server-stops)).
- **Where the tick time goes at 300 (JFR, series 8; JFR slows the server, so these are shares,
  not times).** The main thread took 30 samples a tick at a 43.4 ms median. Where they went:
  - `IsoWorld.update` 45%. Inside it, `IsoCell.ProcessObjects` 27%: players' `update` half of that,
    animals 30%, vehicles 13%. Players' `postupdate` took another 10%.
  - Packet handling (`mainLoopDealWithNetData`) 12%.
  - The zombie packer 9%: `updateAuth` (the ownership filter) half of it, `send` 37%.
  - `updateLOS` only 3%.

  The per-player update and post-update are again the largest stock cost, about 70 µs a player a
  tick. That is the next wall at this size. The world update median went from 24.1 ms at 128 to
  41.2 ms at 300, inside the 100 ms tick. Rerun with `KNOX_PROBE_JFR=1`, then
  `python3 -I jfr_slow_ticks.py <run dir>`.

## 500 players on one server, and where one server stops

**One stock 42.22.2 `GameServer` process held 500 players at 10 Hz** (series 10, 2026-11-29
07:25Z, `probe-rust-cap1024-500-hdr`). That is every fix (walls 0, 0b, 0c, 0e, 0f, 4 and 0g,
plus the hand-off), the 1,024-slot connection table (wall 3), the bit-header pools (wall 0h,
below), the town layout, one r4 load-client process for all 500, and a 16 GiB heap.
- **Players:** 500 of 500 in the server's world on every measured tick
  (`GameServer.getPlayerCount` min 500). The load client had 0 closed and 0 send errors, with a
  loop max of 6–20 ms and 65.7 MB RSS for all 500.
- **Tick:** world update median 66.6 ms, p99 107.1 ms, max 239.3 ms. The loop period median was
  99.9 ms (p99 121.8). 5 of 300 ticks were late (over 110 ms). No GC cycle and no safepoint fell
  in the measured ticks.
- **Connections:** 500 added, 0 refused. The highest slot was 499; the native index wrapped at 255,
  and 244 connections got a slot other than their native index.
- **Server log:** one exception, the `WindowShape` world-generation lookup every control run
  logged. No `ServerFull` and no "connection is null".
- **Memory:** 10.5 GiB live after a collection (9.4–10.6 at 300), 14.4 GB resident. That is
  about 5 MB of live heap per added player in this layout.

### Wall 0h: the bit-header pools (`KNOX_FERRIC_HEADER_POOL=1`)

Every chunk, square and object the server saves or sends to a client takes a `BitHeader` from
one of four `ConcurrentLinkedDeque`s and gives it back. The main, `LoadChunk` and `SaveChunk`
threads share them. At 300 players the deques' `poll` was about 4.4% of the main thread's JFR
samples, under `PlayerDownloadServer.update` (chunk downloads).

Five ferric redirects send the four `poll` calls in `BitHeader.getHeader`, and the `offer` in
each header class's `release()`, to `knox.ferric.HeaderPool`. It keeps a stack per thread and per
deque (up to 256 headers, for the first 32 threads), and falls back to the stock deque when its
stack is empty or full.

The bytes written do not change. Stock `release()` resets a header before giving it back, and
`getHeader` sets the buffer and write flag on whatever it gets, so a reused header is the same as
a new one.
- `java/check/HeaderPoolCheck.java` writes one workload (nested headers of all four sizes,
  flags, payload, reads back) twice. The first pass uses the game's own `allocWrite` /
  `allocRead` / `release`. The second uses what the redirects make of them, with the game's real
  header classes and real deques. 226,099 bytes matched. Control: a pool that hands a header out
  without removing it fails.
- 8 Java and 4 Rust mutations were caught.

In the 500-player run, all 289.3 million polls were served from the thread's own stack: 305 new
headers were made, and no call reached the stock deque. **Its own time effect was not measured
separately** (no on/off pair).

### The line: tick time against players

| Players | Fixes | World update median | p99 | Late ticks (of 300) |
|---:|---|---:|---:|---:|
| 64 | every fix | 18.2 ms | 48.0 | 0 |
| 128 | every fix | 24.1 | 53.4 | 0 |
| 254 | every fix | 38.1 / 36.8 | 64.8 / 69.8 | 1 / 1 |
| 300 | every fix, cap 1024 | 41.2 | 85.5 | 2 |
| 500 | every fix, cap 1024, header pools | 66.6 | 107.1 | 5 |
| 254 | **stock** | 132.4 | 231.5 | 236 |

A straight line fits all six fixed runs:
- **median = 9.8 ms + 0.111 ms per player**, no run more than 1.8 ms off;
- **p99 = 36.2 ms + 0.141 ms per player**, no run more than 7.2 ms off.

Rerun the fit with `python3 fit.py` (the scratch script in this session's notes,
`knox-server-runs/fit.py`).

What the line says for one process, with every fix:
- **About 450 players smoothly.** The p99 reaches the 100 ms tick there. At 500 it was 107 ms,
  with 5 late ticks in 300.
- **About 810 players at most.** The median reaches 100 ms there. Past that, one main thread
  cannot hold 10 Hz at all. This is a straight-line extrapolation past 500, not a measurement.
- **Stock cannot hold 10 Hz at 254.** Its median is 132 ms (stock tops out at 254 players).

The 0.11 ms per player is main-thread work done once per player each tick. At 300 (JFR, above),
it went to the player's own update and post-update (body damage, moodles, stats, animation), to
per-connection packet handling, and to the zombie packer's sends.

Limits of this line:
- It is the town layout: every player is within about 40 tiles, sharing chunks. Spread players
  load more chunks each, which costs memory and chunk sends.
- Only the 500 run had the header pools on.

### Scaling past one process

Per process, the ceiling moves only if the per-player cost falls. Halving it (for example, Knox's
own Rust simulation of remote players' body, moodles and stats, which the owner allowed) would
put about 900 players under the p99 budget.

Across processes, the route is step 3: one server per map region, behind one Rust front door.
Each region process holds about 450 players at 10 Hz in about 14 GiB.
- This 36 GiB, 12-core machine fits two.
- A 128 GiB, 32-core box fits about eight, roughly 3,600 players.

That grows with the hardware. It needs the Knox client mod to move a player from one region's
server to the next (the owner decided every player installs it). Not built.

Rerun the 500 run:
`KNOX_PROBE_CLIENT=rust KNOX_PROBE_LOS_GRID=1 KNOX_PROBE_VEH_FILTER=1 KNOX_PROBE_ID_GUARD=1
KNOX_PROBE_ANIMAL_FILTER=1 KNOX_PROBE_PACKER_FILTER=1 KNOX_PROBE_HANDOFF=1 KNOX_PROBE_AUTH_FILTER=1
KNOX_PROBE_ENTITY_INDEX=1 KNOX_PROBE_HEADER_POOL=1 KNOX_PROBE_CONN_CAP=1024 KNOX_PROBE_HEAP=16384m
KNOX_PROBE_WARMUP=2400 KNOX_PROBE_TIMEOUT=1500 ./mmo_probe.sh 500 town`
(`<notes>/knox-server-runs/series/part4-series-10.sh`). To play on the same setup, run
`./play-server.sh`.

## Where the 0.11 ms per player goes at 500, and walls 0i, 0j, 0k

**JFR at 500 players, every fix and the header pools on** (series 11, `probe-rust-cap1024-500-jfr`).
The run itself was 63.0 ms median, p99 95.3, 3 late ticks, so it repeats series 10. Main-thread
shares over the 30 measured seconds (15,879 samples):
- **`IsoWorld.update` 45.6%.**
  - Moving objects' update 27.1%: players 16.0%, animals 7.1%, vehicles 2.5%.
  - Players' post-update 10.1%, which is 83% animation: `AdvancedAnimator`, `ActionContext`,
    `AnimationPlayer`.
- **The zombie packer 10.5%.**
- **Packet handling 12.3%.** The largest piece is `ZombieSimulationPacket.parse` at 7.5%.
- **Chunk downloads (`PlayerDownloadServer`) 10.6%.**
- **The vehicle sound manager 3.8%.**

The per-player update itself (body damage, moodles, stats, LOS) is about 33 µs of the 111 µs
slope. Most of the rest is work that grows with players times something else. Three such scans
were exact to cut:

| Wall | Stock scan | Share at 500 | Knox | Checked on the server (500 players) |
|---|---|---:|---|---|
| 0i | `parseZombie`: `getZombieList().contains(zombie)` for every zombie update a client sends, a scan of about 4,400 zombies | 3.2% | `ListIndex`: a remembered position, checked against the list; searched only when out of date | 7,625,620 lookups, 0 differed; 99.9% answered at the remembered position |
| 0j | vehicle sound manager: every vehicle × every connection × every tick, with `isRelevant` false for any silent vehicle | 3.8% | `SoundRelevance`: the sounding vehicles listed once per pass, in stock order | 1,267,197 calls, 0 differed (but no vehicle made a sound, so every set was empty both ways) |
| 0k | `checkIsNearVehicle`: every vehicle for every player, twice per update (`DistTo` is \|dx\|+\|dy\| < 3.5) | 1.9% | `NearVehicle`: only vehicles in nearby 16-tile cells, with an 8-tile slack for vehicles that move within a tick | 1,254,878 calls, 0 differed; it asked 477,468 vehicles in all |

All three are ferric redirects to Java in knox-ferric's jar (`src/scan_fixes.rs`). Switches:
`KNOX_FERRIC_ZOMBIE_LIST_INDEX`, `KNOX_FERRIC_SOUND_FILTER`, `KNOX_FERRIC_NEAR_VEHICLE`, and
`KNOX_PROBE_SCAN_FIXES=1` in the probe. The verify modes compute each answer the stock way and
compare (`KNOX_PROBE_SCAN_VERIFY=1`). `java/check/ListIndexCheck.java` holds two 2-million-step
workloads with 0 answers different, and its control (positions trusted without looking) gives
651,430 wrong answers.

**Timing, 500 players** (one run each, the same command otherwise):

| Run | Median | p99 | Late ticks (of 300) |
|---|---:|---:|---:|
| Series 10, without 0i–0k | 66.6 ms | 107.1 | 5 |
| Series 11, without 0i–0k, JFR on | 63.0 | 95.3 | 3 |
| Series 14, with 0i, 0j and 0k | 59.3 | 105.3 | 5 |

The JFR shares predicted about 5.7 ms. The median fell by 3.7–7.3 ms against the two runs
without the fixes, which themselves differ by 3.6 ms. **So the gain is about the predicted size,
but within the spread of single runs. The p99 did not move:** the slowest ticks are elsewhere.

**Two lessons from getting 0j onto the server:**
- **The game jar is signed.** A helper class placed in the game's own package (to reach the
  package-private `Connection`) was refused: "signer information does not match", 2,711 times in
  series 12, each cutting `IngameState.UpdateStuff` short. That run's tick times are not valid;
  its 0i numbers are.
- **ferric's redirect takes exact descriptors only.** A target taking the connection as `Object`
  was refused, so the call stayed stock (series 13).
- **The fix:** `SoundRelevance` lives in `knox.ferric`. It reaches `isRelevant` through
  `MethodHandles.privateLookupIn`, and it is compiled against a compile-only public stand-in for
  `Connection` (`java/stubs/`, never in the jar), so its descriptor is exact.
- `java/check/SoundRelevanceCheck.java` checks the lookup against the real signed jar. Its control
  is a private lookup into `java.lang.String`, which must be refused.

**What is left of the per-player cost:**
- player animation in the post-update (about 8% of the main thread at 500);
- the players' own update: body damage 3.2%, LOS 3.9%, moodles and stats about 2.7%;
- the packer's owner lookups (about 1.9%);
- re-serialising chunks for each download (10.6%; 1.9% of it is still the header pools' own
  calls).

Those are the candidates for Knox's own Rust simulation of remote players, which the owner
allowed. None is built.

## Wall 4, built: network IDs that skip live objects

`zombie.network.IsoObjectID.allocateID()` is `nextId = (short)(nextId + 1); if (nextId == -1)
nextId++; return nextId;` and never looks at its own `idToObjectMap`. After 65,535 allocations
it returns IDs of objects that may still be alive, and the caller's `put(id, obj)` replaces the
live one in the map (for zombies, `ServerMap.zombieMap`, which the network code resolves IDs
through).

`knox-ferric` hooks `allocateID` on every `IsoObjectID` map (zombies, animals and the rest;
`crates/knox-ferric/src/ids.rs`, `ids_hook.rs`). It always counts the IDs the stock counter hands
out that its map still holds. With `KNOX_FERRIC_ID_GUARD=1` such an ID is replaced by the next
free one in the stock order and the counter is moved there; when there is no collision the stock
ID is returned untouched, so a server that never wraps sees no change. Cost: one boxed
`containsKey` per allocation (a few allocations per second here).

Waiting 65,535 allocations takes hours at the creation rates measured here, so the test aims the
counter instead (`KNOX_FERRIC_ID_AIM=1`, test only): at the first zombie allocation after the
warm-up the zombie map's counter is set just before its smallest live ID, the state a wrap
reaches by itself.

Result (16 players, town, one run each; `KNOX_PROBE_ID_AIM=1 [KNOX_PROBE_ID_GUARD=1] ./mmo_probe.sh 16`;
raw: `<notes>/knox-server-runs/probe-ids-*`):

| run | aimed at (live zombie IDs then) | zombie allocations after the aim | stock counter produced a live ID | handed out a live ID | IDs the guard stepped over | errors |
|---|---|---|---|---|---|---|
| control: no guard | 6377 (839) | 63 | 62 | **62** | — | 0 |
| guard | 11310 (1,195) | 247 | 27 | **0** (each replacement checked against the map just before it is returned) | 1,139 | 0 |

Without the guard, 62 of the 63 new zombies after the wrap took the ID of a zombie that was still
alive, and `put` dropped the old one from `zombieMap`. With it, the counter jumps past each run of
live IDs. The pure part (the stock order, the skip over `-1` and the `i16` wrap, aiming) has unit
tests with a control (`crates/knox-ferric/src/ids.rs`). Not tested: what clients see after a
stock collision (the probe's clients do not report it), and the guard under a map that is
nearly full (it then searches up to 65,535 IDs in one call; never reached here).

## Step 2: Knox-authoritative zombies

Knox already owns a full zombie world in Rust: active zombies with flow-field chasing, a 4-million
horde tier stepped on its own thread, ragdolls, vehicles, hearing, a zero-stall save, and an
area-of-interest network packer. Measured (`./check.sh`, synthetic players, not game clients):
2,000 players, 105,000 active and 4,000,000 horde zombies in 8.5 ms median, 9.9 ms p99 per tick
(60 Hz budget 16.7 ms), 0 allocations per tick, 1 thread and 8 threads give the same state hash;
4,000 players with 120,000 active in 12.3 / 14.1 ms. 256 real UDP bots join and get snapshots.

What is missing between that and a game client: the client side. A client mod has to take Knox's
zombie snapshots and drive the client's `IsoZombie` objects from them (position, state, animation
cue), instead of the stock ownership protocol. On the server, `knox-ferric` already suppresses
`libPZPopMan` (`KNOX_FERRIC_TAKEOVER=1`); with no client side that only removes zombies.

**The owner's decision (about 23:50Z, 2026-11-28, relayed verbatim by the knox-acoustics-rebuild
session):** "yes, every player installs the Knox client mod". So steps 2 and 3 may assume a
client mod on every client. The aim, in the same conversation: "maximum realism and pushing
Zomboid to the edge using Rust", replacing the stock server architecture. ferric leaving its
sandbox is still a separate approval. The JFR reading above gives step 2 a second job. With
clients owning zombies, the server's main thread spends almost nothing on them. The per-player
work, body, moodles and stats, about 70 µs a player and tick, is what a Knox player simulation
would take over.

## Step 3: regions behind one front door

Each region of the map (for example Muldraugh, West Point, Riverside, Louisville split further)
runs its own stock-protocol server process, sized under the knee measured above (which moves
up once wall 0 is fixed). A Rust gateway
holds each client's one connection and routes it to the region the player is in; at a border it
logs the player into the next region in the background and switches over when it is ready. The
hard part is identity: online IDs are slot-based and per process, so the gateway must remap
player, zombie and object IDs packet by packet, which means knowing every packet type that
carries one. With Knox owning zombies (step 2) and players' positions, the zombie half of that
traffic no longer goes through the stock packets at all.
