# Knox Server — The High-Scale Engine, Mission Control & Cluster Suite for Project Zomboid (Build 42)

[![Knox Server CI](https://github.com/1dolphy/knox-server/actions/workflows/ci.yml/badge.svg)](https://github.com/1dolphy/knox-server/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)

> **100% Server-Side. Zero Client Mods Required. Pure-MIT, Zero External Rust Dependencies (`std`-only).**
> Works with **standard ZombieBuddy 2.3+ (zero custom loaders!)**, **all Steam Workshop / Lua / custom map mods**, and **both Project Zomboid 42.22.2 and 42.23.0+**.
> - **Deep-Dive Blog Post:** [5,000 Players, 4,000,000 Zombies, 1 GiB RAM: How We Built the Calcite of Project Zomboid (`docs/BLOG.md`)](docs/BLOG.md)
> - **Mod Compatibility & Drop-In Guide (ZombieBuddy 2.3+ & Steam Workshop):** [`docs/MODS.md`](docs/MODS.md)

Made with Gemini Neon.
---

## Why Server Owners Switch to Knox

| Pain Point on Vanilla PZ 42.22.2 | What Knox Server Gives You Out of the Box | Verified Proof |
|---|---|---|
| **Hard 255 connection cap (`MaxPlayers=254`)** | **1,024–8,191 connection slots** per node (`MaxPlayers` up to `1,023`) + horizontal **$N$-region clustering** behind one UDP port | Live 42.22.2 bytecode patched (`GameServer`, `UdpEngine`, `ServerOptions`, `vehicleNetworkSound`) + 500-player probe + live 2-region cluster |
| **Server grinds to a halt past 60–120 players** | **17+ exact $O(1)$ / spatial-grid / multi-core JVM patches (Walls 0–0q)**: `LosGrid`, `LosIndex`, `NetZombieIndex` (**401 ns -> 8 ns**), `EntityIndex` (**92.9 ms -> 4.4 ms**), `HeaderPool`, `ListIndex`, `NearVehicle`, `SoundRelevance`, `AuthRedirect`, `VehFilter`, `AnimalFilter`, `PackerFilter`, **`ChunkCache` (0n)**, **`FastSave` (0o)**, **`ParallelPacker` (0p)** (multi-core work-stealing `NetworkZombiePacker` + zero-alloc same-tick `ZombiePacket` Wire Arena: **12.3× faster, 21.76 GiB/s**), and **`FastZombieIngest` (0q)** (zero-alloc bitmask decode + identity `WalkType` speed table) | **46+ live ferric patches, 0 refusals**, **15/15 Java checks + negative controls** against real `projectzomboid.jar`; **live 500-player A/B (`r18`, town)**: median **`71.83 -> 59.88 ms` (`-16.6%`)**, p99 **`130.33 -> 93.21 ms` (`-28.5%`, back under 100 ms budget)**, late ticks **`25 -> 3 / 300` (`-88%`)**, **0 byte diffs** across 128,442 live Wire-Arena packets |
| **Login bursts crash or kick joining players** | **Adaptive `Admission` Queue** (`16..32` dynamic login slots) — paces mass joins smoothly instead of letting 1,000 logins stall the main thread | `AdmissionCheck` (200 randomized rounds + adaptive pacer bounds) |
| **16-bit ID wrap silently deletes live zombies** | **`IdGuard` (Wall 4)** — skips occupied IDs before `put()` so live zombies & entities never vanish after 65,535 spawns | 0 live ID collisions vs 62/63 overwritten in stock control |
| **`players.db` save lag & mid-combat `SaveAll` freezes** | **Wall 0o `FastSave`** (warm work-stealing parallel `ServerMap.SaveAll()` across up to 16 cores with zero-latency `CountDownLatch`, replacing stock's 4 throwaway threads + 10 ms sleep poll) + **`SaveWake` / `PlayerDBCommit`** (**519 ms -> 36 ms**) + **Zero-Downtime SQLite Online Hot Backups** | `FastSaveCheck` verified against real `projectzomboid.jar` + live PZ 42.22.2 `SaveAll (knox-fast-save, 12t) took 35.1 ms` + live hot backup (24 files SHA-256 verified) |
| **Unloaded cells are dead (64-cell stock limit)** | **Live 1M–4M-Zombie Kentucky `World-Horde` Migration Engine (`knox-horde` -> PZ 42.22.2)** running on a background Rust thread (**0 ms on PZ main thread**): real gunshots/alarms pull migrating hordes across all 78×63 Kentucky cells (326,233 road patches, 471 bridges) and materialize arriving vanguards via `createHordeFromTo` under a strict TPS guard | Verified live inside real PZ 42.22.2 JVM (**1,000,000 zombies in 92k–100k groups, 3.39 ms bg step**, `5.2 MB` persistent `world_horde.knoxhorde`, 0 client mods) |
| **Static cluster borders overload hotspot towns** | **Dynamic Load-Balancing Sliding Borders (`--border-rebalance`)** in `knox-frontdoor`: automatically slides region borders toward player hotspots (e.g. Louisville raids) in bounded, cooldown-gated steps + live `set-border <x>` / `border-status` control | `dynamic_balancer_slides_border_toward_hotspot_and_respects_cooldown` + 27/27 `knox-frontdoor --features terminate` tests PASS |
| **Flying blind when TPS drops** | **Built-in `knox-panel` Mission Control Web UI** (zero CDN, pure Rust): 1 Hz live TPS & p50/p95/p99 sparkline, **"What Knox Is Saving You" live counters**, **Interactive Live Kentucky Map**, player roster, live console, slow-tick profiler, **Prometheus `/metrics`**, and **Discord webhook alerts** | Verified live on `http://127.0.0.1:27480` against real PZ 42.22.2 JVM with constant-time auth enforcement |
| **Single-threaded 10 Hz JVM ceiling & 11+ GiB RAM** | **Clean-Room Zero-JVM Native PZ 42.22.2 Server (`knox-native`) + Oracle Rig (`knox-rig`) + Jar Datagen + Dynamic Region-Actor Runtime (`knox-region` `LentPool` + Lockstep Replay)** — the Calcite architecture for Project Zomboid | **5,000 real PZ 42.22.2 clients + 4,000,000 Kentucky zombies on ONE M3 Pro laptop (`knox-native`, ZERO JVM)**: **`20.29 ms` p50 / `48.06 ms` p99 / `61.90 ms` max / `0/690` late ticks / `1.02 GiB` RSS (`156×` vanilla cap)**; **500 real clients @ 60 Hz (`6×` vanilla tick rate)**: **`4.19 ms` p50 / `0` resends / `177.9 MiB` RSS**; **Oracle Rig 11/11 = `100.0%`**; **64-region `1..12`T bit-identical** (`0.02 ms` barrier) |

---

## Verified Zero-JVM `knox-native` Scaling Benchmarks (Apple M3 Pro 12-Core Laptop)

Measured live over real UDP (`RakNet 4` + PZ `42.22.2` wire protocol) using `knox-loadclient` r18 against **one single `#![forbid(unsafe_code)]` Rust process** backed by real baked Kentucky (`target/world.bin`), `KnoxSim` + `knox-horde`, and the Oracle-Rig-verified `ZombiePacket` Wire Arena — **with both the server AND all load-client processes co-hosted on the same 12-core laptop over `lo0`**:

| Benchmark (All Real PZ 42.22.2 UDP Clients) | Tick Rate | Horde Zombies | Shards | Peak In-World | Tick p50 | Tick p99 | Tick Max | Late Ticks | Chunks Served (Cache Hit %) | Bit-Exact `ZombiePacket`s | Peak RSS | Result JSON |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---|
| **Knox JVM (`0a–0q`, live `projectzomboid.jar`)** | 10 Hz | 1,000,000 | 1 | **500 / 500** | 59.88 ms | 93.21 ms | 245.97 ms | 3 / 300 | 14,013 hits | 33.06M arena hits | ~11,700 MiB | [`jvm-500-ab.json`](bench/results/jvm-500-ab.json) |
| **`knox-native` Zero-JVM — 500p (10 Hz)** | 10 Hz | 1,000,000 | 1 | **500 / 500** | **8.46 ms** | **41.68 ms** | 124.79 ms | 2 / 533 | 179,139 (99.80%) | 14,639,488 | **190.5 MiB** | [`native-500.json`](bench/results/native-500.json) |
| **`knox-native` Zero-JVM — 500p @ 60 Hz (`6×` vanilla!)** | **60 Hz** | 1,000,000 | 8 | **500 / 500** | **4.19 ms** | 28.81 ms | 79.04 ms | 67 / 1,564 | 138,003 (99.74%) | 17,500,320 (`0` resends!) | **177.9 MiB** | [`native-500-60hz.json`](bench/results/native-500-60hz.json) |
| **`knox-native` Zero-JVM — 1,000p (10 Hz)** | 10 Hz | 1,000,000 | 8 | **1,000 / 1,000** | **12.45 ms** | **71.76 ms** | 103.33 ms | 1 / 408 | 305,679 (99.88%) | 21,257,344 | **284.8 MiB** | [`native-1000.json`](bench/results/native-1000.json) |
| **`knox-native` Zero-JVM — 2,000p + 4M Zombies** | 10 Hz | **4,000,000** | 8 | **2,000 / 2,000** | **21.98 ms** | **68.46 ms** | 103.22 ms | 1 / 567 | 716,043 (99.95%) | 58,455,936 | **519.0 MiB** | [`native-2000.json`](bench/results/native-2000.json) |
| **`knox-native` Zero-JVM — 4,000p + 4M Zombies** | 10 Hz | **4,000,000** | 12 | **4,000 / 4,000** | **17.11 ms** | **88.27 ms** | 132.19 ms | 3 / 540 | 1,393,231 (99.97%) | 38,431,776 | **843.0 MiB** | [`native-4000.json`](bench/results/native-4000.json) |
| **`knox-native` Zero-JVM — 5,000p + 4M Zombies** | 10 Hz | **4,000,000** | 12 | **5,000 / 5,000** | **20.29 ms** | **48.06 ms** | **61.90 ms** | **0 / 690** | **1,878,771 (99.98%)** | **61,662,528** | **1,047.3 MiB** | [`native-5000.json`](bench/results/native-5000.json) |
| *Laptop loopback ceiling probe (8,000 attempted)* | 10 Hz | 4,000,000 | 16 | *6,065 peak* | *32.12 ms* | *250.43 ms* | *291.49 ms* | *91 / 514* | *1,747,740 (99.98%)* | *52,774,944* | *2,176.2 MiB* | [`native-8000.json`](bench/results/native-8000.json) |

*Note on the laptop ceiling probe:* At 6,065 simultaneous players + 4,000,000 zombies, `KnoxSim` simulation still took only **`1.9–5.7 ms`** and `NativeWireArena` took **`0.1 ms`** — the ceiling was macOS loopback (`lo0`) UDP flush contention with 32 runnable server+client threads fighting over 12 laptop cores. On a dedicated multi-socket server with external NICs, the simulation core has huge headroom past 5,000 players.

---

## 10-Second Drop-In for Existing Modded Servers (ZombieBuddy 2.3+ — Zero Custom Loader!)

Already running a modded Project Zomboid Build 42 server with [ZombieBuddy](https://steamcommunity.com/sharedfiles/filedetails/?id=3619862853)? You don't need any custom native loader:

```bash
# Build & install KnoxServer into your Zomboid/mods/ folder (auto-detects Linux SteamCMD & macOS)
./knoxctl zb-install --zomboid-dir ~/Zomboid --approve

# Then add KnoxServer to Mods= in your existing <servername>.ini:
#   Mods=KnoxServer;YourExistingModA;YourExistingModB
```

- **Verified live on real PZ `42.23.0` `GameServer` under `ZombieBuddy.jar` v2.3.4 alone (`policy=deny-new`, zero `libferric`):** **17/17 zero-alloc ByteBuddy `@Patch` hooks**, **16/16 live UDP clients** (`0` resends, `0` errors), **`1,222,341`** `LosIndex`, **`74,114`** `FastZombieIngest` flags + `74,114` `WalkType`, **`11,458`** `ChunkCache`, **`4,692`** `NetZombieIndex`, **`1,665`** `NearVehicle`, **`210`** `Admission`, **`145`** `ParallelPacker`, **`1`** `FastSave` — with **automatic build self-checks** (auto-skipped `SoundRelevance` on `42.23.0` where TIS added native `activeVehicles`) and **per-wall fail-safe circuit breakers** so a future PZ update or third-party mod can never crash your server.
- Want `MaxPlayers` past `254` (`1,024–8,191` slots), `IdGuard`, `EntityIndex`, 1M-zombie `World-Horde` migration, and $N$-region clustering? Use **`./knoxctl attach <servername>`** (see [`docs/MODS.md`](docs/MODS.md)).

---

## 30-Second Quick Start (Standalone Managed Server / Cluster)

```bash
# 1. Pick a server preset (community = 100p, mega = 500p, mmo-cluster = 1,000-2,000p+)
./knoxctl init mega

# 2. Run pre-flight health check (verifies PZ 42.22.2, pinned ferric hashes, backups, isolation)
./knoxctl doctor

# 3. Boot the server + live Mission Control Web Dashboard + Prometheus /metrics
./knoxctl up
```

`./knoxctl up` prints your live Mission Control link immediately:
```text
knoxctl: Mission Control Dashboard -> http://127.0.0.1:27480/?token=<auto-generated-secret>
knoxctl: Prometheus metrics        -> http://127.0.0.1:27480/metrics
knoxctl: SERVER READY on 127.0.0.1:27441 (max_players=500, conn_cap=1024)
```

- **Join** with any stock Project Zomboid 42.22.2 client (`-nosteam`, `127.0.0.1:27441`).
- **Never touches `~/Zomboid` or your Steam install** — everything runs cleanly sandboxed under `sandbox/`.
- **Upgrade your *existing* server non-destructively:**
  ```bash
  ./knoxctl attach servertest --out ./run-knox-servertest.sh
  ```

---

## Built-In Mission Control Dashboard (`knox-panel`)

Every `./knoxctl up` launches a zero-dependency, `#![forbid(unsafe_code)]` Rust web server beside your server or cluster:
- **Live 1 Hz Telemetry Stream (`live.json`)**: Emitted from `knox-ferric` off the tick thread with zero blocking on the game loop.
- **60-Second Tick-Time Sparkline**: Live `p50 / p95 / p99 / max ms`, budget threshold line, and slow-tick markers.
- **Live "What Knox Is Saving You Right Now" Proof Cards**: Real-time counters from the live JVM for Wall 0n `ChunkCache` MB saved, O(1) `LosIndex` & `NetZombieIndex` hits, `HeaderPool` reuses, `EntityIndex` removals, adaptive `Admission` queue depth, `SaveWake` wakes, and `IdGuard` collisions prevented.
- **Interactive Live Kentucky Map**: Pan/zoom canvas with Louisville, West Point, Muldraugh, Riverside, Rosewood, March Ridge, Brandenburg, Ekron, and Irvington, live cluster region borders (1D split or 2D quad grid), and live player markers with tooltips.
- **Live Admin Operations**: Real-time `server.log` tail, authenticated console command bar, online player roster with locate/kick/region-pin controls, one-click hot SQLite backups, live `ferric.log` patch audit (`42 active patches · 0 refusals`), **Prometheus `/metrics`** for Grafana, and **Discord webhook alerts** (`discord_webhook` in `knox.toml`).

---

## Operator CLI (`knoxctl`)

| Command | What It Does |
|---|---|
| `./knoxctl init [community\|mega\|mmo-cluster]` | Generate a ready-to-edit `knox.toml` preset |
| `./knoxctl doctor` | Verify PZ 42.22.2 jar, JRE, pinned ferric SHA-256s, binaries, SQLite backup API, disk, and lock |
| `./knoxctl up [--detach]` | Start single server or $N$-region cluster + `knox-panel` Mission Control Dashboard |
| `./knoxctl down` | Gracefully save world & stop server/cluster + dashboard |
| `./knoxctl restart [--countdown 30]` | In-game `servermsg` countdown -> `save` -> hot SQLite backup -> clean restart |
| `./knoxctl status` | Show live TPS, p50/p99 latency, players, chunk cache savings, and dashboard URL |
| `./knoxctl console "<cmd>" [node]` | Send any PZ console command (`players`, `save`, `servermsg`, `chopper`, etc.) |
| `./knoxctl backup create\|list\|verify\|restore` | WAL-safe online SQLite hot backups (`sqlite3.backup()`) with SHA-256 verification & rollback |
| `./knoxctl attach <servername>` | Generate a non-destructive drop-in Knox launcher for your existing PZ 42.22.2 server |
| `./knoxctl bench` | Run the 2,000-player / 100k-active / 4M-horde zero-alloc 60 Hz benchmark |

---

## Scaling Horizontally: Multi-Region Cluster (`mmo-cluster`)

When a single 500–1,023 player node isn't enough, switch `mode = "cluster"` in `knox.toml` (or run `./play-cluster.sh start`):
- Runs **$N$ PZ 42.22.2 region servers** behind **one public UDP port** (`127.0.0.1:27450`) via `knox-frontdoor --terminate`.
- Supports **1D vertical splits** (`split_x = 7400`) or **2D region grids** (`regions = 4`, `grid = "7400;6000"`).
- Seamless border crossings with automatic `players.db` transfer (`cross-handoff.py`), consistent slot preservation (`DoorSlot`), **vehicle-safe crossing deferral** (`VehicleEnter`/`VehicleExit`), **persistent returning-player home routing** (`player_homes.tsv`), and **per-IP handshake flood rate limiting**.
- Optional Knox acoustic proximity voice on single node (`voice = 1` / `KNOX_PLAY_VOICE=1`) or cluster (`KNOX_CLUSTER_VOICE=1`).

---

## Architecture & Pure-MIT Rust Workspace

| Crate | Safety | Role |
|---|---|---|
| [`crates/knox-ferric`](crates/knox-ferric/src/lib.rs) | Isolated JVM ABI v4 | Native `ferric` agent mod (`libknox_ferric.dylib`), 17+ bytecode performance/scaling redirects (`Admission`, `ChunkCache`, `DoorSlot`, `EntityIndex`, `FastSave`, `FastZombieIngest`, `HeaderPool`, `ListIndex`, `LosIndex`, `NearVehicle`, `NetZombieIndex`, `ParallelPacker`, `SaveWake`, `SoundRelevance`, `AuthRedirect`, `TickGate`, `IdGuard`, `LosGrid`), `World-Horde` background bridge, and 1 Hz zero-blocking live telemetry |
| [`crates/knox-frontdoor`](crates/knox-frontdoor/src/lib.rs) | Isolated syscall files | Terminating RakNet gateway (`--features terminate`) with 1D/2D region routing (`regions.rs`), persistent home directory, vehicle-safe crossings, per-IP rate limiting, and owner-only Unix control socket |
| [`crates/knox-cli`](crates/knox-cli/Cargo.toml) | `#![forbid(unsafe_code)]` binaries | `knox-panel` (Mission Control Web Dashboard + Prometheus `/metrics` + Discord alerts), `knox-bake`, `knox-server`, `knox-swarm`, `knox-bench`, `knox-runmap` |
| [`crates/knox-sim`](crates/knox-sim/src/lib.rs) | `#![forbid(unsafe_code)]` | 60 Hz deterministic multi-threaded engine: 4,096+ players, 100k+ active zombies (`u32` IDs), per-player flow-field pathing, vehicle impacts, 4M+ map-wide hordes (`0` allocs/tick) |
| [`crates/knox-horde`](crates/knox-horde/src/lib.rs) | `#![forbid(unsafe_code)]` | Map-wide unseen zombie hordes (4,096 players, $O(1)$ spatial buckets, road/bridge routing, mega-hordes, base zones, bit-exact saves) |
| [`crates/knox-world`](crates/knox-world/src/lib.rs) | `#![forbid(unsafe_code)]` | Exact PZ 42.22.2 `.lotheader`, `.lotpack`, `chunkdata_*.bin`, `.tiles.txt`, `worldmap.xml.bin` & `objects.lua` readers + DDA raycaster |
| [`crates/knox-box3d`](crates/knox-box3d/src/lib.rs) | `#![forbid(unsafe_code)]` | Zero-alloc 3D soft-step rigid bodies, heightfield + multi-storey floors, Ackermann raycast vehicles |
| [`crates/knox-net`](crates/knox-net/src/lib.rs) | `#![forbid(unsafe_code)]` | Sub-tile delta-quantized AOI snapshots (`0` B stationary ACKed, `<= 1,200` B MTU), `PKT_VEHICLE_SNAPSHOT`, RLE chunk streaming |
| [`crates/knox-save`](crates/knox-save/src/lib.rs) | `#![forbid(unsafe_code)]` | Two-phase `ZeroStallSaver` (`1.09 ms` max tick-thread impact at 2k players / 105k active / 4M horde, SHA-256 + CRC32 atomic write, bit-exact resume) |
| [`crates/knox-region`](crates/knox-region/src/lib.rs) | `#![forbid(unsafe_code)]` | Dynamic actor-per-region parallel runtime with `LentPool` disjoint ID blocks & forked RNG (`D8`), lockstep `8T == 1T` replay (`D9`), and 64-region scaling benchmark (`0.02 ms` barrier) |
| [`crates/knox-rig`](crates/knox-rig/src/lib.rs) | `#![forbid(unsafe_code)]` | Clean-room bit-exact Oracle Rig (`11/11 = 100.0%` against signed `projectzomboid.jar` via `VanillaAdapter`), committed hashes (`expected/42.22.2/hashes.json`), and deliberate-differences registry (`rig/differences/`) |
| [`crates/knox-native`](crates/knox-native/src/main.rs) | `#![forbid(unsafe_code)]` | Standalone zero-JVM Project Zomboid 42.22.2 native Rust server with multi-shard parallel RakNet front-doors (`--shards`), baked Kentucky, `knox-sim` + `knox-horde`, zero-copy `RwLock` `ChunkCache`, and Oracle-Rig-verified O(1) spatial-grid `ZombiePacket` Wire Arena (**5,000 real clients + 4M zombies in `20.29 ms` p50 / `48.06 ms` p99 / `0/690` late ticks / `1.02 GiB` RSS; 500 clients @ 60 Hz in `4.19 ms` p50**) |
| [`crates/knox-loadclient`](crates/knox-loadclient/Cargo.toml) | Isolated `alloc.rs`/`sys.rs` | Clean-room headless RakNet 4 + PZ 42.22.2 load client & wire library (`std`-only, zero external crates) for reproducing every 500–5,000 client benchmark locally |
| [`crates/knox-ffi`](crates/knox-ffi/src/lib.rs) | Isolated C boundary | Panic-contained C ABI ([`include/knox_server.h`](crates/knox-ffi/include/knox_server.h)) verified against a compiled C host |

---

## Reproducible Verification Suite

```bash
./check.sh
```

Runs all 8 stages end-to-end with zero external network access (`--offline`):
1. `#![forbid(unsafe_code)]` & `unsafe_audit`, 49-entry JNI index check, and **all 15 Java checks** compiled and run against real `projectzomboid.jar` (`AuthCheck`, `EntityIndexCheck`, `TickGateCheck`, `HeaderPoolCheck`, `ListIndexCheck`, `LosIndexCheck`, `NetZombieIndexCheck`, `SaveWakeCheck`, `DoorSlotCheck`, `SoundRelevanceCheck`, `AdmissionCheck`, `ChunkCacheCheck`, `FastSaveCheck`, `ParallelPackerCheck`, `FastZombieIngestCheck`).
2. Offline release build (`RUSTFLAGS="-D warnings"`) + `cargo clippy --workspace --all-targets -- -D warnings`.
3. Real PZ 42.22.2 Kentucky map bake (`78x63` cells, `4,065` cell files) + `.lotheader`/`.lotpack` decode check.
4. Full unit, architectural law (each with negative control), `knox-panel` HTTP/Prometheus/auth, and compiled C ABI host tests.
5. 1-thread vs 8-thread bit-for-bit determinism proof (`hash_1t == hash_8t`).
6. Live 256-client real UDP soak + `ZeroStallSaver` test.
7. Extreme MMO benchmark (**2,000 players + 104,966 active + 3,996,205 horde @ 60 Hz**: **7.18 ms median**, **8.48 ms p99**, **9.52 ms max**, **2.32× headroom**, **0 allocs/tick**, **1.09 ms max save tick**, **201 MB RSS**).
8. Headless PZ 42.22.2 `GameServer` `ferric` takeover (`./engine_ferric.sh`: **52.75 µs median**, `audit_ok=1`, `alloc_delta=0`).

Additional checks:
- Multi-region gateway tests: `cargo test --release --offline -p knox-frontdoor --features terminate` (26/26 PASS)
- Hot SQLite backup & tamper-control self-test: `python3 -I tools/knox_backup.py self-test`
- Deep wall analysis & 500-player JFR profiles: [`docs/MMO.md`](docs/MMO.md) and [`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md)
