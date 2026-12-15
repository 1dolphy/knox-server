# Knox Server — Architecture & Wire Specification

Knox Server upgrades Project Zomboid **Build 42.22.2**'s dedicated server architecture on two complementary tracks:
1. **Live JVM Server Acceleration & Horizontal Clustering (`knox-ferric` + `knox-frontdoor`)**: Drops directly onto the stock 42.22.2 `GameServer` via `ferric` ABI v4, eliminating quadratic per-player/per-zombie/per-entity scans, expanding connection slots from `255` to `1,024+`, caching same-tick chunk serializations, pacing logins adaptively, waking `players.db` saves immediately, and scaling horizontally across $N$ 2D region servers behind a single UDP port (`play-cluster.sh`).
2. **Ground-Up 60 Hz Rust Simulation Engine (`knox-world`, `knox-horde`, `knox-box3d`, `knox-sim`, `knox-net`, `knox-save`)**: Pure-MIT, zero-dependency, `#![forbid(unsafe_code)]`, deterministic multi-threaded engine sustaining **2,000 concurrent players**, **105,000 active near-player zombies**, and **4,000,000 map-wide horde zombies** inside a **60 Hz (`16.67 ms`)** tick budget (**7.94 ms median**, 2.10× headroom, 0 heap allocations per tick, 201 MB RSS).

---

## 1. Bottlenecks Eliminated from Vanilla PZ 42.22.2

| Subsystem | Vanilla PZ 42.22.2 (`projectzomboid.jar` + `libPZPopMan`) | Knox Server |
|---|---|---|
| **Connection Cap** | Hard-coded `255` slots / `MaxPlayers=254` (`GameServer`, `UdpEngine`, `ServerOptions`, `vehicleNetworkSound`) | Patched to `1,024`–`8,191` slots per node (`knox-ferric`) + horizontal $N$-region scaling (`knox-frontdoor`) |
| **Quadratic Scans** | $O(P \times E)$ LOS, $O(Z \times V)$ vehicle checks, $O(A \times E)$ animal LOS, $O(P \times Z)$ zombie packer & auth, $O(E)$ entity removals, $O(P)$ `NetworkZombieList` / `ServerLOS` lookups | Spatial grids (`LosGrid`, `NearVehicle`, `VehFilter`, `AnimalFilter`, `PackerFilter`, `AuthRedirect`) + $O(1)$ indices (`EntityIndex`, `ListIndex`, `NetZombieIndex`, `LosIndex`, `SoundRelevance`) |
| **Chunk Downloads** | `PlayerDownloadServer` re-serializes the same `IsoChunk` per requesting connection in the same tick | Same-tick `ChunkCache` (Wall 0n) caches serialized bytes + CRC32 per `(IsoChunk, identity)` and clears on `ServerMap.preupdate`/`postupdate` |
| **Zombie Network Packing & Ingest** | Single-threaded `NetworkZombiePacker.postupdate()` re-serializes identical `ZombiePacket`s per observer (`O(P * Z)`), scans `LinkedList.contains` in `O(N^2)`, boxes `Short` per zombie, and allocates `new ShortFlags(short)` + client-only `extraUpdate` on every incoming `applyZombie` | **Wall 0p `ParallelPacker`**: zero-alloc same-tick `ZombiePacket` Wire Arena (encode once via stock `ZombiePacket.write`, bulk `memcpy` per observer), pure-Java 2D spatial grid with `Long.numberOfTrailingZeros` bitset scan, `O(1)` request dedup, pre-boxed `Short[65536]`, and multi-core work-stealing fan-out (**12.3× faster, 21.76 GiB/s** in real-JAR bench; **`-37.1 ms` p99 & `-88%` late ticks** live at 500 players). **Wall 0q `FastZombieIngest`**: zero-alloc bitmask decode + identity `WalkType` speed cache (**6.25M** allocs & `extraUpdate` chains eliminated per 500p run) |
| **Login Spikes & Saves** | Unbounded login burst stalls + `SPVThread` `500 ms` sleep before flushing `players.db` + `600 ms` `SaveAll` pauses | Adaptive `Admission` queue (`16..32` slots) + `SaveWake` / `PlayerDBCommit` (`35 ms` worst vs `515 ms` stock) + `ZeroStallSaver` (`1.28 ms` tick-thread max in Rust core) |
| **Server Tick Loop** | `GameServer.FPS = 10` (`100 ms` single-threaded tick) | **60 Hz** (`16.67 ms` budget) multi-threaded data-parallel Rust core (`7.94 ms` median at 2k players / 105k active / 4M horde) + optional 20 Hz `TickGate` on stock JVM |
| **Active Entity IDs** | `IsoObjectID<IsoZombie>` uses signed `i16` (**hard cap 32,767**) + silent collisions | Collision-free `IdGuard` on stock JVM; **32-bit `u32` IDs** in Rust core |
| **Tick Allocations** | Continuous JVM heap & `BitHeader` GC churn | Thread-local `HeaderPool` on JVM; **0 heap allocations/tick** across main + worker threads in Rust core (verified via `GlobalAlloc`) |
| **Wire Replication** | Uncompressed per-entity packets, $O(P \times Z)$ scans | **6 B delta / 15 B full** sub-tile records (`1/64` tile), delta-zero suppression (`0 B`), **24 B** `PKT_VEHICLE_SNAPSHOT`, strictly `<= 1,200 B` MTU |

---

## 2. Two-Tier Population & Conservation Law (`knox-sim` + `knox-horde`)

Every zombie in Kentucky exists in exactly one of two tiers, tracked continuously by `PopulationLedger`:

1. **Map-Wide Strategic Hordes (`knox-horde`, 4,000,000+ zombies):**
   - Simulates up to `340,000` SoA horde groups over the real baked Kentucky terrain grid (`78x63` cells, `10x10` tile patches), POIs, roads, bridges, water/forest classes, acoustic dB attraction (`1 / (1 + d^2 / 100)`), sightlines, merge, and dispersal.
   - Supports **4,096 concurrent players** (`MAX_PLAYERS = 4,096`, `MAX_ORDERS = 8,192`) with $O(1)$ spatial player bucket linked lists so handover and spawn-zone checks never scan all players linearly.
   - Dead players are cleanly removed from the horde tier so they never thrash promote/demote cycles.
2. **Tactical Near-Player Active Zombies (`knox-sim`, 100,000+ zombies at 60 Hz):**
   - When a horde enters `promote_radius` (`85` tiles) of any alive player (subject to per-player active density caps), `hand_over` atomically transfers `k` zombies into `ActiveSoA`.
   - Active zombies execute 60 Hz wall-sliding movement against multi-storey `ChunkStore` edges (`8x8` tiles, `128`-byte cache-aligned `ChunkLevel`), per-player flow-field routing around walls and through doors, corner-grazing-safe DDA line-of-sight, acoustic pursuit, separation steering, door/window bashing, and combat/knockdowns.
   - When an active zombie falls beyond `demote_radius` (`112` tiles, hysteresis band) from all alive players, it folds cleanly back into `knox-horde`.

### Exact Conservation Identity
Checked by `KnoxSim::audit()` (paired with negative controls):
$$\text{active\_alive} + \text{horde\_alive} + \text{in\_transit} + \text{killed\_total} = \text{seeded\_total} + \text{replenished\_total} + \text{spawned\_direct}$$

---

## 3. Multi-Region Cluster Gateway (`knox-frontdoor`)

`knox-frontdoor --terminate` terminates RakNet connections from real PZ 42.22.2 clients behind a single public UDP port and multiplexes them across $N$ backend `GameServer` nodes:
- **1D & 2D Region Routing (`regions.rs`)**: Supports vertical splits (`--border X`), arbitrary rectangular layouts (`--region idx:x0,y0,x1,y1`), and 2D grids (`--region-grid "X1,X2;Y1,Y2"`).
- **Seamless Border Handoffs**: Prepares target backend early (`--border-prepare`), copies `players.db` row atomically via `cross-handoff.py`, preserves consistent connection slot via `DoorSlot`, applies hysteresis & dwell (`--border-hyst`, `--border-dwell-ms`), and defers crossings while a player is seated in a vehicle (`VehicleEnter=81` / `VehicleExit=82`).
- **Returning-Player Persistence**: Atomically persists `username -> last_backend` (`--state-file`) via temp+rename so reconnecting players route directly to their last region before `LOGIN` reaches the default backend.
- **Abuse Protection & Live Control**: Sliding-window per-source-IP handshake rate limiter (`--max-handshakes-per-ip`) and owner-only Unix domain control socket (`stats`, `players`, `where <user>`, `set-backend <user> <idx>`, `switch`, `drain`, `stop`).

---

## 4. `KX` v1 UDP Wire Protocol (`knox-net`)

All datagrams fit strictly within `1,200` bytes (MTU-safe without IP fragmentation) with a 4-byte header + trailing IEEE CRC32:

| Offset | Type | Field | Description |
|---|---|---|---|
| `0..2` | `[u8; 2]` | `magic` | `b"KX"` |
| `2` | `u8` | `version` | `1` |
| `3` | `u8` | `pkt_type` | `0x01` Hello, `0x02` Welcome, `0x03` Input, `0x04` Snapshot, `0x05` ChunkReq, `0x06` ChunkData, `0x07` Ping, `0x08` Pong, `0x09` Disconnect, `0x0B` VehicleSnapshot |
| `4..4+N` | `[u8; N]` | `body` | Type-specific payload |
| `4+N..8+N` | `u32 LE` | `crc32` | IEEE CRC32 over bytes `0..4+N` |

### Compact Encodings
- **Full Entity Record (`12 B`):** `tag: u8` + `id: u32` + `rel_qx: i16` (`1/64` tile) + `rel_qy: i16` + `z: i8` + `meta: u8` + `hp_pct: u8`.
- **Delta Entity Record (`7 B`):** `tag: u8` + `id: u32` + `dqx: i8` + `dqy: i8`. Stationary ACKed entities are **suppressed (`0 B`)**.
- **Vehicle Snapshot Record (`24 B`):** `id: u32` + `qx: i32` + `qy: i32` + `qz: i16` + `yaw/pitch/roll: [i16; 3]` + `speed_cmps: i16` + `steer: i8` + `flags: u8` (up to 49 vehicles per 1,200 B datagram).

---

## 5. `ferric` In-JVM Patches & Headless Takeover (`knox-ferric`)

`libknox_ferric.dylib` implements `ferric` ABI v4 and attaches to PZ 42.22.2's `zombie.network.GameServer` via `-agentpath:libferric.dylib`:
- **Live Server Mode (`play-server.sh` / `play-cluster.sh`)**: Applies all 17+ bytecode call-site redirects and constant patches (`Admission`, `ChunkCache`, `DoorSlot`, `EntityIndex`, `FastSave`, `FastZombieIngest`, `HeaderPool`, `ListIndex`, `LosIndex`, `NearVehicle`, `NetZombieIndex`, `ParallelPacker`, `SaveWake`, `SoundRelevance`, `AuthRedirect`, `IdGuard`, `LosGrid`, `VehFilter`, `AnimalFilter`, `PackerFilter`, `ConnCap`, `PlayerDBCommit`), with every Java redirect class verified against the real signed `projectzomboid.jar` in `./check.sh`.
- **Headless Engine Takeover Mode (`KNOX_FERRIC_TAKEOVER=1`)**: Hooks `ServerMap.preupdate`/`postupdate` and short-circuits vanilla `libPZPopMan` so `KnoxSim` steps 250k+ zombies in lockstep with `GameServer` (`44.4 us` median, `0` alloc delta).
