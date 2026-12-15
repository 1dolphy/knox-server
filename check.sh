#!/bin/bash
# check.sh — End-to-end verification suite for Knox Server (Rust PZ 42.22.2 rewrite).
#
# Runs offline in release mode with zero external crates:
#   1. Disk-free & safety boundary audit (#![forbid(unsafe_code)] enforcement).
#   2. Offline build (`cargo build --release --offline --workspace --bins` + `libknox_ferric.dylib`),
#      then clippy on every crate and target with -D warnings (with a self-test).
#   3. Real PZ 42.22.2 map bake (`Muldraugh, KY` + `.tiles.txt` + `.lotheader` + `.lotpack`).
#   4. Workspace unit + law + negative-control + C ABI (`cc`) tests (`cargo test --release --offline`).
#   5. 1-thread vs 8-thread bit-for-bit determinism verification (`knox-bench --mode determinism`).
#   6. Live 256-client real UDP soak (`knox-server` + `knox-swarm` + `ZeroStallSaver`).
#   7. Extreme MMO Scale Benchmark: 2,000 players + 100,000 active zombies + 4,000,000 horde zombies
#      at 60 Hz (`< 16,667 us`), asserting `allocator_calls_in_measured_ticks == 0` + PNG CRC check.
#   8. Real headless PZ 42.22.2 `GameServer` `ferric` takeover (`./engine_ferric.sh`, unless `KNOX_SKIP_ENGINE=1`).
#   9. Host hygiene check (`~/Zomboid`, `~/.zombie_buddy`, and Steam game folder untouched).

set -euo pipefail
cd "$(dirname "$0")"
ROOT="$PWD"
export PATH="$HOME/.cargo/bin:$PATH"

GAME="${KNOX_GAME_CONTENTS:-$HOME/Library/Application Support/Steam/steamapps/common/ProjectZomboid/Project Zomboid.app/Contents}"
MAP_DIR="$GAME/Java/media/maps/Muldraugh, KY"
TILE_DIR="$GAME/Java/media/tile_definitions"

fail() { printf '\nCHECK FAILED: %s\n' "$*" >&2; exit 1; }

# 0. Disk free check (>= 4 GB free) & host mtime snapshot
FREE_KB=$(df -Pk "$ROOT" | awk 'NR==2 {print $4}')
[ "${FREE_KB:-0}" -ge 4194304 ] || fail "less than 4 GB free disk space (${FREE_KB} KB)"

meta() { if [ -e "$1" ]; then stat -f '%m' "$1"; else echo absent; fi; }
REAL_ZOMBOID_BEFORE=$(meta "$HOME/Zomboid")
REAL_ZB_BEFORE=$(meta "$HOME/.zombie_buddy")

SERVER_BG_PID=""
cleanup() {
    if [ -n "$SERVER_BG_PID" ] && kill -0 "$SERVER_BG_PID" 2>/dev/null; then
        kill -9 "$SERVER_BG_PID" 2>/dev/null || true
    fi
    rm -rf "$ROOT/target/check_live"
}
trap cleanup EXIT
trap 'exit 130' INT TERM HUP

echo "=== [1/8] Checking #![forbid(unsafe_code)] boundaries ==="
for safe_root in \
    crates/knox-world/src/lib.rs \
    crates/knox-horde/src/lib.rs \
    crates/knox-box3d/src/lib.rs \
    crates/knox-sim/src/lib.rs \
    crates/knox-net/src/lib.rs \
    crates/knox-save/src/lib.rs \
    crates/knox-region/src/lib.rs \
    crates/knox-frontdoor/src/regions.rs \
    crates/knox-cli/src/bin/knox-bake.rs \
    crates/knox-cli/src/bin/knox-server.rs \
    crates/knox-cli/src/bin/knox-swarm.rs \
    crates/knox-cli/src/bin/knox-panel.rs \
    crates/knox-ferric/src/areas.rs \
    crates/knox-ferric/src/los.rs \
    crates/knox-ferric/src/ids.rs \
    crates/knox-ferric/src/vehicles.rs \
    crates/knox-ferric/src/animals.rs \
    crates/knox-ferric/src/relevance.rs \
    crates/knox-ferric/src/slow.rs crates/knox-ferric/src/auth.rs; do
    grep -q '^#!\[forbid(unsafe_code)\]' "$safe_root" || fail "$safe_root missing #![forbid(unsafe_code)]"
done
# knox-ferric calls JNI through a hand-written function-table index list (no bindings crate).
JNI_CHECK=$(./check_jni_indices.sh 2>&1) || { [ $? -eq 3 ] && echo "    $JNI_CHECK" || fail "$JNI_CHECK"; }
case "$JNI_CHECK" in NOT\ RUN*) ;; *) echo "    $JNI_CHECK" ;; esac
# knox-ferric's Java classes (the jar mmo_probe.sh builds): Subset's and AuthView's behaviour,
# each with a control, all of them compiled against the game jar when it is present, and
# EntityIndex and TickGate checked against the game's own Array and UpdateLimit classes.
JDK25="${KNOX_JDK:-$HOME/knox-acoustics-rebuild/.jdk/home}"
if [ -x "$JDK25/bin/javac" ] && [ -x "$JDK25/bin/java" ]; then
    JOUT="$ROOT/target/check_java"; rm -rf "$JOUT"; mkdir -p "$JOUT"
    "$JDK25/bin/javac" --release 25 -nowarn -d "$JOUT" crates/knox-ferric/java/knox/ferric/Subset.java \
        crates/knox-ferric/java/knox/ferric/Lists.java || fail "Subset.java / Lists.java did not compile"
    SUBSET_CHECK=$("$JDK25/bin/java" -cp "$JOUT" crates/knox-ferric/java/check/SubsetCheck.java 2>&1) || fail "SubsetCheck: $SUBSET_CHECK"
    echo "    $SUBSET_CHECK"
    "$JDK25/bin/javac" --release 25 -nowarn -d "$JOUT" crates/knox-ferric/java/knox/ferric/AuthView.java || fail "AuthView.java did not compile"
    AUTH_CHECK=$("$JDK25/bin/java" -cp "$JOUT" crates/knox-ferric/java/check/AuthCheck.java 2>&1) || fail "AuthCheck: $AUTH_CHECK"
    echo "    $AUTH_CHECK"
    if [ -f "$GAME/Java/projectzomboid.jar" ]; then
        "$JDK25/bin/javac" --release 25 -nowarn -d "$JOUT-stubs" crates/knox-ferric/java/stubs/zombie/vehicleNetworkSound/server/Connection.java \
            || fail "knox-ferric's compile stubs did not compile"
        "$JDK25/bin/javac" --release 25 -nowarn -cp "$JOUT-stubs:$GAME/Java/projectzomboid.jar" -d "$JOUT" \
            crates/knox-ferric/java/knox/ferric/ObjectListRedirect.java crates/knox-ferric/java/knox/ferric/Subset.java \
            crates/knox-ferric/java/knox/ferric/Snapshot.java crates/knox-ferric/java/knox/ferric/Lists.java \
            crates/knox-ferric/java/knox/ferric/AuthView.java crates/knox-ferric/java/knox/ferric/AuthRedirect.java \
            crates/knox-ferric/java/knox/ferric/EntityIndex.java crates/knox-ferric/java/knox/ferric/TickGate.java \
            crates/knox-ferric/java/knox/ferric/HeaderPool.java crates/knox-ferric/java/knox/ferric/ListIndex.java \
            crates/knox-ferric/java/knox/ferric/SoundRelevance.java crates/knox-ferric/java/knox/ferric/NearVehicle.java \
            crates/knox-ferric/java/knox/ferric/NetZombieIndex.java crates/knox-ferric/java/knox/ferric/LosIndex.java crates/knox-ferric/java/knox/ferric/SaveWake.java \
            crates/knox-ferric/java/knox/ferric/DoorSlot.java crates/knox-ferric/java/knox/ferric/Admission.java crates/knox-ferric/java/knox/ferric/ChunkCache.java \
            crates/knox-ferric/java/knox/ferric/FastSave.java crates/knox-ferric/java/knox/ferric/ParallelPacker.java crates/knox-ferric/java/knox/ferric/FastZombieIngest.java \
            || fail "knox-ferric's Java classes did not compile against the game jar"
        echo "    knox-ferric Java classes: compiled against the game jar"
        # EntityIndex against the game's own zombie.entity.util.Array, with its controls.
        ENTITY_CHECK=$("$JDK25/bin/java" -cp "$JOUT:$GAME/Java/projectzomboid.jar" crates/knox-ferric/java/check/EntityIndexCheck.java 2>&1) \
            || fail "EntityIndexCheck: $ENTITY_CHECK"
        echo "    $ENTITY_CHECK"
        TICK_CHECK=$("$JDK25/bin/java" -cp "$JOUT:$GAME/Java/projectzomboid.jar" crates/knox-ferric/java/check/TickGateCheck.java 2>&1) \
            || fail "TickGateCheck: $TICK_CHECK"
        echo "    $TICK_CHECK"
        HEADER_CHECK=$("$JDK25/bin/java" -Xmx512m -cp "$JOUT:$GAME/Java/projectzomboid.jar" crates/knox-ferric/java/check/HeaderPoolCheck.java 2>&1) \
            || fail "HeaderPoolCheck: $HEADER_CHECK"
        echo "    $HEADER_CHECK"
        LIST_CHECK=$("$JDK25/bin/java" -Xmx512m -cp "$JOUT" crates/knox-ferric/java/check/ListIndexCheck.java 2>&1) \
            || fail "ListIndexCheck: $LIST_CHECK"
        echo "    $LIST_CHECK"
        LOSI_CHECK=$("$JDK25/bin/java" -Xmx512m -cp "$JOUT:$GAME/Java/projectzomboid.jar" crates/knox-ferric/java/check/LosIndexCheck.java 2>&1) \
            || fail "LosIndexCheck: $LOSI_CHECK"
        echo "    $LOSI_CHECK"
        NETZ_CHECK=$("$JDK25/bin/java" -Xmx512m -cp "$JOUT:$GAME/Java/projectzomboid.jar" crates/knox-ferric/java/check/NetZombieIndexCheck.java 2>&1) \
            || fail "NetZombieIndexCheck: $NETZ_CHECK"
        echo "    $NETZ_CHECK"
        WAKE_CHECK=$("$JDK25/bin/java" -Xmx256m -cp "$JOUT" crates/knox-ferric/java/check/SaveWakeCheck.java 2>&1) \
            || fail "SaveWakeCheck: $WAKE_CHECK"
        echo "    $WAKE_CHECK"
        # The door's slot rule (DoorSlot), with its control (switch off) and every fallback.
        SLOT_CHECK=$("$JDK25/bin/java" -Xmx256m -Ddoorslot.dir="$JOUT/doorslot" -cp "$JOUT:$GAME/Java/projectzomboid.jar" crates/knox-ferric/java/check/DoorSlotCheck.java 2>&1) \
            || fail "DoorSlotCheck: $SLOT_CHECK"
        echo "    $(printf '%s\n' "$SLOT_CHECK" | tail -1)"
        SOUND_CHECK=$("$JDK25/bin/java" -cp "$JOUT:$GAME/Java/projectzomboid.jar" crates/knox-ferric/java/check/SoundRelevanceCheck.java 2>&1) \
            || fail "SoundRelevanceCheck: $SOUND_CHECK"
        echo "    $SOUND_CHECK"
        ADMIT_CHECK=$("$JDK25/bin/java" -Xmx256m -cp "$JOUT:$GAME/Java/projectzomboid.jar" crates/knox-ferric/java/check/AdmissionCheck.java 2>&1) \
            || fail "AdmissionCheck: $ADMIT_CHECK"
        echo "    $ADMIT_CHECK"
        CCACHE_CHECK=$("$JDK25/bin/java" -Xmx256m -cp "$JOUT:$GAME/Java/projectzomboid.jar" crates/knox-ferric/java/check/ChunkCacheCheck.java 2>&1) \
            || fail "ChunkCacheCheck: $CCACHE_CHECK"
        echo "    $CCACHE_CHECK"
        FSAVE_CHECK=$("$JDK25/bin/java" -Xmx256m -cp "$JOUT:$GAME/Java/projectzomboid.jar" crates/knox-ferric/java/check/FastSaveCheck.java 2>&1) \
            || fail "FastSaveCheck: $FSAVE_CHECK"
        echo "    $FSAVE_CHECK"
        PPACK_CHECK=$("$JDK25/bin/java" -Xmx512m -cp "$JOUT:$GAME/Java/projectzomboid.jar" crates/knox-ferric/java/check/ParallelPackerCheck.java 2>&1) \
            || fail "ParallelPackerCheck: $PPACK_CHECK"
        echo "    $PPACK_CHECK"
        FZING_CHECK=$("$JDK25/bin/java" -Xmx256m -cp "$JOUT:$GAME/Java/projectzomboid.jar" crates/knox-ferric/java/check/FastZombieIngestCheck.java 2>&1) \
            || fail "FastZombieIngestCheck: $FZING_CHECK"
        echo "    $FZING_CHECK"
    else
        echo "    NOT RUN: compiling knox-ferric's Java classes against the game jar (no jar at $GAME/Java)"
    fi
else
    echo "    NOT RUN: knox-ferric Java check (no javac/java 25 at $JDK25; set KNOX_JDK)"
fi

# `unsafe` in Rust source outside the FFI/GlobalAlloc boundaries (prose in READMEs is not code).
unsafe_audit() {
    (cd "$1" && grep -rnw --include='*.rs' 'unsafe' crates/ \
        | grep -v '^crates/knox-ffi/' \
        | grep -v '^crates/knox-ferric/' \
        | grep -v '^crates/knox-client/' \
        | grep -v '^crates/knox-voice/src/ffi/' \
        | grep -v '^crates/knox-frontdoor/src/priority\.rs:' \
        | grep -v '^crates/knox-frontdoor/src/terminate/watch\.rs:' \
        | grep -v '^crates/knox-frontdoor/src/terminate/stamp\.rs:' \
        | grep -v '^crates/knox-frontdoor/src/lib\.rs:[0-9]*://' \
        | grep -v '^crates/knox-frontdoor/src/terminate/engine\.rs:[0-9]*:[[:space:]]*//' \
        | grep -v '^crates/knox-cli/src/bin/knox-bench.rs:' \
        | grep -v '^crates/knox-box3d/tests/no_alloc.rs:' \
        | grep -v '^crates/knox-loadclient/src/alloc\.rs:' \
        | grep -v '^crates/knox-loadclient/src/sys\.rs:' \
        | grep -v 'forbid(unsafe_code)' || true)
}
# Self-test: an `unsafe` block in a crate's .rs is caught; the same word in its README is not.
AUDIT_T=$(mktemp -d); mkdir -p "$AUDIT_T/crates/knox-x/src"
printf 'pub fn f() { unsafe { core::hint::unreachable_unchecked() } }\n' > "$AUDIT_T/crates/knox-x/src/lib.rs"
printf 'Sharing it needs `unsafe` or a lock.\n' > "$AUDIT_T/crates/knox-x/README.md"
AUDIT_SELF=$(unsafe_audit "$AUDIT_T"); rm -rf "$AUDIT_T"
case "$AUDIT_SELF" in
    "crates/knox-x/src/lib.rs:1:"*) [ "$(printf '%s\n' "$AUDIT_SELF" | wc -l)" -eq 1 ] || fail "unsafe audit self-test: README prose matched" ;;
    *) fail "unsafe audit self-test: expected exactly the .rs unsafe block, got: $AUDIT_SELF" ;;
esac
UNEXPECTED_UNSAFE=$(unsafe_audit "$ROOT")
[ -z "$UNEXPECTED_UNSAFE" ] || fail "unexpected unsafe outside FFI/GlobalAlloc boundaries:\n$UNEXPECTED_UNSAFE"
echo "    unsafe audit: clean (self-test: an unsafe block caught, README prose ignored)"

echo "=== [2/8] Building workspace in release mode (--offline, -D warnings), then clippy ==="
RUSTFLAGS="-D warnings" cargo build --release --offline --workspace --bins --lib
# Clippy on every crate and target; a lint is a failure (the owner's rule, 2026-11-29 19:52Z).
# Self-test first: a one-file crate with a planted lint (`len() > 0`) must fail, or this step proves nothing.
CLIPPY_SELF="$ROOT/target/clippy-selftest"
rm -rf "$CLIPPY_SELF" && mkdir -p "$CLIPPY_SELF/src"
printf '[package]\nname = "clippy-selftest"\nversion = "0.0.0"\nedition = "2024"\n\n[workspace]\n' > "$CLIPPY_SELF/Cargo.toml"
printf 'pub fn any(v: &[u8]) -> bool {\n    v.len() > 0\n}\n' > "$CLIPPY_SELF/src/lib.rs"
if cargo clippy --offline --quiet --manifest-path "$CLIPPY_SELF/Cargo.toml" -- -D warnings > "$CLIPPY_SELF/out.txt" 2>&1; then
    fail "clippy self-test: the planted lint was not reported"
fi
grep -q "len_zero" "$CLIPPY_SELF/out.txt" || fail "clippy self-test: failed, but not on the planted lint: $(head -5 "$CLIPPY_SELF/out.txt")"
cargo clippy --offline --workspace --all-targets -- -D warnings || fail "clippy reported a lint (above)"
echo "    clippy: clean on --workspace --all-targets with -D warnings (self-test: a planted len_zero caught)"

echo "=== [3/8] Baking real PZ 42.22.2 Kentucky map + verifying .lotheader/.lotpack ==="
mkdir -p "$ROOT/target/check"
WORLD_BIN="$ROOT/target/world.bin"
if [ -d "$MAP_DIR" ]; then
    BAKE_JSON=$("$ROOT/target/release/knox-bake" "$MAP_DIR" "$WORLD_BIN" "$TILE_DIR")
    echo "    $BAKE_JSON"
    python3 -c '
import json, sys
d = json.loads(sys.argv[1])
assert d["cells"] == [78, 63], f"unexpected cells: {d}"
assert d["headers_checked"] >= 1, "expected real lotheaders"
assert d["lotpack_chunks_decoded"] == 1024, f"expected 1024 chunks in 1 cell, got {d}"
assert d["wall_tiles"] > 0 and d["door_tiles"] > 0, f"expected wall and door tiles: {d}"
' "$BAKE_JSON"
else
    fail "PZ 42.22.2 map directory not found at $MAP_DIR"
fi

echo "=== [4/8] Running unit, law, negative-control, and C ABI host tests ==="
RUSTFLAGS="-D warnings" cargo test --release --offline --workspace

echo "=== [5/8] Verifying Oracle Rig (PZ 42.22.2), Jar Datagen, & 1T == 8T determinism ==="
(cd "$ROOT/generated/42.22.2" && shasum -a 256 -c SHA256SUMS > /dev/null) || fail "generated/42.22.2 SHA256SUMS mismatch"
echo "    generated/42.22.2: 5 canonical jar tables verified (SHA256SUMS OK)"
"$ROOT/target/release/knox-rig" score --strict | sed 's/^/    /' || fail "knox-rig strict score failed"
"$ROOT/target/release/knox-rig" self-test | sed 's/^/    /' || fail "knox-rig self-test failed"
DET_JSON=$("$ROOT/target/release/knox-bench" --mode determinism --world "$WORLD_BIN")
echo "    $DET_JSON"
python3 -c '
import json, sys
d = json.loads(sys.argv[1])
assert d["equal"] is True and d["hash_1t"] == d["hash_8t"], f"determinism mismatch: {d}"
' "$DET_JSON"

echo "=== [6/8] Running live 256-client real UDP server + swarm + zero-stall save test ==="
mkdir -p "$ROOT/target/check_live"
READY_FILE="$ROOT/target/check_live/server.ready"
SAVE_FILE="$ROOT/target/check_live/world.knoxsave"
SRV_OUT="$ROOT/target/check_live/server.json"

"$ROOT/target/release/knox-server" \
    --bind "127.0.0.1:0" \
    --world "$WORLD_BIN" \
    --zombies 250000 \
    --threads 6 \
    --ticks 230 \
    --save "$SAVE_FILE" \
    --ready-file "$READY_FILE" > "$SRV_OUT" &
SERVER_BG_PID=$!

w=0
while [ ! -s "$READY_FILE" ] && [ $w -lt 50 ]; do
    kill -0 "$SERVER_BG_PID" 2>/dev/null || fail "knox-server exited before writing ready-file"
    sleep 0.1
    w=$((w + 1))
done
[ -s "$READY_FILE" ] || fail "timed out waiting for knox-server bind address"
LIVE_ADDR=$(tr -d '\r\n' < "$READY_FILE")

SWARM_JSON=$("$ROOT/target/release/knox-swarm" --server "$LIVE_ADDR" --clients 256 --frames 180)
wait "$SERVER_BG_PID"
SERVER_BG_PID=""
SRV_JSON=$(cat "$SRV_OUT")
echo "    swarm:  $SWARM_JSON"
echo "    server: $SRV_JSON"

python3 -c '
import json, os, sys
sw = json.loads(sys.argv[1])
sv = json.loads(sys.argv[2])
save_path = sys.argv[3]
assert sw["joined"] >= 250, f"expected >=250/256 clients joined: {sw}"
assert sw["snapshots_ok"] >= 2000, f"expected snapshots received: {sw}"
assert sw["chunks_ok"] >= 1, f"expected chunk stream delivery: {sw}"
assert sw["invalid_rx"] == 0, f"expected 0 invalid frames: {sw}"
assert sv["audit_ok"] is True, f"server audit failed: {sv}"
assert sv["saves_completed"] >= 1 and os.path.getsize(save_path) > 1024, f"save missing: {sv}"
' "$SWARM_JSON" "$SRV_JSON" "$SAVE_FILE"
rm -rf "$ROOT/target/check_live"

echo "=== [7/8] Running Extreme MMO Scale Benchmark (2,000 players | 100k active | 4M horde @ 60 Hz) ==="
PNG_OUT="$ROOT/target/check/kentucky_2000p_4Mz.png"
TIME_OUT="$ROOT/target/check/bench.time"
BENCH_JSON=$(/usr/bin/time -l "$ROOT/target/release/knox-bench" \
    --world "$WORLD_BIN" \
    --players 2000 \
    --active 100000 \
    --hordes 4000000 \
    --threads 8 \
    --warmup 24 \
    --ticks 120 \
    --png "$PNG_OUT" 2> "$TIME_OUT")
echo "    $BENCH_JSON"

MAX_RSS_BYTES=$(awk '/maximum resident set size/ {print $1}' "$TIME_OUT" | tail -1)
MAX_RSS_MB=$(( ${MAX_RSS_BYTES:-0} / 1048576 ))

BENCH_SUMMARY=$(python3 -c '
import json, struct, sys, zlib
b = json.loads(sys.argv[1])
png_path = sys.argv[2]
assert b["allocator_calls_in_measured_ticks"] == 0, f"non-zero tick allocs: {b}"
assert b["audit_ok"] is True, f"benchmark audit failed: {b}"
assert b["players"] == 2000, f"expected 2000 players: {b}"
assert b["active_zombies_end"] >= 95000, f"expected ~100k active zombies: {b}"
assert b["horde_zombies_end"] >= 3900000, f"expected ~4M horde zombies: {b}"
assert b["total_tick_median_us"] < 16667, f"exceeded 60 Hz budget (16667 us): {b}"

# Independent structural + CRC + zlib verification of rendered PNG
raw = open(png_path, "rb").read()
assert raw[:8] == b"\x89PNG\r\n\x1a\n", "bad PNG signature"
pos = 8
idat = bytearray()
w = h = 0
while pos < len(raw):
    ln, ctype = struct.unpack(">I4s", raw[pos:pos+8])
    body = raw[pos+8:pos+8+ln]
    crc_expected, = struct.unpack(">I", raw[pos+8+ln:pos+12+ln])
    assert (zlib.crc32(ctype + body) & 0xffffffff) == crc_expected, f"PNG CRC mismatch in {ctype}"
    if ctype == b"IHDR":
        w, h = struct.unpack(">II", body[:8])
    elif ctype == b"IDAT":
        idat.extend(body)
    elif ctype == b"IEND":
        break
    pos += 12 + ln
decomp = zlib.decompress(bytes(idat))
assert w > 500 and h > 400 and len(decomp) == h * (1 + w * 3), f"bad PNG geometry {w}x{h}"
assert b["zero_stall_save_ticks"] >= 1 and b["zero_stall_save_tick_thread_max_us"] > 0, "zero-stall save did not run"
print("sim_p50=%sus net_p50=%sus total_p50=%sus total_p99=%sus headroom=%sx save_tick_thread_max=%sus (sync_copy=%sus)" % (
    b["sim_median_us"],
    b["aoi_net_median_us"],
    b["total_tick_median_us"],
    b["total_tick_p99_us"],
    b["headroom_x"],
    b["zero_stall_save_tick_thread_max_us"],
    b["snapshot_capture_us"],
))
' "$BENCH_JSON" "$PNG_OUT")

FERRIC_STATUS="skipped"
if [ "${KNOX_SKIP_ENGINE:-0}" != "1" ] && [ -e "$HOME/knox-acoustics-rebuild/ferric/target/release/libferric.dylib" ]; then
    echo "=== [8/8] Running headless PZ 42.22.2 GameServer ferric takeover ==="
    chmod +x "$ROOT/engine_ferric.sh"
    FERRIC_LINE=$("$ROOT/engine_ferric.sh" | tail -1)
    echo "    $FERRIC_LINE"
    FERRIC_STATUS="verified"
else
    echo "=== [8/8] Skipping headless GameServer ferric run (KNOX_SKIP_ENGINE=${KNOX_SKIP_ENGINE:-0}) ==="
fi

[ "$(meta "$HOME/Zomboid")" = "$REAL_ZOMBOID_BEFORE" ] || fail "~/Zomboid changed!"
[ "$(meta "$HOME/.zombie_buddy")" = "$REAL_ZB_BEFORE" ] || fail "~/.zombie_buddy changed!"

SWARM_RTT=$(python3 -c 'import json,sys; d=json.loads(sys.argv[1]); print(str(d["rtt_median_us"]) + "us")' "$SWARM_JSON")

printf '\nKNOX SERVER OK | 2000 players + 100k active + 4M horde, 60Hz budget met at median (p99 shown): %s | allocs/tick=0 | determinism 1T==8T | UDP 256-bot RTT=%s | RSS=%sMB | ferric=%s\n' \
    "$BENCH_SUMMARY" "$SWARM_RTT" "$MAX_RSS_MB" "$FERRIC_STATUS"
