# 5,000 Players, 4,000,000 Zombies, 1 GiB RAM: How We Built the Calcite of Project Zomboid

*One Apple M3 Pro laptop. Zero JVM. Zero client mods. Pure-MIT, `#![forbid(unsafe_code)]` Rust speaking the real Project Zomboid 42.22.2 RakNet 4 wire protocol.*

---

## The Headline Numbers

Vanilla Project Zomboid Build **42.22.2** ships with a hard `MaxPlayers = 254` connection ceiling, defaults to 32-player servers, runs on a single-threaded 10 Hz JVM tick loop, and routinely struggles past 60–120 concurrent players in a shared town.

We built **Knox Server** — a clean-room, open-source (MIT) Rust server architecture and live JVM bytecode accelerator for Project Zomboid 42.22.2. Everything below was measured live over real UDP (`RakNet 4` + PZ `42.22.2` wire protocol) using a headless load client (`knox-loadclient` r18) against **one single Apple M3 Pro 12-core laptop (36 GiB RAM)**, with **both the server and all load-client processes competing for the same 12 cores and macOS loopback (`lo0`)**:

| Server & Workload (Real PZ 42.22.2 UDP Clients) | Tick Rate | Horde Zombies | Shards | Peak In-World | Tick p50 | Tick p99 | Tick Max | Late Ticks | Chunks Served (Hit %) | Bit-Exact `ZombiePacket`s | Peak RSS |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| **Knox JVM (`0a–0q`, patched `projectzomboid.jar`)** | 10 Hz | 1,000,000 | 1 | **500 / 500** | 59.88 ms | 93.21 ms | 245.97 ms | 3 / 300 | 14,013 hits | 33.06M arena hits | ~11,700 MiB |
| **`knox-native` Zero-JVM — 500p (10 Hz)** | 10 Hz | 1,000,000 | 1 | **500 / 500** | **8.46 ms** | **41.68 ms** | 124.79 ms | 2 / 533 | 179,139 (99.80%) | 14,639,488 | **190.5 MiB** |
| **`knox-native` Zero-JVM — 500p @ 60 Hz (`6×` vanilla!)** | **60 Hz** | 1,000,000 | 8 | **500 / 500** | **4.19 ms** | 28.81 ms | 79.04 ms | 67 / 1,564 | 138,003 (99.74%) | 17,500,320 (`0` resends) | **177.9 MiB** |
| **`knox-native` Zero-JVM — 1,000p (10 Hz)** | 10 Hz | 1,000,000 | 8 | **1,000 / 1,000** | **12.45 ms** | **71.76 ms** | 103.33 ms | 1 / 408 | 305,679 (99.88%) | 21,257,344 | **284.8 MiB** |
| **`knox-native` Zero-JVM — 2,000p + 4M Zombies** | 10 Hz | **4,000,000** | 8 | **2,000 / 2,000** | **21.98 ms** | **68.46 ms** | 103.22 ms | 1 / 567 | 716,043 (99.95%) | 58,455,936 | **519.0 MiB** |
| **`knox-native` Zero-JVM — 4,000p + 4M Zombies** | 10 Hz | **4,000,000** | 12 | **4,000 / 4,000** | **17.11 ms** | **88.27 ms** | 132.19 ms | 3 / 540 | 1,393,231 (99.97%) | 38,431,776 | **843.0 MiB** |
| **`knox-native` Zero-JVM — 5,000p + 4M Zombies** | 10 Hz | **4,000,000** | 12 | **5,000 / 5,000** | **20.29 ms** | **48.06 ms** | **61.90 ms** | **0 / 690** | **1,878,771 (99.98%)** | **61,662,528** | **1,047.3 MiB** |
| *Laptop loopback ceiling probe (8,000 attempted)* | 10 Hz | 4,000,000 | 16 | *6,065 peak* | *32.12 ms* | *250.43 ms* | *291.49 ms* | *91 / 514* | *1,747,740 (99.98%)* | *52,774,944* | *2,176.2 MiB* |

At **5,000 simultaneous real Project Zomboid 42.22.2 clients** and **4,000,000 zombies** — **156× vanilla's 32-player cap** — the zero-JVM Rust server ran for 690 consecutive ticks with **0 late ticks (`tick_max = 61.90 ms`)**, **0 disconnects (`5,000/5,000` clean completions)**, **0 protocol errors**, and **1.02 GiB RSS (`0.21 MiB`/player)**. At **60 Hz** (`6×` vanilla PZ's 10 Hz tick rate), **500 real clients** ran at **`4.19 ms` median tick** with **`0` RakNet resends across 1,016,721 datagrams** and **`177.9 MiB` RAM**.

This post explains **why vanilla Project Zomboid falls over**, **how [Calcite](https://github.com/ellipog/calcite) shaped our entire engineering methodology**, **how Knox works on both the live JVM and zero-JVM tracks**, and **the real systems bugs we hit scaling from 500 to 5,000 players**.

---

## 1. Autopsy of Project Zomboid's Server Architecture

Project Zomboid is an extraordinary game built over more than a decade on top of a single-player isometric Java engine that later grew multiplayer. When you profile a real `projectzomboid.jar` 42.22.2 dedicated server under 100–500 players in a shared town (Muldraugh), the bottlenecks are not mysterious — they are classic algorithmic and memory-layout walls:

### 1.1 Hard 255-Slot Ceiling & 16-Bit ID Wrap Deletion
- Connection slot arrays and server options hard-cap `MaxPlayers` at `254` (`255` slots).
- Entity/zombie network IDs are 16-bit (`short`). Under sustained high-population combat, the allocator wraps around 65,535 and calls `put()` **without checking if the target slot is still occupied by a live zombie** — silently overwriting and vanishing live entities mid-fight. (Our `IdGuard` test reproduces 62/63 overwritten live IDs in stock vs. `0` guarded.)

### 1.2 Per-Tick $O(N)$ Linear Scans Inside $O(P)$ Loops
Inside a single 100 ms tick, multiple hot subsystems perform linear scans over per-connection lists, `ArrayList`s, or custom `zombie.entity.util.Array` containers:
- **`NetworkZombieManager` / `NetZombieIndex`:** Linearly scanning per-connection zombie lists at 500 connections costs **~401–448 ns per lookup**. Replacing it with an $O(1)$ remembered-slot index with staleness validation drops it to **8 ns** (**50× faster**, 0 semantic diffs across 400,000 fuzz queries).
- **`ServerLOS$PlayerData` (`LosIndex`) & `IsoCell` object lists (`EntityIndex`):** Removing 12,500 of 50,000 entities takes **75.8–107.0 ms** in stock `Array.removeValue` vs. **8.1–10.6 ms** indexed (**10× faster**).
- **`UdpEngine` connection scans & `SoundRelevance`:** Broadcasting events without spatial relevance checks scales quadratically with player count.

### 1.3 The $O(P \times Z)$ `NetworkZombiePacker` Serialization Storm
This is the single nastiest scaling cliff in multiplayer Project Zomboid.

Suppose 500 players are in Muldraugh surrounded by the same 400 zombies. On every tick, `NetworkZombiePacker.send(UdpConnection)` iterates over **each** connection on the **single main thread**, writes each visible `IsoZombie` into a `ZombiePacket`, and serializes every field (`id`, `update` bitmask, `x/y/z`, `outfitID`, `health`, `walkType`, `booleanVariables`, `dirAngle`, `realX/Y/Z`, `realState`, `skinTextureIndex`, etc.) into a `ByteBufferWriter` **from scratch — 500 separate times for the exact same zombie in the exact same tick!**

In our real-JAR benchmark (`500 connections × 400 real ZombiePackets` = `8,620,123` bytes/tick):
- Stock single-threaded serialization: **4.56–6.67 ms/tick** just packing zombies on 1 core (and far worse once mixed with JVM object graphs, cache misses, and GC pressure under 500 live clients).
- Same-tick **Wire Arena** (encode each unique zombie **once** per tick into a contiguous byte arena, then `System.arraycopy` slices per connection): **1.48–2.54 ms** on 1 thread (**3.1×**).
- Same-tick **Wire Arena + Parallel 12-Thread Work-Stealing** (`ParallelPacker`, Wall 0p): **0.37–1.14 ms** (**up to 12.3× faster, 21.76 GiB/s**), with **0 byte diffs** verified live across **128,442 packets**!

### 1.4 Per-Zombie Heap Allocations & Linear Enum Scans on Ingest
On the receive side (`NetworkZombieSimulator`), incoming zombie updates repeatedly allocate short-lived `ShortFlags` wrappers and scan `WalkType.values()` linearly per zombie packet. Replacing this with zero-allocation bitmask decoding and an identity lookup table (`FastZombieIngest`, Wall 0q) eliminated **6.25 million heap allocations** in a single 500-player run with **0 diffs across 635,508 live verified ingests**.

### 1.5 Blocking Saves, Sleep-Polled Threads & Redundant Chunk Serialization
- **`ServerMap.SaveAll()`** spawns 4 throwaway threads and **polls them with `Thread.sleep(10)`** on the main thread, turning routine world saves into multi-hundred-millisecond freezes. Replacing it with a warm 16-core work-stealing pool + zero-latency `CountDownLatch` (`FastSave`, Wall 0o) plus `SaveWake` (`PlayerDBCommit`: **519 ms → 36 ms**) and online `sqlite3.backup()` hot backups eliminates save hitches.
- **`RequestZipList` / `ChunkCache` (Wall 0n):** When 50 players walk into the same street, stock PZ re-serializes the exact same chunk repeatedly. Caching serialized chunks per tick/version saved **14,013 redundant serializations (`43.74 MB`)** in our 500-player JVM run alone.

### 1.6 The 64-Cell "Dead World" & 11.7 GiB JVM Footprint
Stock PZ freezes every cell outside a tight active radius around players (64-cell limit), meaning gunshots and helicopter events never pull hordes across Knox County. Meanwhile, holding 500 players in a Java heap requires **~11.7 GiB RSS** (`-Xmx16384m`) with ZGC constantly chasing object churn.

---

## 2. Calcite's Influence: Turning Game Server Engineering into a Science

While pushing our live JVM patches past 500 players, we studied [**Calcite**](https://github.com/ellipog/calcite) — a clean-room, oracle-verified, region-parallel Minecraft server architecture in Rust. Calcite's design philosophy hit like lightning because it solved the exact trap that kills almost every custom game server rewrite: **drift, guesswork, and unverified "mostly compatible" reimplementations**.

We adopted four core Calcite pillars wholesale and built them directly into Knox Server for Project Zomboid 42.22.2:

### Pillar 1: Jar-Driven Clean-Room Data Generation (`oracle/datagen/PzDatagen.java`)
Zero Indie Stone code or proprietary assets live in the Knox repository. Instead, `./tools/datagen.sh` reflects directly against a user's local signed `projectzomboid.jar` and deterministically emits five canonical JSON tables under `generated/42.22.2/` with a committed `SHA256SUMS` manifest:
- **303** packet types (`packet_types.json`)
- **114** `IsoFlagType` definitions (`iso_flags.json`)
- **13** `WalkType`s, **41** `ZombieState`s, **14** `ZombiePacket` bitflags (`network_variables.json`)
- **18** `BodyPartType`s (`character_enums.json`)
- Protocol/world constants (`constants.json`)

Every run is verified byte-identical via `SHA256SUMS` in `./check.sh`.

### Pillar 2: The Bit-Exact Oracle Rig (`crates/knox-rig` + `oracle/vanilla-adapter`)
Following Calcite's rule — *"bit-exact, not approximate; hash floats by IEEE-754 bit patterns (`to_bits()`)"* — we built a clean-room Oracle Rig (`knox-rig`) that executes deterministic probes against the real signed `projectzomboid.jar` (`VanillaAdapter.java`), commits canonical SHA-256 digests (`expected/42.22.2/hashes.json`), and scores our pure-Rust implementation (`knox-rig score --strict`).

**On literally our very first run, the Oracle Rig caught a real 1-bit IEEE-754 bug:**
- In Java, `PZMath.frac(-0.0f)` calls `val - (float) fastfloor(val)`. Because `fastfloor(-0.0f)` returns `(int) 0`, `(float) 0` is `+0.0f`, and in IEEE-754 `-0.0f - (+0.0f)` preserves **`-0.0f` (`0x80000000`)**.
- In Rust, `(-0.0f32).floor()` returns `-0.0f`, and `-0.0f - (-0.0f)` produces **`+0.0f` (`0x00000000`)** — a 1-bit divergence!

Without bit-exact IEEE-754 hashing against the real JAR, that divergence would have silently accumulated in movement/physics parity. Fixing `frac_f32` brought `knox-rig score --strict` to **11/11 cases across 7 probes = `100.0%` bit-exact** (including `ZombiePacket` wire encodings for masks `0x00`, `0x4F`, `0xFF`), with a built-in negative control (`knox-rig self-test`) that plants a 1-bit flip and verifies the rig catches it. Any intentional bugfix (like `IdGuard`) is explicitly documented in `rig/differences/D001-id-guard.md`.

### Pillar 3: Dynamic Actor-Per-Region Parallelism with Lent State (`knox-region`)
Inspired directly by Calcite's `D2273` (*Lent State*) and `D21/D283` (*Lockstep Replay*), we extended `knox-region` with:
- **`LentPool` / `RegionShare`**: Each region receives disjoint entity ID blocks (`>= 256` or `2×` previous grant + stride fallback) and a forked deterministic `mix_stafford13` RNG stream, allowing independent parallel ticks with **exact solo-region serial equivalence**.
- **`LockstepTrace`**: Captures cross-region message envelopes and verifies that an **8-thread parallel run replays on 1 thread to the exact same bit-identical per-tick state digest**.
- **64-Region Scaling Benchmark (`bench/results/regions.json`):** Sweeping 1 to 12 threads across 64 regions and 9,689 entities produces the **exact same `final_hash = 0x69803bce931c4de5` on every single tick**, with a barrier overhead of **`0.018–0.024 ms`** (`13.285 ms` on 1T → `4.000 ms` on 8T).

### Pillar 4: Zero-JVM Native PZ 42.22.2 Server (`crates/knox-native`)
Instead of waiting years for 100% gameplay feature parity before proving the architecture, we built a real, live, UDP-speaking, zero-JVM Project Zomboid 42.22.2 native server (`knox-native`) powered directly by our Oracle-Rig-verified `knox_rig::pz::ZombiePacket` encoder, real baked Kentucky (`target/world.bin`), and our multi-threaded `KnoxSim` + `knox-horde` simulation engine.

---

## 3. How Knox Server Works Under the Hood

Knox ships **two complementary tracks** in one pure-MIT workspace:

### Track 1: Drop-In Live JVM Accelerator (`knox-ferric` + `knox-frontdoor` + `knox-panel`)
For server owners who want **100% of vanilla Project Zomboid 42.22.2 gameplay, Lua mods, and stock Steam clients *today***:
- **`knox-ferric`** attaches via `-agentpath:libferric.dylib` and applies **17+ verified bytecode/JNI patches (Walls 0a–0q)** with **0 refusals**: `LosGrid`, `LosIndex`, `NetZombieIndex`, `EntityIndex`, `HeaderPool`, `ListIndex`, `NearVehicle`, `SoundRelevance`, `AuthRedirect`, `VehFilter`, `AnimalFilter`, `PackerFilter`, `ChunkCache` (0n), `FastSave` (0o), `ParallelPacker` (0p), `FastZombieIngest` (0q), `Admission`, `IdGuard`, `SaveWake`, `DoorSlot`, and a background Rust **`World-Horde` 1M-zombie Kentucky migration bridge** (`0 ms` on PZ's main thread).
- **Live 500-Player A/B Proof (`mmo_probe.sh 500 town`, real `projectzomboid.jar`, `bench/results/jvm-500-ab.json`):**
  - Baseline Knox (`0a–0m`): `71.83 ms` median, `130.33 ms` p99, `25/300` late ticks.
  - Knox (`0a–0q` with `ParallelPacker` + `FastZombieIngest`): **`59.88 ms` median (`-16.6%`)**, **`93.21 ms` p99 (`-28.5%`, back under the 100 ms budget)**, **`3/300` late ticks (`-88.0%`)**, **`28.1M` duplicate zombie writes eliminated (`914.9 MiB` bulk memcpy)**, **`6.25M` `ShortFlags` allocs eliminated**.
- **`knox-frontdoor`** scales horizontally across $N$ JVM region servers behind a single UDP port with **dynamic load-balancing sliding borders (`--border-rebalance`)**, vehicle-safe crossings, and persistent home routing.
- **`knox-panel`** serves a zero-CDN, `#![forbid(unsafe_code)]` Mission Control dashboard (`1 Hz` telemetry sparklines, interactive Kentucky map, Prometheus `/metrics`, Discord alerts, online SQLite hot backups).

### Track 2: Zero-JVM Native Rust Server (`crates/knox-native`)

```text
           Real PZ 42.22.2 Clients (500 to 5,000+ over live UDP / RakNet 4)
             │                 │                 │                 │
      ┌──────▼──────┐   ┌──────▼──────┐   ┌──────▼──────┐   ┌──────▼──────┐
      │  NetShard 0 │   │  NetShard 1 │   │  NetShard 2 │…  │ NetShard K-1│
      │  UdpSocket  │   │  UdpSocket  │   │  UdpSocket  │   │  UdpSocket  │
      │  RakServer  │   │  RakServer  │   │  RakServer  │   │  RakServer  │
      └──────┬──────┘   └──────┬──────┘   └──────┬──────┘   └──────┬──────┘
             │   Parallel Drain (deadline-bounded) & Parallel Flush │
             ▼                                                      ▼
   ┌─────────────────────────────────────────────────────────────────────────┐
   │  Shared Read-Parallel RwLock<HashMap<(wx,wy), Arc<[u8]>>> ChunkCache    │
   │  (99.98% cache hit rate · zero per-request Vec allocs · zero-copy Arc)  │
   └─────────────────────────────────┬───────────────────────────────────────┘
                                     │
   ┌─────────────────────────────────▼───────────────────────────────────────┐
   │  Unified World Simulation: KnoxSim + knox-horde (1M–4M Kentucky Zombies)│
   │  Real baked Muldraugh/Kentucky (target/world.bin: 78×63 cells, 326k rds)│
   │  Multi-threaded deterministic active AI + flow fields + horde migration │
   └─────────────────────────────────┬───────────────────────────────────────┘
                                     │ Built ONCE per tick (~0.05–0.1 ms)
   ┌─────────────────────────────────▼───────────────────────────────────────┐
   │  NativeWireArena + O(1) Generation-Stamped 16-Tile 2D Spatial Grid      │
   │  • Encodes each unique zombie ONCE via Oracle-Rig ZombiePacket::write   │
   │  • O(1) grid clear via single u32 epoch increment (zero memset!)        │
   │  • Lock-free read-only AOI queries across all K shards in parallel      │
   │  • Reuses per-shard scratch buffers (zero per-peer Vec allocations!)    │
   └─────────────────────────────────────────────────────────────────────────┘
```

Every line of `knox-native`, `knox-sim`, `knox-horde`, `knox-world`, `knox-box3d`, `knox-net`, `knox-save`, `knox-region`, `knox-rig`, and `knox-panel` compiles under **`#![forbid(unsafe_code)]`** with **zero external Cargo crates (`std` only)**.

---

## 4. Three Real Systems Bugs We Killed Scaling from 500 → 5,000 Players

Real performance engineering is never a smooth straight line. Pushing `knox-native` past 1,000 and 4,000 real UDP clients exposed three textbook systems bottlenecks — and each took less than 50 lines of clean Rust to obliterate:

### War Story 1: Serial Single-Socket UDP Flushing Was 85% of the Tick
At 1,000 clients on 1 UDP socket, our per-phase profiler showed:
```text
sim = 0.6–5.8 ms | arena = 0.0 ms | aoi = 0.3–6.3 ms | flush = 38.5–92.4 ms
```
The simulation of 1,000,000 zombies and the Oracle-Rig Wire Arena were practically free — **85% of the tick was calling `sendto()` sequentially on one UDP socket**!

**Fix:** Multi-shard parallel RakNet front-doors (`--shards K`) inside the **single** zero-JVM process. Each shard owns its own `UdpSocket`, `RakServer`, peer map, and reusable scratch buffers, while reading the unified `&NativeWireArena` and `RwLock<ChunkCache>` lock-free in parallel via `std::thread::scope`. Immediately at 1,000 clients, median tick dropped to **10.8–12.4 ms** and p99 dropped under **28–72 ms**.

### War Story 2: The 8.9-Second Tick-Starvation Feedback Loop
With 1,000 clients walking in circles and crossing chunk borders simultaneously (`+41,516` chunks in one wave), `z_sync` suddenly stopped advancing for **8.9 seconds**, even though `tick_max` was only `37.3 ms`!

Why? `drain_udp()` looped `while drained < 16_384` until either the socket hit `WouldBlock` or 16,384 datagrams had been read. Under a chunk-request + resend storm from 1,000 clients, the socket **never** hit `WouldBlock`, trapping the main loop inside `drain_udp()` for 8.9 seconds while completely starving `if now >= next_tick`!

**Fix:** Pass a strict `deadline = next_tick` into `drain_udp()` so UDP draining yields the instant the tick clock expires. Steady-state tick rate immediately snapped to **exact `10.000 Hz`** (`+50,000` zombie sync packets every 5.0 seconds at 1,000 players, `+250,000` every 5.0 seconds at 5,000 players).

### War Story 3: Zero-Drain Deadlock & 3-Fragment UDP Amplification at 4,000+ Clients
At 4,000 clients with `z_cap = 64` (64 × 51 B = 3,264 B → **3 fragmented RakNet UDP datagrams per player** = 12,000 datagrams/tick), one late tick (`150 ms > 100 ms`) caused `Instant::now() >= deadline` to fire at `drained == 0`, skipping incoming `PING` keepalives completely!

**Fix:**
1. Enforce a **minimum 64-datagram drain floor** per shard (`if drained >= 64 && drained & 31 == 0 && Instant::now() >= deadline`) so keepalives and ACKs are *always* processed even under peak load.
2. Size high-density zombie sync frames to **single-MTU unfragmented UDP datagrams** (`z_cap = 24`, ~1,240 bytes < 1,400 MTU), slashing kernel UDP syscalls by **3×** while still streaming **1.2 million bit-exact `ZombiePacket`s/second** at 5,000 players.

Result: **5,000 / 5,000 real PZ 42.22.2 clients**, **`tick_p50 = 20.29 ms`**, **`tick_p99 = 48.06 ms`**, **`tick_max = 61.90 ms`**, **`0 / 690` late ticks**, **`1,047.3 MiB` RAM**.

---

## 5. Now Imagine This on a Real Dedicated Server

Look closely at our **8,000-client ceiling probe** (`bench/results/native-8000.json`) where this laptop topped out at **6,065 simultaneous in-world players**:
- `KnoxSim` (4,000,000 zombies + 6,065 players): **`1.9–5.7 ms`**
- `NativeWireArena` + O(1) spatial grid rebuild: **`0.1 ms`**
- `io_flush`: **`130–244 ms`** (macOS `lo0` loopback queue saturated by 16 server shard threads + 16 `knox-loadclient` threads = **32 runnable UDP threads fighting over 12 laptop cores**!)

Every single benchmark in this post was handicapped by running **thousands of simulated clients on the exact same laptop as the server**. On a real dedicated server (e.g., a 64–128 core AMD EPYC box with 10/25 GbE NICs, Linux `SO_REUSEPORT` / `sendmmsg` / `io_uring`, and external clients over the internet), the laptop loopback wall disappears — while the simulation + Wire Arena core is still sitting under **6 ms** at 6,000 players and 4,000,000 zombies.

---

## 6. Open Source, Clean-Room Hygiene & Reproducing Every Number

Knox Server is **100% open source under the MIT License**, with **zero external Cargo dependencies (`std` only)** and **zero proprietary Indie Stone code or assets**.

### Build & Run the Zero-JVM Server Yourself (No Game Files Required!)
```bash
git clone https://github.com/1dolphy/knox-server.git
cd knox-server

# Build the entire workspace + clean-room headless load client (std-only, offline-safe)
cargo build --release --workspace --bins
cargo build --release --manifest-path crates/knox-loadclient/Cargo.toml

# Run a 1,000-client, 1,000,000-zombie zero-JVM benchmark on your own machine:
ulimit -n 8192
./target/release/knox-native \
  --bind 127.0.0.1:27461 --shards 8 --world synthetic \
  --hz 10 --threads 8 --horde 1000000 --max-clients 2048 --seconds 42 &
sleep 2
./crates/knox-loadclient/target/release/knox-loadclient run \
  --server 127.0.0.1:27461,127.0.0.1:27462,127.0.0.1:27463,127.0.0.1:27464,127.0.0.1:27465,127.0.0.1:27466,127.0.0.1:27467,127.0.0.1:27468 \
  --clients 1000 --layout town --join-ms 15 --seconds 32 --threads 8
```

### Run the Full 8-Stage Verification Suite (With Local PZ 42.22.2 Installed)
```bash
./check.sh
```
This runs every `#![forbid(unsafe_code)]` boundary audit, all 15 real-JAR Java checks + negative controls, `cargo clippy --workspace --all-targets -- -D warnings`, Jar Datagen `SHA256SUMS`, `knox-rig score --strict` (`11/11 = 100.0%`) + negative control, `1T == 8T` bit-exact determinism, live 256-client UDP soak, 2,000p / 105k active / 4M horde @ 60 Hz zero-alloc simulation benchmark, and real headless PZ 42.22.2 `GameServer` takeover.

---

*Built with respect for The Indie Stone's Project Zomboid and inspired by [Calcite](https://github.com/ellipog/calcite)'s clean-room, oracle-driven systems engineering.*
