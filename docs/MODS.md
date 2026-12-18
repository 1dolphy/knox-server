# Using Mods & Running Knox Server as a Literal Drop-In Replacement

**Yes — existing Project Zomboid 42.22.2 modded servers (Steam Workshop `WorkshopItems=`, Lua `Mods=`, custom `Map=` mods, `SandboxVars.lua`, and existing world saves) work directly with Knox Server, with zero client mods required.**

Choose the integration path that fits your server:

| Deployment Path | Custom Loader? | Steam Workshop & Lua Mods | What You Get |
|---|---|---|---|
| **Option A: Standard ZombieBuddy 2.3+ Mod (`./knoxctl zb-install`)** | **None** (`-javaagent:ZombieBuddy.jar` only) | **100% compatible (PZ 42.22.2 & 42.23.0+)** | **17 zero-alloc ByteBuddy `@Patch` hooks** (**`ParallelPacker` Wire Arena**, **`FastZombieIngest`**, **`FastSave`**, **`ChunkCache`**, **`NetZombieIndex`**, **`LosIndex`**, **`NearVehicle`**, **`SoundRelevance`**, **Adaptive `Admission` Queue**), 1 Hz `live.json` telemetry, automatic build self-checks, and per-wall circuit breakers. |
| **Option B: Full Drop-In Launcher (`./knoxctl attach <servername>`)** | `libferric` JVMTI agent | **100% compatible** | Everything in Option A **plus** native-level walls (`ConnCap` `1,024–8,191`, `IdGuard`, `EntityIndex`, `HeaderPool`, `Admission` queue, `SaveWake`, `PlayerDBCommit`, 1M-zombie `World-Horde` bridge) + auto-started `knox-panel` Mission Control. Preserves your existing `-cachedir`, `.ini`, `Mods=`, `WorkshopItems=`, `Map=`, and saves untouched. |
| **Option C: Zero-JVM Native Rust Server (`knox-native`)** | None (standalone Rust binary) | Native Rust core (no Kahlua Lua VM yet — Phase 6/7) | Up to **5,000 real PZ 42.22.2 UDP clients + 4M zombies in 1.02 GiB RAM** (`0/690` late ticks) and **60 Hz** mode (`4.19 ms` p50). |

---

## Option A: Standard ZombieBuddy 2.3+ (Zero Custom Loader!)

If your server already uses [ZombieBuddy](https://steamcommunity.com/sharedfiles/filedetails/?id=3619862853) (`ZombieBuddy.jar` 2.3+):

1. **Build the ZombieBuddy mod bundle:**
   ```bash
   ./tools/build-zb.sh
   # Produces: dist/zb/KnoxServer/42/mod.info + dist/zb/KnoxServer/42/media/java/KnoxServer.jar
   ```
2. **Copy `dist/zb/KnoxServer` into your server's `Zomboid/mods/` folder** (alongside your other mods).
3. **Add `KnoxServer` to `Mods=` in your existing `<servername>.ini`** (e.g., `Mods=KnoxServer;ExistingModA;ExistingModB`).
4. **Approve `KnoxServer.jar` in ZombieBuddy** (or add its SHA-256 to `.zombie_buddy/mod_approvals.json`) and boot your server with standard `-javaagent:ZombieBuddy.jar`.

### What Runs Under ZombieBuddy (17 Zero-Alloc ByteBuddy `@Patch` Hooks)
All 17 hooks in [`zb/src/knox/zb/Patches.java`](../zb/src/knox/zb/Patches.java) are pure Java (zero JNI, zero `libferric`, zero per-call heap allocations via `MethodHandle.invokeExact` + primitive return encoding), armed ON by default, re-entry guarded, protected by an automatic **per-wall circuit breaker** (3 errors disables only that wall back to stock without crashing), and individually toggleable via env var (`KNOX_ZB_<WALL>=0`), system property (`-Dknox.zb.<wall>=false`), or safe mode (`KNOX_ZB_SAFE_MODE=1`):

| Knox Wall | Target Build 42 Method | Disable Env Var / Property |
|---|---|---|
| **Wall 0p `ParallelPacker`** (Same-tick `ZombiePacket` Wire Arena + 12T work-stealing) | `zombie.popman.NetworkZombiePacker.postupdate()` | `KNOX_ZB_PARALLEL_PACKER=0` |
| **Wall 0q `FastZombieIngest`** (Zero-alloc flags + O(1) `WalkType` speed table) | `NetworkZombieVariables.setBooleanVariables(IsoZombie, short)` & `IsoZombie.setSpeedTypeFromWalkType()` | `KNOX_ZB_FAST_ZOMBIE_INGEST=0` |
| **Wall 0o `FastSave`** (Warm 16-core work-stealing `SaveAll`) | `zombie.network.ServerMap.SaveAll()` | `KNOX_ZB_FAST_SAVE=0` |
| **Wall 0n `ChunkCache`** (Same-tick serialized chunk download cache) | `zombie.iso.IsoChunk.SaveLoadedChunk(ClientChunkRequest$Chunk, CRC32)` | `KNOX_ZB_CHUNK_CACHE=0` |
| **Wall 0l `NetZombieIndex`** (401 ns → 8 ns O(1) lookup) | `zombie.popman.NetworkZombieList.getNetworkZombie(IConnection)` | `KNOX_ZB_NET_ZOMBIE_INDEX=0` |
| **Wall 0m `LosIndex`** (O(1) `ServerLOS` player index) | `zombie.network.ServerLOS.isCouldSee(IsoPlayer, IsoGridSquare)` | `KNOX_ZB_LOS_INDEX=0` |
| **Wall 0k `NearVehicle`** (Spatial-grid vehicle proximity check) | `zombie.characters.IsoGameCharacter.checkIsNearVehicle()` (guarded to `IsoPlayer`) | `KNOX_ZB_NEAR_VEHICLE=0` |
| **Wall 0j `SoundRelevance`** (Sounding-vehicle-only relevance filter) | `zombie.vehicleNetworkSound.server.Manager.getVehiclesRelevantToConnection` (auto-skips on `42.23.0+` where TIS added native `activeVehicles`) | `KNOX_ZB_SOUND_RELEVANCE=0` |
| **Adaptive `Admission` Queue** (16..32 dynamic login slots) | 6 static methods on `zombie.network.LoginQueue` | `KNOX_ZB_ADMISSION=0` |
| **1 Hz Live Telemetry** (`knox-panel` compatible `live.json` + live player count) | `ServerMap.preupdate()` / `ServerMap.postupdate()` | Set `KNOX_ZB_LIVE_JSON=/path/to/live.json` |

### Verified Live on Real PZ `42.23.0` Under ZombieBuddy 2.3.4 Alone
Running `./knoxctl zb-verify` (`./tools/verify-zb.sh`) against the real signed `projectzomboid.jar` (`42.23.0`) with ONLY `-javaagent:ZombieBuddy.jar=policy=deny-new` (zero `libferric`) and 16 live `knox-loadclient` UDP clients verified:
- `16/16` clients reached world and completed cleanly (`0` resends, `0.000%` loss, `rtt p50 = 0–1 ms`)
- Live counters in a 20 s run: `los_index=1,222,341`, `fast_flags=74,114`, `fast_walk=74,114`, `chunk_cache=11,458`, `net_zombie=4,692`, `near_vehicle=1,665`, `admission=210`, `parallel_packer=145`, `fast_save=1`, `sound_rel=0` (auto-skipped cleanly on `42.23.0`!)
- `0` `VerifyError`, `0` `ClassFormatError`, `0` `IllegalAccessError`, `0` circuit-breaker trips, and automatic stand-down verified when `libferric` is also active.

### Automatic Coexistence With `ferric`
If both `libferric` and `ZombieBuddy.jar` are loaded on the same JVM, `KnoxZbBridge` detects `libferric` automatically, logs `ferric loader already active; ZombieBuddy bridge standing down`, and yields cleanly so zero double-patching ever occurs.

### Verify ZombieBuddy Integration Locally
```bash
./tools/verify-zb.sh
```
Boots a live JVM with the **real `ZombieBuddy.jar` v2.3.4 `-javaagent:ZombieBuddy.jar=policy=deny-new`** and SHA-256 `mod_approvals.json`, verifying all 11 `@Patch` classes weave cleanly with zero `VerifyError`/`ClassFormatError`, re-entry fallback safety, negative controls, `live.json` emission, and `ferric` coexistence stand-down.

---

## Option B: Literal Drop-In Replacement for Existing Modded Servers (`./knoxctl attach`)

Upgrade an existing Linux SteamCMD or macOS PZ 42.22.2 server in place without modifying your Steam install, `.ini`, `SandboxVars.lua`, Workshop mods, or world saves:

```bash
# Generate a cross-platform drop-in launcher (Linux SteamCMD + macOS Steam auto-detected)
./knoxctl attach servertest \
  --zomboid-dir ~/Zomboid \
  --steam \
  --heap 16384m \
  --conn-cap 1024 \
  --out ./start-knox-servertest.sh

# Safely inspect detected Mods=, WorkshopItems=, Map=, and paths without booting:
./start-knox-servertest.sh --dry-run

# Launch your existing modded server with all 17+ Knox Walls (0a–0q) + Mission Control:
./start-knox-servertest.sh
```

- Uses `-cachedir="$ZDIR"` directly — works with any custom server directory path.
- Preserves `-Dzomboid.steam=1` and `LD_LIBRARY_PATH` / `DYLD_LIBRARY_PATH` so Steam Workshop (`WorkshopItems=`) downloads and updates all Workshop mods automatically.
- Passes any extra `GameServer` CLI arguments (`-adminpassword`, `-port`, `-nosteam`, `-debug`) straight through identically to vanilla `start-server.sh`.

---

## Mod Compatibility Matrix

- **Lua Mods (server/client/shared):** **100% compatible.** Knox never alters Kahlua VM, Lua `Events.*`, `ModData`, `sendClientCommand`/`sendServerCommand`, or `SandboxVars`.
- **Steam Workshop Mods (`WorkshopItems=`):** **100% compatible** on both Option A (ZombieBuddy) and Option B (`knoxctl attach --steam`).
- **Custom Map Mods (`Map=RavenCreek;Muldraugh, KY`):** **100% compatible.** `ChunkCache`, `FastSave`, `LosIndex`, and `ServerMap` operate dynamically on `(wx, wy)` coordinates and preserve modded map chunks byte-for-byte.
- **Custom Vehicle Mods (KI5, Filibuster Rhymes, Autotsar):** **100% compatible.** `NearVehicle` and `SoundRelevance` inspect live `BaseVehicle` instances dynamically.
- **Custom Zombie / Outfit / Weapon / Trait Mods:** **100% compatible.** `ParallelPacker` calls PZ's real `ZombiePacket.write()` once per tick and copies the exact serialized bytes (`0` diffs), and `FastZombieIngest` loads `WalkType.values()` dynamically at startup.
- **Other ZombieBuddy Java Mods:** Compatible; if another Java bytecode mod patches the exact same method as a specific Knox wall, toggle that individual wall off via `KNOX_ZB_<WALL>=0` (Option A) or `KNOX_FERRIC_<WALL>=0` (Option B).
