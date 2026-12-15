# Knox Server: Build Plan (The Calcite of Project Zomboid)

Knox Server applies the clean-room, oracle-verified, region-parallel server architecture pioneered by Calcite to **Project Zomboid Build 42.22.2**.

## Goals

1. **Bit-Exact Vanilla Parity.** Every wire codec, math helper, hash, flag mask, visibility rule, and world format is checked bit-for-bit against the real signed `projectzomboid.jar` via the clean-room Oracle Rig. Deliberate bugfixes (such as 16-bit ID wrap collision guards) are listed explicitly in `rig/differences/`.
2. **Extreme Multi-Core Performance.** Zero-allocation tick loops, dynamic actor-per-region parallelism with lent state (`1T == NT` bit-identical digests), off-tick chunk I/O and saving, and a zero-JVM native server track that cuts 500-player RAM by >20× and tick latency by >10× compared to the stock JVM.
3. **Zero Proprietary Assets in Repo.** Knox contains no Indie Stone code or assets. All game tables and oracle hashes are extracted deterministically from a local copy of `projectzomboid.jar`.

## Phases & Gates

| Phase | Milestone | Hard Gate | Status |
|---|---|---|---|
| **0** | Architecture, decision log & pure-MIT Rust core (`knox-world`, `knox-horde`, `knox-sim`, `knox-box3d`, `knox-save`, `knox-region`) | `G0.1`: `#![forbid(unsafe_code)]`, 0 allocs/tick, `1T == 8T` bit-identical state hash, 2,000p / 105k active / 4M horde @ 60 Hz | **PASSED** |
| **1** | **Clean-Room Oracle Rig** (`oracle/vanilla-adapter`, `crates/knox-rig`, `cases/`, `expected/42.22.2/`, `rig/differences/`) | `G1.1`: Vanilla agrees with itself across repeated runs; `G1.2`: `knox-rig score --strict` hits **100%** (11/11 across 7 probes); `G1.3`: 1-bit negative control caught | **PASSED** |
| **2** | **Jar-Driven Data Generator** (`oracle/datagen/PzDatagen.java` → `generated/42.22.2/`) | `G2.1`: Single command extracts 303 packets, 114 `IsoFlagType`s, 13 `WalkType`s, 41 `ZombieState`s, 14 `Flag`s, 18 `BodyPartType`s from `projectzomboid.jar`; `G2.2`: Byte-identical SHA-256 on rerun | **PASSED** |
| **3** | **Live JVM Accelerator (`knox-ferric` Walls 0a–0q + `knox-frontdoor` + `knox-panel`)** | `G3.1`: 15/15 real-JAR checks pass; `G3.2`: 500 real PZ 42.22.2 clients under 100 ms p99 budget (`59.88 ms` p50, `93.21 ms` p99, `-88%` late ticks, 0 byte diffs) | **PASSED** |
| **4** | **Dynamic Actor-Per-Region Runtime + Lent State + Lockstep Replay** (`knox-region` `LentPool`, `LockstepTrace`, `knox-regions-bench`) | `G4.1`: Solo region exact serial equivalence; `G4.2`: 64-region `1..12` thread sweep bit-identical every tick (`0.018–0.024 ms` barrier, `13.285 ms → 4.000 ms` on 8T); `G4.3`: 8T log replays bit-identically on 1T | **PASSED** |
| **5** | **Native Zero-JVM PZ 42.22.2 Server (`crates/knox-native`)** | `G5.1`: 500–5,000 real PZ 42.22.2 RakNet clients (`knox-loadclient` r18) join & walk baked Kentucky with `0` errors; `G5.2`: **5,000 real clients + 4,000,000 zombies** at **`20.29 ms` p50 / `48.06 ms` p99 / `61.90 ms` max / `0/690` late ticks / `1,047.3 MiB` RSS** (`bench/results/native-5000.json`), and **500 real clients @ 60 Hz (`6×` vanilla)** at **`4.19 ms` p50 / `0` resends / `177.9 MiB` RSS** (`bench/results/native-500-60hz.json`) | **PASSED** |
| **6** | **Full Gameplay Simulation Parity & World Save Round-Trip** | `G6.1`: Real PZ 42.22.2 worlds round-trip between vanilla and `knox-native`; `G6.2`: BodyDamage, moodles, inventory, combat, vehicles, and zombies pass parity suites | **PLANNED** |
| **7** | **Native & WASM Mod/Plugin Host** | `G7.1`: Hot-reloadable native + sandboxed WASM server plugins with budgeted execution and zero tick stalls | **PLANNED** |

## Rules for Every Phase

1. **Test and oracle first.** Every wire format or formula is added as an oracle probe with committed vanilla hashes before native code relies on it.
2. **Bit-exact, not approximate.** Floats are hashed by raw IEEE-754 bit patterns (`to_bits()`). Any deliberate divergence must be recorded in `rig/differences/`.
3. **Same inputs, same answer.** Any multi-threaded run must replay on 1 thread to the exact same per-tick world digest and outgoing packets.
4. **Track performance per milestone.** Multi-run medians go into `bench/results/*.json`; regressions >5% are investigated before moving on.
