#!/bin/bash
# mmo_probe.sh — How does the REAL Project Zomboid 42.22.2 dedicated server cope as players join?
#
# Boots the stock headless GameServer in ./sandbox (same containment as engine_ferric.sh) with
# libknox_ferric.dylib in observer mode (KNOX_FERRIC_SIM=0: no Knox code in the tick, it only
# times ServerMap.preupdate -> postupdate, i.e. the server's world update, and the main-loop
# period, and counts what the server hands its native population manager). Then connects N fake clients with the game's own load tester,
# zombie.network.FakeClientManager, which speaks the real client protocol over the game's RakNet.
#
#   ./mmo_probe.sh <clients> [town|spread]      e.g.  ./mmo_probe.sh 64 town
#   KNOX_PROBE_MERGE=1 ./mmo_probe.sh 32         same, with knox-ferric's popman cell-list merge on
#   KNOX_PROBE_LOS_GRID=1 ./mmo_probe.sh 64      IsoPlayer.updateLOS walks only nearby objects (los.rs)
#   KNOX_PROBE_LOS_GRID=1 KNOX_PROBE_LOS_VERIFY=1 ./mmo_probe.sh 32
#                                                 ... and asks ServerLOS.isCouldSee about every object
#                                                 it leaves out (expect 0 violations; slow, not for timing)
#   KNOX_PROBE_LOS_HALF=10 (with the two above)  negative control: a box smaller than the LOS window
#                                                 must produce violations
#   KNOX_PROBE_AGENT=/path/libferric.dylib KNOX_PROBE_FERRIC_CLI=/path/ferric   pin the ferric agent
#   KNOX_PROBE_PURPOSE_FILE=/path/file           written while the shared server lock is held
#   KNOX_PROBE_LOCK_YIELD=1                      before asking for the lock, let listed waiters go first
#                                                 (lock_fair.sh; a series sets it after its first run)
#   KNOX_PROBE_LOCK_WAIT_S=2400                  how long to wait for the lock
#
# The layout only sets the spawn each scenario *requests*. The load tester's clients log in as
# plain users ("cannot teleport"), so the server places most of them at its own spawn points
# anywhere on the map, whatever the layout says. Read each client's real position from its
# "received N chunks around (cx,cy)" line (the summary below does).
#
# Observer hooks only change the game when KNOX_PROBE_MERGE=1 (cell list coalesced, areas.rs) or
# KNOX_PROBE_LOS_GRID=1 (objects outside a player's LOS window no longer get that player's render
# alpha written on the server; los.rs).
#
# Safety: takes ~/knox-acoustics-rebuild/verify/sandbox/.server-lock; UDP 27421/27422 for the
# server; fake clients bind from 17500; -Duser.home points into ./sandbox for both JVMs; kills
# only the pids it started; fails if the Steam game folder, ~/Zomboid or ~/.zombie_buddy changed.

set -euo pipefail
cd "$(dirname "$0")"
ROOT="$PWD"

CLIENTS="${1:-16}"
LAYOUT="${2:-town}"
case "$CLIENTS" in ''|*[!0-9]*) echo "usage: $0 <clients> [town|spread]" >&2; exit 2 ;; esac
CONN_CAP="${KNOX_PROBE_CONN_CAP:-255}"     # wall 3: connections the server takes (conn_slots.rs); 255 = stock
MAX_PLAYERS=$((CONN_CAP - 1))
[ "$CLIENTS" -ge 1 ] && [ "$CLIENTS" -le "$MAX_PLAYERS" ] || { echo "clients must be 1..$MAX_PLAYERS (MaxPlayers; raise KNOX_PROBE_CONN_CAP for more)" >&2; exit 2; }

REF_REPO="${KNOX_REF_REPO:-$HOME/knox-acoustics-rebuild}"
GAME="${KNOX_GAME_CONTENTS:-$HOME/Library/Application Support/Steam/steamapps/common/ProjectZomboid/Project Zomboid.app/Contents}"
JRE="$GAME/PlugIns/jre-aarch64/Contents/Home"
AGENT="${KNOX_PROBE_AGENT:-$REF_REPO/ferric/target/release/libferric.dylib}"
FERRIC_CLI="${KNOX_PROBE_FERRIC_CLI:-$REF_REPO/ferric/target/release/ferric}"
MOD_DYLIB="${KNOX_PROBE_MOD_DYLIB:-$ROOT/target/release/libknox_ferric.dylib}"   # another build (a control) with KNOX_PROBE_MOD_DYLIB

SB="$ROOT/sandbox"
HOMEDIR="$SB/home"
FAKEHOME="$SB/fakehome"
FAKELIB="$SB/fakelib"
HEAP="${KNOX_PROBE_HEAP:-6144m}"     # server -Xmx (64 spread players exhausted 6144m once)
# The server's collector and object layout flags (rust-load-client, 2026-12-01, the memory cut;
# default unchanged): e.g. "-XX:+UseG1GC -XX:+UseCompactObjectHeaders" (compressed pointers, 8-byte headers).
read -r -a GC_FLAGS <<< "${KNOX_PROBE_GC_FLAGS:--XX:+UseZGC}"
# KNOX_PROBE_JOIN_MS: the Rust client's --join-ms (default 150, unchanged): 1,000 joins at 150 ms flooded
# the server under load (2026-12-01, rust-load-client).
MERGE="${KNOX_PROBE_MERGE:-0}"         # 1: knox-ferric coalesces the popman cell list (areas.rs)
PROFILE="${KNOX_PROBE_PROFILE:-0}"     # 1: time the stock server's subsystems per tick (adds hook overhead)
LOS_GRID="${KNOX_PROBE_LOS_GRID:-0}"   # 1: updateLOS walks only the objects near each player (los.rs)
ID_GUARD="${KNOX_PROBE_ID_GUARD:-0}"   # 1: network IDs never land on a live object (ids.rs)
VEH="${KNOX_PROBE_VEH_FILTER:-0}"      # 1: isVehicleBetween tests only nearby vehicles (vehicles.rs)
VEH_VERIFY="${KNOX_PROBE_VEH_VERIFY:-0}"
VEH_SLACK="${KNOX_PROBE_VEH_SLACK:-4}"
VEH_SCALE="${KNOX_PROBE_VEH_REACH_SCALE:-1}"
ANIMAL="${KNOX_PROBE_ANIMAL_FILTER:-0}"  # 1: each animal's updateLOS walks only nearby zombies (animals.rs)
ANIMAL_VERIFY="${KNOX_PROBE_ANIMAL_VERIFY:-0}"
ANIMAL_RADIUS="${KNOX_PROBE_ANIMAL_RADIUS:-10}"
ANIMAL_MARGIN="${KNOX_PROBE_ANIMAL_MARGIN:-8}"
PACKER="${KNOX_PROBE_PACKER_FILTER:-0}"  # 1: getZombieData walks only the zombies a connection can be sent (relevance.rs)
PACKER_VERIFY="${KNOX_PROBE_PACKER_VERIFY:-0}"
PACKER_SHRINK="${KNOX_PROBE_PACKER_SHRINK:-0}"
AUTH="${KNOX_PROBE_AUTH_FILTER:-0}"      # 1: zombie ownership (updateAuth) walks only each zombie's candidate connections (auth.rs; needs the jar)
AUTH_VERIFY="${KNOX_PROBE_AUTH_VERIFY:-0}"
AUTH_SHRINK="${KNOX_PROBE_AUTH_SHRINK:-0}"
ENTITY="${KNOX_PROBE_ENTITY_INDEX:-0}"     # 1: constant-time ECS entity removal (EntityIndex.java; needs the jar)
ENTITY_VERIFY="${KNOX_PROBE_ENTITY_VERIFY:-0}"    # 1: every indexed position checked against the stock scan
ENTITY_CONTROL="${KNOX_PROBE_ENTITY_CONTROL:-0}"  # 1: negative control (positions go stale; the checks must catch them)
ENTITY_TIMED="${KNOX_PROBE_ENTITY_TIMED:-0}"      # 1: time every ECS removal on the main thread (with the index on or off)
CLIENT_KIND="${KNOX_PROBE_CLIENT:-java}"   # java: one FakeClientManager JVM per client; rust: the load-client session's binary
RUST_CLIENT="${KNOX_PROBE_RUST_CLIENT:-$HOME/knox-loadclient/dist/r4/knox-loadclient}"
RUST_ARGS="${KNOX_PROBE_RUST_ARGS:-}"       # extra arguments for the Rust client (e.g. its witness mode)
RUST_LAYOUT="${KNOX_PROBE_RUST_LAYOUT:-}"   # the Rust client's --layout (default: the probe's layout)
RUST_SECONDS="${KNOX_PROBE_RUST_SECONDS:-}" # the Rust client's --seconds (default: the probe's timeout + 60 s; it is stopped when the results appear)
RUST_STOP="${KNOX_PROBE_RUST_STOP:-0}"       # 1: give the Rust client (r6 on) a --stop-file and, when the results appear, end it through that
                                            # (goodbyes and its end lines: voice_rx, voice_player) before the server stops; 0: SIGTERM, no end lines
RUST_STOP_AFTER="${KNOX_PROBE_RUST_STOP_AFTER_S:-0}"  # with RUST_STOP=1: not before the client has run this many seconds (its talk
                                            # window, say), however early the measured ticks end; the server keeps running meanwhile
TAG="${KNOX_PROBE_TAG:-}"                   # extra run-folder suffix
RELAY="${KNOX_PROBE_RELAY:-}"            # optional UDP relay binary (a capture for the load-client session)
RELAY_PORT="${KNOX_PROBE_RELAY_PORT:-27500}"
RELAY_SECONDS="${KNOX_PROBE_RELAY_SECONDS:-150}"
TICK_HZ="${KNOX_PROBE_TICK_HZ:-10}"         # server tick rate (wall 5); 10 = stock
TICK_GATE="${KNOX_PROBE_TICK_GATE:-0}"      # 1: TickGate's redirects and world-clock count at 10 Hz too (the control)
SPAWN_POINT="${KNOX_PROBE_SPAWN_POINT:-}"   # x,y,z: the ini's SpawnPoint (every new player spawns there)
KEEP_SAVE="${KNOX_PROBE_KEEP_SAVE:-0}"      # 1: keep the world between runs (no wipe at start or end) and stop the server with `quit`, so it saves
SCAN_FIXES="${KNOX_PROBE_SCAN_FIXES:-0}"    # 1: walls 0i, 0j and 0k (ListIndex, SoundRelevance, NearVehicle .java; needs the jar); redirect: the redirects, stock path
SCAN_VERIFY="${KNOX_PROBE_SCAN_VERIFY:-0}"  # 1: every answer of 0i, 0j and 0k also computed the stock way and compared
NET_ZOMBIE_INDEX="${KNOX_PROBE_NET_ZOMBIE_INDEX:-0}" # 1: wall 0l (NetZombieIndex.java)
LOS_INDEX="${KNOX_PROBE_LOS_INDEX:-0}"      # 1: wall 0m (LosIndex.java)
CHUNK_CACHE="${KNOX_PROBE_CHUNK_CACHE:-0}"  # 1: wall 0n (ChunkCache.java)
FAST_SAVE="${KNOX_PROBE_FAST_SAVE:-0}"      # 1: wall 0o (FastSave.java)
PARALLEL_PACKER="${KNOX_PROBE_PARALLEL_PACKER:-0}" # 1: wall 0p (ParallelPacker.java: Wire Arena + multi-core fan-out)
PARALLEL_PACKER_VERIFY="${KNOX_PROBE_PARALLEL_PACKER_VERIFY:-0}"
PARALLEL_PACKER_THREADS="${KNOX_PROBE_PARALLEL_PACKER_THREADS:-}"
FAST_ZOMBIE_INGEST="${KNOX_PROBE_FAST_ZOMBIE_INGEST:-0}" # 1: wall 0q (FastZombieIngest.java: zero-alloc flags + walkSpeed)
FAST_ZOMBIE_INGEST_VERIFY="${KNOX_PROBE_FAST_ZOMBIE_INGEST_VERIFY:-0}"
ADMISSION="${KNOX_PROBE_ADMISSION:-0}"     # N>0: the admission queue (Admission.java; needs the jar), N joins loading at once; redirect: the redirects, every call to the stock LoginQueue (rust-load-client)
LOGIN_QUEUE="${KNOX_PROBE_LOGIN_QUEUE:-}"  # true/false: the ini's LoginQueueEnabled (the stock queue, one at a time); empty: the default
HEADER_POOL="${KNOX_PROBE_HEADER_POOL:-0}"  # 1: per-thread BitHeader pools (HeaderPool.java; needs the jar); redirect: the same redirects, every call to the stock deques
HANDOFF="${KNOX_PROBE_HANDOFF:-0}"         # 1: Subset view + one-call snapshot reads for the LOS grid and animal filter (needs the jar)
GCLOG="${KNOX_PROBE_GCLOG:-1}"               # JVM GC + safepoint log (<run>/gc.log), read for the slowest ticks
JFR="${KNOX_PROBE_JFR:-0}"                   # 1: Java Flight Recorder (profile settings, 1 ms method sampling) into <run>/server.jfr
REDIRECT="${KNOX_PROBE_REDIRECT:-0}"    # 1: the updateLOS loops get their set through ferric redirect_call (no getObjectList hook)
JDK="${KNOX_PROBE_JDK:-$HOME/knox-acoustics-rebuild/.jdk/home}"   # javac 25 for the redirect jar (read only)
ID_AIM="${KNOX_PROBE_ID_AIM:-0}"       # 1 (test): aim the zombie ID counter at live IDs after warm-up
LOS_VERIFY="${KNOX_PROBE_LOS_VERIFY:-0}"
LOS_HALF="${KNOX_PROBE_LOS_HALF:-49}"
LOS_MARGIN="${KNOX_PROBE_LOS_MARGIN:-16}"
SUFFIX=""; [ "$MERGE" != 1 ] || SUFFIX="-merge"; [ "$PROFILE" != 1 ] || SUFFIX="$SUFFIX-prof"
[ "$LOS_GRID" != 1 ] || SUFFIX="$SUFFIX-grid"; [ "$LOS_VERIFY" != 1 ] || SUFFIX="$SUFFIX-verify"
[ "$LOS_HALF" = 49 ] || SUFFIX="$SUFFIX-half$LOS_HALF"
[ "$ID_GUARD" != 1 ] || SUFFIX="$SUFFIX-idguard"; [ "$ID_AIM" != 1 ] || SUFFIX="$SUFFIX-idaim"
[ "$VEH" != 1 ] || SUFFIX="$SUFFIX-veh"; [ "$VEH_VERIFY" != 1 ] || SUFFIX="$SUFFIX-vehverify"
[ "$VEH_SLACK$VEH_SCALE" = 41 ] || SUFFIX="$SUFFIX-vehctl"
[ "$ANIMAL" != 1 ] || SUFFIX="$SUFFIX-animal"; [ "$ANIMAL_VERIFY" != 1 ] || SUFFIX="$SUFFIX-animalverify"
[ "$ANIMAL_RADIUS/$ANIMAL_MARGIN" = 10/8 ] || SUFFIX="$SUFFIX-animalctl"
[ "$PACKER" != 1 ] || SUFFIX="$SUFFIX-packer"; [ "$PACKER_VERIFY" != 1 ] || SUFFIX="$SUFFIX-packerverify"
[ "$PACKER_SHRINK" = 0 ] || SUFFIX="$SUFFIX-packerctl"
[ "$AUTH" != 1 ] || SUFFIX="$SUFFIX-auth"; [ "$AUTH_VERIFY" != 1 ] || SUFFIX="$SUFFIX-authverify"
[ "$AUTH_SHRINK" = 0 ] || SUFFIX="$SUFFIX-authctl"
[ "$ENTITY" != 1 ] || SUFFIX="$SUFFIX-entity"; [ "$ENTITY_VERIFY" != 1 ] || SUFFIX="$SUFFIX-entityverify"
[ "$ENTITY_CONTROL" != 1 ] || SUFFIX="$SUFFIX-entityctl"; [ "$ENTITY_TIMED" != 1 ] || SUFFIX="$SUFFIX-entitytimed"
[ "$REDIRECT" != 1 ] || SUFFIX="$SUFFIX-redirect"
[ "$HANDOFF" != 1 ] || SUFFIX="$SUFFIX-handoff"
[ "$TICK_HZ" = 10 ] || SUFFIX="$SUFFIX-hz$TICK_HZ"; [ "$TICK_GATE" != 1 ] || SUFFIX="$SUFFIX-gate"
[ "$HEADER_POOL" = 0 ] || SUFFIX="$SUFFIX-hdr$HEADER_POOL"
[ "$SCAN_FIXES" = 0 ] || SUFFIX="$SUFFIX-scan$SCAN_FIXES"; [ "$SCAN_VERIFY" != 1 ] || SUFFIX="$SUFFIX-scanverify"
[ "$NET_ZOMBIE_INDEX" != 1 ] || SUFFIX="$SUFFIX-nzidx"
[ "$LOS_INDEX" != 1 ] || SUFFIX="$SUFFIX-losidx"
[ "$CHUNK_CACHE" != 1 ] || SUFFIX="$SUFFIX-ccache"
[ "$FAST_SAVE" != 1 ] || SUFFIX="$SUFFIX-fsave"
[ "$PARALLEL_PACKER" != 1 ] || SUFFIX="$SUFFIX-ppack"
[ "$FAST_ZOMBIE_INGEST" != 1 ] || SUFFIX="$SUFFIX-fzing"
[ "$JFR" != 1 ] || SUFFIX="$SUFFIX-jfr"
[ -z "$RELAY" ] || SUFFIX="$SUFFIX-relay"
[ -z "$TAG" ] || SUFFIX="$SUFFIX-$TAG"
[ "$CLIENT_KIND" = java ] || SUFFIX="$SUFFIX-$CLIENT_KIND"
[ "$CONN_CAP" = 255 ] || SUFFIX="$SUFFIX-cap$CONN_CAP"
RUN="$SB/probe/${LAYOUT}-${CLIENTS}${SUFFIX}"
# Each run's own mods folder and allow file (2026-11-30). They were the shared sandbox/mods and
# sandbox/mods.allow, filled before the lock wait, so a run that waited could start with another
# run's mods: request 6's W2-stock half loaded one approved hash and no knox-ferric jars.
MODS="$RUN/mods"
SERVER_NAME="knoxmmoprobe"
PORT=27421
WARMUP="${KNOX_PROBE_WARMUP:-900}"   # server ticks before measuring (10 Hz: 90 s for clients to join)
TICKS="${KNOX_PROBE_TICKS:-300}"     # measured server ticks (30 s)
TIMEOUT="${KNOX_PROBE_TIMEOUT:-420}"

fail() { printf '\nMMO PROBE FAILED: %s\n' "$*" >&2; exit 1; }
case "$HEADER_POOL" in 0|1|redirect) ;; *) fail "KNOX_PROBE_HEADER_POOL must be 0, 1 or redirect (got $HEADER_POOL)" ;; esac
case "$SCAN_FIXES" in 0|1|redirect) ;; *) fail "KNOX_PROBE_SCAN_FIXES must be 0, 1 or redirect (got $SCAN_FIXES)" ;; esac
case "$KEEP_SAVE" in 0|1) ;; *) fail "KNOX_PROBE_KEEP_SAVE must be 0 or 1 (got $KEEP_SAVE)" ;; esac
[ -z "$SPAWN_POINT" ] || [[ "$SPAWN_POINT" =~ ^-?[0-9]+,-?[0-9]+,-?[0-9]+$ ]] || fail "KNOX_PROBE_SPAWN_POINT must be x,y,z (got $SPAWN_POINT)"
[[ "$RUST_STOP_AFTER" =~ ^[0-9]+$ ]] || fail "KNOX_PROBE_RUST_STOP_AFTER_S must be whole seconds (got $RUST_STOP_AFTER)"
for req in "$GAME/Java/projectzomboid.jar" "$JRE/bin/java" "$AGENT" "$FERRIC_CLI" "$MOD_DYLIB" \
           "$GAME/Java/libRakNet.dylib" "$GAME/Java/libZNetNoSteam.dylib"; do
    [ -e "$req" ] || fail "missing required artifact: $req"
done

meta() { if [ -e "$1" ]; then stat -f '%m' "$1"; else echo absent; fi; }
REAL_ZOMBOID_BEFORE=$(meta "$HOME/Zomboid")
REAL_ZB_BEFORE=$(meta "$HOME/.zombie_buddy")

mkdir -p "$HOMEDIR/Zomboid/Server" "$FAKEHOME" "$FAKELIB" "$RUN" "$MODS" "$SB/tmp"
cp "$MOD_DYLIB" "$MODS/libknox_ferric.dylib"
# Load a private copy of the agent: the acoustics project rebuilds libferric.dylib in place.
# (Copy then rename, so a file a process still maps is never overwritten.)
cp "$AGENT" "$SB/libferric.dylib.tmp" && mv -f "$SB/libferric.dylib.tmp" "$SB/libferric.dylib"
AGENT="$SB/libferric.dylib"
rm -f "$MODS/knox-ferric-redirect.jar"
if [ "$REDIRECT" = 1 ] || [ "$HANDOFF" = 1 ] || [ "$AUTH" = 1 ] || [ "$ENTITY" = 1 ] || [ "$ENTITY_TIMED" = 1 ] || [ "$TICK_HZ" != 10 ] || [ "$TICK_GATE" = 1 ] || [ "$HEADER_POOL" != 0 ] || [ "$ADMISSION" != 0 ] || [ "$SCAN_FIXES" != 0 ] || [ "$NET_ZOMBIE_INDEX" = 1 ] || [ "$LOS_INDEX" = 1 ] || [ "$CHUNK_CACHE" = 1 ] || [ "$FAST_SAVE" = 1 ] || [ "$PARALLEL_PACKER" = 1 ] || [ "$FAST_ZOMBIE_INGEST" = 1 ] || [ "${KNOX_FERRIC_SAVE_WAKE:-0}" = 1 ] || [ "${KNOX_FERRIC_DOOR_SLOT:-0}" = 1 ]; then
    [ -x "$JDK/bin/javac" ] || fail "KNOX_PROBE_REDIRECT=1 / KNOX_PROBE_HANDOFF=1 / KNOX_PROBE_AUTH_FILTER=1 / KNOX_PROBE_ENTITY_INDEX=1 need javac 25: set KNOX_PROBE_JDK (tried $JDK)"
    rm -rf "$SB/redirect-classes" "$SB/redirect-stubs" && mkdir -p "$SB/redirect-classes" "$SB/redirect-stubs"
    # Compile-only stand-ins for package-private game types (never in the jar; see java/stubs/).
    "$JDK/bin/javac" --release 25 -nowarn -d "$SB/redirect-stubs" "$ROOT"/crates/knox-ferric/java/stubs/zombie/vehicleNetworkSound/server/Connection.java \
        || fail "knox-ferric's compile stubs did not compile"
    "$JDK/bin/javac" --release 25 -nowarn -cp "$SB/redirect-stubs:$GAME/Java/projectzomboid.jar" -d "$SB/redirect-classes" \
        "$ROOT/crates/knox-ferric/java/knox/ferric/ObjectListRedirect.java" \
        "$ROOT/crates/knox-ferric/java/knox/ferric/Subset.java" \
        "$ROOT/crates/knox-ferric/java/knox/ferric/Snapshot.java" \
        "$ROOT/crates/knox-ferric/java/knox/ferric/Lists.java" \
        "$ROOT/crates/knox-ferric/java/knox/ferric/AuthView.java" \
        "$ROOT/crates/knox-ferric/java/knox/ferric/AuthRedirect.java" \
        "$ROOT/crates/knox-ferric/java/knox/ferric/EntityIndex.java" \
        "$ROOT/crates/knox-ferric/java/knox/ferric/TickGate.java" \
        "$ROOT/crates/knox-ferric/java/knox/ferric/HeaderPool.java" \
        "$ROOT/crates/knox-ferric/java/knox/ferric/ListIndex.java" \
        "$ROOT/crates/knox-ferric/java/knox/ferric/SoundRelevance.java" \
        "$ROOT/crates/knox-ferric/java/knox/ferric/NearVehicle.java" \
        "$ROOT/crates/knox-ferric/java/knox/ferric/NetZombieIndex.java" \
        "$ROOT/crates/knox-ferric/java/knox/ferric/LosIndex.java" \
        "$ROOT/crates/knox-ferric/java/knox/ferric/SaveWake.java" "$ROOT/crates/knox-ferric/java/knox/ferric/DoorSlot.java" \
        "$ROOT/crates/knox-ferric/java/knox/ferric/ChunkCache.java" "$ROOT/crates/knox-ferric/java/knox/ferric/FastSave.java" \
        "$ROOT/crates/knox-ferric/java/knox/ferric/ParallelPacker.java" "$ROOT/crates/knox-ferric/java/knox/ferric/FastZombieIngest.java" \
        "$ROOT/crates/knox-ferric/java/knox/ferric/Admission.java" || fail "knox-ferric's Java classes did not compile"
    "$JDK/bin/jar" --create --file "$MODS/knox-ferric-redirect.jar" -C "$SB/redirect-classes" . || fail "redirect jar"
fi
# Other sessions' ferric mods (KNOX_PROBE_EXTRA_MODS=file[:file...], e.g. knox-voice's dylib and
# jar), for this run only: anything else left in the mods folder by an earlier run is removed first.
for f in "$MODS"/*; do
    case "$(basename "$f")" in libknox_ferric.dylib|knox-ferric-redirect.jar) ;; *) rm -f "$f" ;; esac
done
if [ -n "${KNOX_PROBE_EXTRA_MODS:-}" ]; then
    IFS=: read -ra EXTRA_MODS <<< "$KNOX_PROBE_EXTRA_MODS"
    for f in "${EXTRA_MODS[@]}"; do
        [ -f "$f" ] || fail "KNOX_PROBE_EXTRA_MODS: not a file: $f"
        cp "$f" "$MODS/" || fail "could not copy $f"
        echo "  extra mod: $(basename "$f") sha256 $(shasum -a 256 "$f" | cut -c1-16)"
    done
fi
"$FERRIC_CLI" hash "$MODS"/* > "$RUN/mods.allow"
# The load tester asks for RakNet64 / ZNetNoSteam64; the macOS build ships them without "64".
ln -sf "$GAME/Java/libRakNet.dylib" "$FAKELIB/libRakNet64.dylib"
ln -sf "$GAME/Java/libZNetNoSteam.dylib" "$FAKELIB/libZNetNoSteam64.dylib"

# The ini is in the shared home ($HOMEDIR, one for every probe run): written only once the server
# lock is held. Written before the lock wait, a run waiting in line overwrote the ini of the run
# ahead of it, whose server then started with the last writer's SpawnPoint (2026-12-01,
# rust-load-client; knox-voip saw SpawnPoint=0,0,0).
write_ini() {
    cat > "$HOMEDIR/Zomboid/Server/$SERVER_NAME.ini" <<INI
Public=false
Open=true
UPnP=false
PauseEmpty=false
SteamVAC=false
DoLuaChecksum=false
Mods=
WorkshopItems=
Map=Muldraugh, KY
DefaultPort=$PORT
UDPPort=$((PORT + 1))
RCONPort=0
RCONPassword=
MaxPlayers=$MAX_PLAYERS
INI
    [ -z "$SPAWN_POINT" ] || echo "SpawnPoint=$SPAWN_POINT" >> "$HOMEDIR/Zomboid/Server/$SERVER_NAME.ini"
    [ -z "$LOGIN_QUEUE" ] || echo "LoginQueueEnabled=$LOGIN_QUEUE" >> "$HOMEDIR/Zomboid/Server/$SERVER_NAME.ini"
    [ -z "${KNOX_PROBE_LOGIN_QUEUE_TIMEOUT:-}" ] || echo "LoginQueueConnectTimeout=$KNOX_PROBE_LOGIN_QUEUE_TIMEOUT" >> "$HOMEDIR/Zomboid/Server/$SERVER_NAME.ini"
}

# Scenario: one movement per client. town = all within ~40 tiles of central Muldraugh;
# spread = scattered over the map (each player loads its own chunks).
# With a relay the clients talk to it, and it forwards to the server.
CLIENT_PORT="$PORT"; [ -z "$RELAY" ] || CLIENT_PORT="$RELAY_PORT"
python3 - "$CLIENTS" "$LAYOUT" "$CLIENT_PORT" > "$RUN/scenario.json" <<'PY'
import json, random, sys
n, layout, port = int(sys.argv[1]), sys.argv[2], int(sys.argv[3])
random.seed(1234)
moves = []
for i in range(1, n + 1):
    if layout == "town":
        x, y = 10630 + random.randint(-40, 40), 9790 + random.randint(-40, 40)
    else:
        x, y = random.randint(6200, 11800), random.randint(6200, 11800)
    moves.append({"id": i, "motion": "Walk", "type": "Circle", "radius": 12, "spawn": {"x": x, "y": y}})
print(json.dumps({
    "version": "42.22.2",
    "config": {
        "client": {
            "connection": {"serverHost": "127.0.0.1", "serverPort": port, "interval": 1000, "timeout": 60000, "delay": 200},
            "statistics": {"period": 10, "id": 0},
        },
        "player": {"fps": 10, "predict": 1000, "voip": False},
        "movement": {"radius": 12, "motion": {"aim": 4, "sneak": 6, "sneakrun": 10, "walk": 7, "run": 13, "sprint": 19,
                                               "pedestrian": {"min": 5, "max": 10}, "vehicle": {"min": 30, "max": 60}}},
    },
    "movements": moves,
}, indent=1))
PY

SERVER_PID=""
FAKE_PID=""
RELAY_PID=""
MARK_PID=""
LOCK_DIR="$REF_REPO/verify/sandbox/.server-lock"
LOCK_HELD=""
# 1 once this run owns the shared home (has the lock, or no lock is in use): only then does its
# cleanup delete Saves/db/Logs there. A run killed or timed out while waiting in line deleted the
# save of the server running ahead of it (2026-12-01, rust-load-client).
OWNS_HOME=""
. "$ROOT/lock_fair.sh"   # decision 37: waiters are listed, a series yields to them, the poll is 1 s
cleanup() {
    knox_waiter_off
    for pid in $FAKE_PID "$SERVER_PID" $RELAY_PID $MARK_PID; do
        if [ -n "$pid" ] && kill -0 "$pid" 2>/dev/null; then kill -9 "$pid" 2>/dev/null || true; fi
    done
    [ "$KEEP_SAVE" = 1 ] || [ -z "$OWNS_HOME" ] || rm -rf "$HOMEDIR/Zomboid/Saves" "$HOMEDIR/Zomboid/db" "$HOMEDIR/Zomboid/Logs"
    # Other sessions' mods are this run's only: left in $MODS they fail check.sh's takeover step.
    for f in ${EXTRA_MODS[@]+"${EXTRA_MODS[@]}"}; do rm -f "$MODS/$(basename "$f")"; done
    if [ -n "$LOCK_HELD" ]; then
        [ -z "${KNOX_PROBE_PURPOSE_FILE:-}" ] || rm -f "$KNOX_PROBE_PURPOSE_FILE"
        rmdir "$LOCK_DIR" 2>/dev/null || true; LOCK_HELD=""
    fi
}
trap cleanup EXIT
trap 'exit 130' INT TERM HUP
# The conductor's real game client writes the real ~/Zomboid and ~/.zombie_buddy (board 19:05Z).
# While one is up, a line sits in the notes folder's real-client-running.txt (decision 35). If it is
# seen at any time during this run, a change of those two folders is the client's: reported, not
# failed on. This run's own server never uses them (-Duser.home=$HOMEDIR).
REAL_CLIENT_MARK="${KNOX_PROBE_REAL_CLIENT_MARK:-$HOME/Library/Application Support/Claude/side-session-notes/local_2df90d98-e4b5-4dc3-be2a-d3c033f4b20e/real-client-running.txt}"
: > "$RUN/real-client-seen.txt"   # empty: no real client seen yet
mark_look() { [ -s "$REAL_CLIENT_MARK" ] && [ ! -s "$RUN/real-client-seen.txt" ] && { date -u +%H:%M:%SZ; head -1 "$REAL_CLIENT_MARK"; } > "$RUN/real-client-seen.txt"; return 0; }
( while :; do mark_look; sleep 2; done ) &
MARK_PID=$!

if [ -d "$(dirname "$LOCK_DIR")" ]; then
    # KNOX_PROBE_LOCK_YIELD=1 (a series sets it on every run after its first): listed waiters go first.
    [ "${KNOX_PROBE_LOCK_YIELD:-0}" != 1 ] || knox_lock_yield 120
    knox_waiter_on "mmo_probe.sh $(basename "$RUN")"
    waited=0
    until mkdir "$LOCK_DIR" 2>/dev/null; do
        [ $waited -lt "${KNOX_PROBE_LOCK_WAIT_S:-2400}" ] || fail "timed out waiting ${KNOX_PROBE_LOCK_WAIT_S:-2400} s for $LOCK_DIR"
        [ $waited -gt 0 ] || echo "[mmo_probe] waiting for shared server lock ($LOCK_DIR) ..."
        sleep 1; waited=$((waited + 1))
    done
    knox_waiter_off
    [ "$waited" = 0 ] || echo "[mmo_probe] had the lock after ${waited}s"
    LOCK_HELD=1
    # First line "timing <pid> <start> ..." for a run whose timings are reported (the other side
    # holds heavy builds while it is up); verify and counting runs are deliberately slow: "check".
    KIND=timing
    for v in "$LOS_VERIFY" "$VEH_VERIFY" "$ANIMAL_VERIFY" "$PACKER_VERIFY" "$AUTH_VERIFY" "$ENTITY_VERIFY" "$SCAN_VERIFY" "${KNOX_PROBE_COUNT_LOS:-0}"; do [ "$v" != 1 ] || KIND=check; done
    # A run whose times are not reported (a witness or packet-capture run) may say so itself.
    [ "${KNOX_PROBE_KIND:-}" != check ] || KIND=check
    [ -z "${KNOX_PROBE_PURPOSE_FILE:-}" ] || printf '%s %s %s mmo_probe.sh %s\n' "$KIND" "$$" "$(date -u +%H:%M:%SZ)" "$(basename "$RUN")" > "$KNOX_PROBE_PURPOSE_FILE"
fi
OWNS_HOME=1
write_ini   # after the lock (see write_ini)
echo "[mmo_probe] ini $HOMEDIR/Zomboid/Server/$SERVER_NAME.ini: $(grep -E '^(SpawnPoint|LoginQueue|MaxPlayers)' "$HOMEDIR/Zomboid/Server/$SERVER_NAME.ini" | tr '\n' ' ')"
echo "[mmo_probe] agent $(shasum -a 256 "$AGENT" | cut -c1-16)…  mod $(shasum -a 256 "$MOD_DYLIB" | cut -c1-16)…  run $RUN"

LOG="$RUN/server.log"; FLOG="$RUN/ferric.log"; RESULTS="$RUN/knox_ferric.results"; FAKELOG="$RUN/fakeclients.log"
STAMP="$RUN/run.stamp"
rm -f "$LOG" "$FLOG" "$RESULTS" "$FAKELOG" "$STAMP" "$RUN/ps.txt" "$RUN"/fake-*.log "$RUN/gc.log" "$RUN/rust-client.txt" "$RUN"/witness-*.txt
XLOG=(); [ "$GCLOG" != 1 ] || XLOG=("-Xlog:gc,safepoint:file=\"$RUN/gc.log\":time,uptimemillis,tags")
rm -f "$RUN/server.jfr"; [ "$JFR" != 1 ] || XLOG+=("-XX:FlightRecorderOptions=stackdepth=256" "-XX:StartFlightRecording=filename=$RUN/server.jfr,settings=profile,method-profiling=max,dumponexit=true")
[ "$KEEP_SAVE" = 1 ] || rm -rf "$HOMEDIR/Zomboid/Saves" "$HOMEDIR/Zomboid/db"
touch "$STAMP"
FIFO=""
if [ "$KEEP_SAVE" = 1 ]; then
    FIFO="$RUN/console.fifo"; rm -f "$FIFO"; mkfifo "$FIFO"
    exec 3<>"$FIFO"     # the server's console, held open so it never sees end-of-file
fi

(
    [ -z "$FIFO" ] || exec 0<"$FIFO"
    cd "$GAME/Java" && \
    TMPDIR="$SB/tmp" KNOX_FERRIC_RESULTS="$RESULTS" KNOX_FERRIC_WARMUP="$WARMUP" KNOX_FERRIC_TICKS="$TICKS" \
    KNOX_FERRIC_SIM=0 KNOX_FERRIC_TAKEOVER=0 KNOX_FERRIC_MERGE_CELLS="$MERGE" KNOX_FERRIC_PROFILE="$PROFILE" KNOX_FERRIC_COUNT_LOS="${KNOX_PROBE_COUNT_LOS:-0}" \
    KNOX_FERRIC_LOS_GRID="$LOS_GRID" KNOX_FERRIC_LOS_VERIFY="$LOS_VERIFY" KNOX_FERRIC_LOS_HALF="$LOS_HALF" KNOX_FERRIC_LOS_MARGIN="$LOS_MARGIN" \
    KNOX_FERRIC_ID_GUARD="$ID_GUARD" KNOX_FERRIC_ID_AIM="$ID_AIM" \
    KNOX_FERRIC_VEH_FILTER="$VEH" KNOX_FERRIC_VEH_VERIFY="$VEH_VERIFY" KNOX_FERRIC_VEH_SLACK="$VEH_SLACK" KNOX_FERRIC_VEH_REACH_SCALE="$VEH_SCALE" \
    KNOX_FERRIC_ANIMAL_FILTER="$ANIMAL" KNOX_FERRIC_ANIMAL_VERIFY="$ANIMAL_VERIFY" KNOX_FERRIC_ANIMAL_RADIUS="$ANIMAL_RADIUS" KNOX_FERRIC_ANIMAL_MARGIN="$ANIMAL_MARGIN" \
    KNOX_FERRIC_PACKER_FILTER="$PACKER" KNOX_FERRIC_PACKER_VERIFY="$PACKER_VERIFY" KNOX_FERRIC_PACKER_SHRINK="$PACKER_SHRINK" \
    KNOX_FERRIC_AUTH_FILTER="$AUTH" KNOX_FERRIC_AUTH_VERIFY="$AUTH_VERIFY" KNOX_FERRIC_AUTH_SHRINK="$AUTH_SHRINK" \
    KNOX_FERRIC_ENTITY_INDEX="$ENTITY" KNOX_FERRIC_ENTITY_VERIFY="$ENTITY_VERIFY" KNOX_FERRIC_ENTITY_CONTROL="$ENTITY_CONTROL" KNOX_FERRIC_ENTITY_TIMED="$ENTITY_TIMED" \
    KNOX_FERRIC_REDIRECT="$REDIRECT" KNOX_FERRIC_HANDOFF="$HANDOFF" KNOX_FERRIC_TICK_HZ="$TICK_HZ" KNOX_FERRIC_TICK_GATE="$TICK_GATE" KNOX_FERRIC_CONN_CAP="$CONN_CAP" \
    KNOX_FERRIC_ADMISSION="$( [ "$ADMISSION" != 0 ] && [ "$ADMISSION" != redirect ] && echo 1 || echo 0)" KNOX_FERRIC_ADMISSION_SLOTS="$ADMISSION" KNOX_FERRIC_ADMISSION_REDIRECT="$( [ "$ADMISSION" = redirect ] && echo 1 || echo 0)" \
    KNOX_FERRIC_HEADER_POOL="$( [ "$HEADER_POOL" = 1 ] && echo 1 || echo 0)" KNOX_FERRIC_HEADER_POOL_REDIRECT="$( [ "$HEADER_POOL" = redirect ] && echo 1 || echo 0)" \
    KNOX_FERRIC_ZOMBIE_LIST_INDEX="$( [ "$SCAN_FIXES" = 1 ] && echo 1 || echo 0)" KNOX_FERRIC_SOUND_FILTER="$( [ "$SCAN_FIXES" = 1 ] && echo 1 || echo 0)" KNOX_FERRIC_NEAR_VEHICLE="$( [ "$SCAN_FIXES" = 1 ] && echo 1 || echo 0)" \
    KNOX_FERRIC_SCAN_REDIRECT="$( [ "$SCAN_FIXES" = redirect ] && echo 1 || echo 0)" KNOX_FERRIC_ZOMBIE_LIST_VERIFY="$SCAN_VERIFY" KNOX_FERRIC_SOUND_VERIFY="$SCAN_VERIFY" KNOX_FERRIC_NEAR_VEHICLE_VERIFY="$SCAN_VERIFY" \
    KNOX_FERRIC_NET_ZOMBIE_INDEX="$NET_ZOMBIE_INDEX" KNOX_FERRIC_LOS_INDEX="$LOS_INDEX" \
    KNOX_FERRIC_CHUNK_CACHE="$CHUNK_CACHE" KNOX_FERRIC_FAST_SAVE="$FAST_SAVE" \
    KNOX_FERRIC_PARALLEL_PACKER="$PARALLEL_PACKER" KNOX_FERRIC_PARALLEL_PACKER_VERIFY="$PARALLEL_PACKER_VERIFY" KNOX_FERRIC_PARALLEL_PACKER_THREADS="$PARALLEL_PACKER_THREADS" \
    KNOX_FERRIC_FAST_ZOMBIE_INGEST="$FAST_ZOMBIE_INGEST" KNOX_FERRIC_FAST_ZOMBIE_INGEST_VERIFY="$FAST_ZOMBIE_INGEST_VERIFY" \
    exec "$JRE/bin/java" -Duser.home="$HOMEDIR" -Djava.awt.headless=true -Djava.library.path=. \
        --enable-native-access=ALL-UNNAMED --add-exports=java.base/jdk.internal.misc=ALL-UNNAMED \
        -Dzomboid.steam=0 -Dzomboid.znetlog=1 "-Xmx$HEAP" "${GC_FLAGS[@]}" ${XLOG[@]+"${XLOG[@]}"} \
        "-agentpath:$AGENT=mods=$MODS,allow=$RUN/mods.allow,log=$FLOG" \
        -classpath .:projectzomboid.jar \
        zombie.network.GameServer -servername "$SERVER_NAME" -adminpassword "knoxprobe$$"
) > "$LOG" 2>&1 &
SERVER_PID=$!

waited=0
until grep -q 'SERVER STARTED' "$LOG" 2>/dev/null; do
    kill -0 "$SERVER_PID" 2>/dev/null || { tail -30 "$LOG" >&2; fail "GameServer exited before it started"; }
    [ $waited -lt 180 ] || fail "GameServer did not start in 180 s"
    sleep 1; waited=$((waited + 1))
done
echo "[mmo_probe] server started after ${waited}s; connecting $CLIENTS fake clients ($LAYOUT)"
if [ -n "$RELAY" ]; then
    [ -x "$RELAY" ] || fail "KNOX_PROBE_RELAY is not an executable: $RELAY"
    "$RELAY" relay --listen "127.0.0.1:$RELAY_PORT" --forward "127.0.0.1:$PORT" --out "$RUN/capture-fake1.log" \
        --seconds "$RELAY_SECONDS" > "$RUN/relay.log" 2>&1 &
    RELAY_PID=$!
    sleep 1
    kill -0 "$RELAY_PID" 2>/dev/null || fail "relay exited at once (see $RUN/relay.log)"
    echo "[mmo_probe] relay 127.0.0.1:$RELAY_PORT -> 127.0.0.1:$PORT (pid $RELAY_PID), capture $RUN/capture-fake1.log"
fi

# One load-tester process per client: clients in one process share one RakNet peer, which
# connects to a given endpoint only once ("Client connection ... failed: 3"). The Rust load client
# (KNOX_PROBE_CLIENT=rust) runs every client in one process, one UDP socket each, and writes the
# same per-client lines to <run>/fake-<n>.log.
FAKE_PIDS=()
if [ "$CLIENT_KIND" = rust ]; then
    [ -x "$RUST_CLIENT" ] || fail "KNOX_PROBE_RUST_CLIENT is not an executable: $RUST_CLIENT"
    echo "[mmo_probe] rust load client $(shasum -a 256 "$RUST_CLIENT" | cut -c1-16)…"
    # shellcheck disable=SC2086  # RUST_ARGS is a word list on purpose
    STOP_ARGS=(); [ "$RUST_STOP" = 1 ] && { rm -f "$RUN/client-stop"; STOP_ARGS=(--stop-file "$RUN/client-stop"); }
    CLIENT_T0=$(date +%s)
    "$RUST_CLIENT" run --server "127.0.0.1:$CLIENT_PORT" --clients "$CLIENTS" --layout "${RUST_LAYOUT:-$LAYOUT}" --join-ms "${KNOX_PROBE_JOIN_MS:-150}" \
        --seconds "${RUST_SECONDS:-$(( TIMEOUT + 60 ))}" --log-dir "$RUN" ${STOP_ARGS[@]+"${STOP_ARGS[@]}"} $RUST_ARGS > "$RUN/rust-client.txt" 2>&1 &
    FAKE_PIDS+=($!)
    FAKE_PID="${FAKE_PIDS[*]}"
fi
for i in $(seq 1 "$CLIENTS"); do
    [ "$CLIENT_KIND" = java ] || break
    (
        cd "$FAKEHOME" && \
        TMPDIR="$SB/tmp" exec "$JRE/bin/java" -Duser.home="$FAKEHOME" -Djava.awt.headless=true \
            -Djava.library.path="$FAKELIB" --enable-native-access=ALL-UNNAMED -Xms64m -Xmx160m -XX:+UseSerialGC \
            -classpath "$GAME/Java/projectzomboid.jar" \
            zombie.network.FakeClientManager "-scenarios=$RUN/scenario.json" "-id=$i" -loglevel=1
    ) > "$RUN/fake-$i.log" 2>&1 &
    FAKE_PIDS+=($!)
    FAKE_PID="${FAKE_PIDS[*]}"   # published at once, so cleanup sees every client already started
    sleep 0.15
done
FAKE_PID="${FAKE_PIDS[*]}"

elapsed=0
while [ $elapsed -lt "$TIMEOUT" ]; do
    kill -0 "$SERVER_PID" 2>/dev/null || break
    [ -s "$RESULTS" ] && break
    if [ $((elapsed % 15)) -eq 0 ]; then
        ps -o pid=,%cpu=,rss= -p "$SERVER_PID" 2>/dev/null | sed "s/^/t=${elapsed}s server /" >> "$RUN/ps.txt" || true
        fake_rss=0; for pid in $FAKE_PID; do r=$(ps -o rss= -p "$pid" 2>/dev/null || echo 0); fake_rss=$((fake_rss + ${r:-0})); done
        echo "t=${elapsed}s fake total rss_kb=$fake_rss players_in=$(grep -l 'connected as' "$RUN"/fake-*.log 2>/dev/null | wc -l | tr -d ' ')" >> "$RUN/ps.txt"
    fi
    sleep 1; elapsed=$((elapsed + 1))
done
alive=no; kill -0 "$SERVER_PID" 2>/dev/null && alive=yes

if [ "$CLIENT_KIND" = rust ] && [ "$RUST_STOP" = 1 ] && [ -n "$FAKE_PID" ]; then
    while [ $(( $(date +%s) - CLIENT_T0 )) -lt "$RUST_STOP_AFTER" ] && kill -0 "$SERVER_PID" 2>/dev/null && kill -0 $FAKE_PID 2>/dev/null; do sleep 1; done
    echo "[mmo_probe] rust client stop file touched $(( $(date +%s) - CLIENT_T0 )) s after the client started (not before ${RUST_STOP_AFTER} s)"
    touch "$RUN/client-stop"
    w=0; while kill -0 $FAKE_PID 2>/dev/null && [ $w -lt 90 ]; do sleep 1; w=$((w + 1)); done
    echo "[mmo_probe] rust client asked to stop through its stop file: $(kill -0 $FAKE_PID 2>/dev/null && echo "still up after ${w}s, killed" || echo "exited after ${w}s")"
fi
for pid in $FAKE_PID "$SERVER_PID" $RELAY_PID; do
    if [ "$KEEP_SAVE" = 1 ] && [ "$pid" = "$SERVER_PID" ] && kill -0 "$pid" 2>/dev/null; then
        printf 'quit\n' >&3 || true
        w=0; while kill -0 "$pid" 2>/dev/null && [ $w -lt 180 ]; do sleep 1; w=$((w + 1)); done
        echo "[mmo_probe] server asked to quit (KNOX_PROBE_KEEP_SAVE=1): $(kill -0 "$pid" 2>/dev/null && echo "still up after ${w}s, killed" || echo "exited after ${w}s")"
    fi
    kill "$pid" 2>/dev/null || true
    w=0; while kill -0 "$pid" 2>/dev/null && [ $w -lt 20 ]; do sleep 1; w=$((w + 1)); done
    kill -9 "$pid" 2>/dev/null || true
    wait "$pid" 2>/dev/null || true
done
FAKE_PID=""; SERVER_PID=""; RELAY_PID=""
[ "$KEEP_SAVE" = 1 ] || rm -rf "$HOMEDIR/Zomboid/Saves" "$HOMEDIR/Zomboid/db"

touched=$(find "$GAME" -newer "$STAMP" 2>/dev/null | head -5)
[ -z "$touched" ] || fail "files in Steam game folder changed during run: $touched"
kill "$MARK_PID" 2>/dev/null || true; wait "$MARK_PID" 2>/dev/null || true; MARK_PID=""; mark_look
home_changed() {
    if [ -s "$RUN/real-client-seen.txt" ]; then
        echo "[mmo_probe] NOTE: $1 changed while the conductor's real game client was up (real-client-running.txt seen at $(head -1 "$RUN/real-client-seen.txt")); counted as the client's, not this run's (its home is $HOMEDIR)"
    else
        fail "$1 mtime changed!"
    fi
}
[ "$(meta "$HOME/Zomboid")" = "$REAL_ZOMBOID_BEFORE" ] || home_changed "~/Zomboid"
[ "$(meta "$HOME/.zombie_buddy")" = "$REAL_ZB_BEFORE" ] || home_changed "~/.zombie_buddy"

[ "$alive" = yes ] || { tail -40 "$LOG" >&2; fail "GameServer exited during the run"; }
if [ ! -s "$RESULTS" ]; then
    oom=$(grep -c 'OutOfMemoryError' "$LOG" 2>/dev/null || true)
    tail -5 "$LOG" >&2 || true
    fail "no telemetry after ${elapsed}s (server log OutOfMemoryError lines: ${oom:-0}; last ps: $(tail -2 "$RUN/ps.txt" 2>/dev/null | tr '\n' ' '))"
fi

joined=$(grep -l 'connected as' "$RUN"/fake-*.log 2>/dev/null | wc -l | tr -d ' ')
cat "$RUN"/fake-*.log > "$FAKELOG" 2>/dev/null || true
val() { sed -n "s/^$2=//p" "$1"; }
printf 'MMO PROBE | stock PZ 42.22.2 GameServer | clients=%s layout=%s connected=%s | world update median=%s us p99=%s us max=%s us | loop period median=%s us p99=%s us | late ticks (>110 ms)=%s of %s\n' \
    "$CLIENTS" "$LAYOUT" "$joined" \
    "$(val "$RESULTS" server_update_median_us)" "$(val "$RESULTS" server_update_p99_us)" "$(val "$RESULTS" server_update_max_us)" \
    "$(val "$RESULTS" server_period_median_us)" "$(val "$RESULTS" server_period_p99_us)" \
    "$(val "$RESULTS" server_ticks_late_over_110ms)" "$(val "$RESULTS" server_ticks_measured)"
# The server's own count of players in its world over the measured ticks. A server slower than
# 10 Hz takes longer to reach its measured ticks; if the clients have left by then, the numbers
# above are of an empty server (part 4 series 8).
INVALID=""
pmin=$(val "$RESULTS" server_players_measured_min)
if [ -n "$pmin" ] && [ "$pmin" != -1 ]; then
    printf 'MMO PROBE | players in the server world over the measured ticks (GameServer.getPlayerCount): min=%s max=%s last=%s of %s clients\n' \
        "$pmin" "$(val "$RESULTS" server_players_measured_max)" "$(val "$RESULTS" server_players_measured_last)" "$CLIENTS"
    if [ "$pmin" -lt "$CLIENTS" ]; then
        INVALID="the server had $pmin of $CLIENTS players in its world at some measured tick"
        echo "MMO PROBE | INVALID: $INVALID; the tick numbers above are not of a $CLIENTS-player server"
    fi
else
    echo "MMO PROBE | players in the server world over the measured ticks: not read (server_players_read_failed=$(val "$RESULTS" server_players_read_failed))"
fi
if [ "$TICK_HZ" != 10 ]; then
    printf 'MMO PROBE | tick rate %s Hz (setLockFPS calls seen=%s, changed=%s, last argument=%s) | late ticks (> %s us, 110%% of the target period)=%s of %s\n' \
        "$(val "$RESULTS" server_tick_hz)" "$(val "$RESULTS" tick_set_lock_fps_seen)" "$(val "$RESULTS" tick_set_lock_fps_changed)" \
        "$(val "$RESULTS" tick_set_lock_fps_last_arg)" "$(val "$RESULTS" server_late_threshold_us)" "$(val "$RESULTS" server_ticks_late)" "$(val "$RESULTS" server_ticks_measured)"
fi
if [ "$CONN_CAP" != 255 ]; then
    printf 'MMO PROBE | connection cap %s: slot table %s (read: SlotToConnection %s, connectionArray %s, maxConnections %s, vehicle sound array %s, getMaxPlayers %s) | connections added=%s removed=%s, slot differs from the native index=%s, refused (table full)=%s | most at once=%s | highest native index=%s, highest slot=%s\n' \
        "$(val "$RESULTS" conn_cap)" "$(val "$RESULTS" conn_table)" $(val "$RESULTS" conn_seen_slot_array_engine_array_max | tr ',' ' ') "$(val "$RESULTS" conn_seen_vehicle_sound_array)" "$(val "$RESULTS" conn_seen_max_players)" \
        "$(val "$RESULTS" conn_added)" "$(val "$RESULTS" conn_removed)" "$(val "$RESULTS" conn_remapped)" "$(val "$RESULTS" conn_refused)" \
        "$(val "$RESULTS" conn_max_in_use)" "$(val "$RESULTS" conn_max_native_index)" "$(val "$RESULTS" conn_max_slot)"
fi
if [ "$(val "$RESULTS" scan_fixes_installed)" = 1 ]; then
    printf 'MMO PROBE | zombie list index (0i, Java on %s): contains calls=%s stock path=%s | at the remembered position=%s after moving=%s (steps %s) from the start=%s not in the list=%s | verify checked=%s differed=%s\n' \
        "$(val "$RESULTS" zombie_list_index_java_on)" "$(val "$RESULTS" zombie_list_index_calls)" "$(val "$RESULTS" zombie_list_index_stock_path)" \
        "$(val "$RESULTS" zombie_list_index_at_remembered)" "$(val "$RESULTS" zombie_list_index_after_moving)" "$(val "$RESULTS" zombie_list_index_moving_steps)" \
        "$(val "$RESULTS" zombie_list_index_from_start)" "$(val "$RESULTS" zombie_list_index_not_in_list)" \
        "$(val "$RESULTS" zombie_list_index_verify_checked)" "$(val "$RESULTS" zombie_list_index_verify_differed)"
    printf 'MMO PROBE | vehicle sound filter (0j, Java on %s): calls=%s stock path=%s | passes=%s (by a second serve %s) vehicles walked=%s most sounding=%s | verify checked=%s differed=%s%s\n' \
        "$(val "$RESULTS" sound_filter_java_on)" "$(val "$RESULTS" sound_filter_calls)" "$(val "$RESULTS" sound_filter_stock_path)" \
        "$(val "$RESULTS" sound_filter_passes)" "$(val "$RESULTS" sound_filter_passes_by_second_serve)" "$(val "$RESULTS" sound_filter_vehicles_walked)" \
        "$(val "$RESULTS" sound_filter_sounding_max)" "$(val "$RESULTS" sound_filter_verify_checked)" "$(val "$RESULTS" sound_filter_verify_differed)" \
        "$( [ -z "$(val "$RESULTS" scan_fixes_init_failed_at)" ] || echo " | init failed at $(val "$RESULTS" scan_fixes_init_failed_at)")"
    printf 'MMO PROBE | near-vehicle grid (0k, Java on %s): calls=%s stock path=%s | grid builds=%s vehicles asked=%s near=%s | verify checked=%s differed=%s\n' \
        "$(val "$RESULTS" near_vehicle_java_on)" "$(val "$RESULTS" near_vehicle_calls)" "$(val "$RESULTS" near_vehicle_stock_path)" \
        "$(val "$RESULTS" near_vehicle_grid_builds)" "$(val "$RESULTS" near_vehicle_vehicles_asked)" "$(val "$RESULTS" near_vehicle_near)" \
        "$(val "$RESULTS" near_vehicle_verify_checked)" "$(val "$RESULTS" near_vehicle_verify_differed)"
fi
if [ "$(val "$RESULTS" header_pool_installed)" = 1 ]; then
    printf 'MMO PROBE | bit-header pools (asked %s, Java on %s): threads=%s (without stacks %s) | polls: own stack=%s stock deque=%s empty (new header)=%s | offers: kept=%s to the stock deque=%s | calls while off=%s | own-stack share=%s%s\n' \
        "$(val "$RESULTS" header_pool_asked)" "$(val "$RESULTS" header_pool_java_on)" "$(val "$RESULTS" header_pool_threads)" "$(val "$RESULTS" header_pool_threads_without_stacks)" \
        "$(val "$RESULTS" header_pool_polls_own_stack)" "$(val "$RESULTS" header_pool_polls_stock_deque)" "$(val "$RESULTS" header_pool_polls_empty)" \
        "$(val "$RESULTS" header_pool_offers_kept)" "$(val "$RESULTS" header_pool_offers_to_stock_deque)" "$(val "$RESULTS" header_pool_calls_while_off)" \
        "$(val "$RESULTS" header_pool_own_stack_share)" \
        "$( [ -z "$(val "$RESULTS" header_pool_init_failed_at)" ] || echo " | init failed at $(val "$RESULTS" header_pool_init_failed_at)")"
fi
if [ "$(val "$RESULTS" tick_gate_enabled)" = 1 ]; then
    printf 'MMO PROBE | tick gate (%s Hz, period %s ms): tick limiter checks=%s other limiters=%s period sets=%s | AdjustForFramerate calls=%s scaled=%s | world clock over the measured ticks: %s game ms in %s real ms = %s game ms per real s%s\n' \
        "$(val "$RESULTS" tick_gate_hz)" "$(val "$RESULTS" tick_gate_period_ms)" "$(val "$RESULTS" tick_gate_tick_checks)" "$(val "$RESULTS" tick_gate_other_checks)" \
        "$(val "$RESULTS" tick_gate_period_sets)" "$(val "$RESULTS" tick_gate_adjust_calls)" "$(val "$RESULTS" tick_gate_adjust_scaled)" \
        "$(val "$RESULTS" tick_gate_game_ms)" "$(val "$RESULTS" tick_gate_real_ms)" "$(val "$RESULTS" tick_gate_game_ms_per_real_s)" \
        "$( [ -z "$(val "$RESULTS" tick_gate_init_failed_at)" ] || echo " | init failed at $(val "$RESULTS" tick_gate_init_failed_at)")"
fi
# Zombies each fake client knows about at its last report ("Player 0 owns N zombies of M known"),
# split by whether the chunk the client spawned in ("received N chunks around (cx,cy)") lies inside
# the first 64 areas that reached LoadedAreas.add on the last update (<results>.cells): the areas
# the native population manager was told about. Clients that never spawned are listed apart.
python3 - "$RUN" "$RESULTS.cells" <<'PY'
import glob, re, sys, statistics
run, cells_path = sys.argv[1], sys.argv[2]
known, where = {}, {}
for f in glob.glob(run + "/fake-*.log"):
    cid = int(re.search(r"fake-(\d+)\.log$", f).group(1))
    last = None
    for line in open(f, errors="replace"):
        m = re.search(r"owns\s+\d+ zombies of (\d+) known", line)
        if m:
            last = int(m.group(1))
        m = re.search(r"received \d+ chunks around \((\d+),(\d+)\)", line)
        if m:
            where[cid] = (int(m.group(1)), int(m.group(2)))
    known[cid] = 0 if last is None else last
if known:
    k = list(known.values())
    print("MMO PROBE | zombies known per client at last report: min=%d median=%d max=%d | clients knowing 0 zombies=%d of %d"
          % (min(k), statistics.median(k), max(k), sum(1 for v in k if v == 0), len(k)))
sent = []
try:
    for line in open(cells_path):
        p = line.split()
        if p and p[0] == "passed" and int(p[1]) < 64:
            sent.append(tuple(int(v) for v in p[2:6]))
except OSError:
    pass
if sent and known:
    inside = lambda c: any(x <= c[0] < x + w and y <= c[1] < y + h for x, y, w, h in sent)
    rows = {True: [], False: []}
    for cid, kn in known.items():
        if cid in where:
            rows[inside(where[cid])].append(kn)
    for flag, label in ((True, "inside the 64 areas sent"), (False, "outside them (dropped)")):
        v = rows[flag]
        print("MMO PROBE | clients whose spawn chunk is %s: %d, knowing 0 zombies: %d%s"
              % (label, len(v), sum(1 for x in v if x == 0), (", median known %d" % statistics.median(v)) if v else ""))
    print("MMO PROBE | clients with no spawn line: %d" % sum(1 for c in known if c not in where))
PY
printf 'MMO PROBE | popman areas (LoadedAreas.MAX_AREAS=%s): players offered max=%s sent max=%s updates over cap=%s | server cells offered max=%s sent max=%s updates over cap=%s | parity mismatches=%s\n' \
    "$(val "$RESULTS" popman_max_areas)" \
    "$(val "$RESULTS" popman_player_areas_offered_max)" "$(val "$RESULTS" popman_player_areas_sent_max)" "$(val "$RESULTS" popman_player_area_updates_over_cap)" \
    "$(val "$RESULTS" popman_cell_areas_offered_max)" "$(val "$RESULTS" popman_cell_areas_sent_max)" "$(val "$RESULTS" popman_cell_area_updates_over_cap)" \
    "$(val "$RESULTS" popman_area_parity_mismatch)"
printf 'MMO PROBE | knox cell merge enabled=%s: cover areas max=%s last=%s over %s updates (short=%s refused=%s)\n' \
    "$(val "$RESULTS" popman_cell_merge_enabled)" "$(val "$RESULTS" popman_cell_areas_merged_max)" "$(val "$RESULTS" popman_cell_areas_merged_last)" \
    "$(val "$RESULTS" popman_cell_merge_updates)" "$(val "$RESULTS" popman_cell_merge_short_updates)" "$(val "$RESULTS" popman_cell_merge_refused)"
printf 'MMO PROBE | zombie network IDs (16-bit, wrap at 65535): allocated since start=%s, during the %s measured ticks=%s\n' \
    "$(val "$RESULTS" zombie_ids_allocated)" "$(val "$RESULTS" server_ticks_measured)" "$(val "$RESULTS" zombie_ids_allocated_measured)"
if [ "$PROFILE" = 1 ]; then
    echo "MMO PROBE | per-tick inclusive time of stock subsystems (us p50 / p99 / max; calls per tick p50 / p99; ~0.3 us hook cost per call):"
    los=$(val "$RESULTS" los_objects_scanned_per_tick_p50_p99)
    [ -z "$los" ] || echo "MMO PROBE | objects scanned by IsoPlayer.updateLOS per tick (p50,p99): $los; within 20 tiles: $(val "$RESULTS" los_within_20_tiles_total) of $(val "$RESULTS" los_scanned_total) over the measured ticks (KNOX_PROBE_COUNT_LOS=1 hooks every DistanceTo call: do not read timings from this run)"
    sed -n 's/^profile_\(.*\)_us_p50_p99_max=\(.*\)$/\1 \2/p' "$RESULTS" | while read -r name t; do
        c=$(val "$RESULTS" "profile_${name}_calls_p50_p99")
        printf 'MMO PROBE |   %-20s %-28s calls %s\n' "$name" "$t" "$c"
    done
fi
if [ "$(val "$RESULTS" los_grid_enabled)" = 1 ]; then
    printf 'MMO PROBE | LOS grid (half %s + margin %s tiles): updateLOS calls/tick p50,p99=%s | objects handed to the loop/tick=%s of %s in the cell | snapshot rebuilds/tick=%s | hook build us/tick=%s | other getObjectList calls/tick=%s | fallbacks=%s other-thread=%s nested=%s no-window=%s | characters relocated after the snapshot=%s\n' \
        "$(val "$RESULTS" los_grid_half_tiles)" "$(val "$RESULTS" los_grid_margin_tiles)" \
        "$(val "$RESULTS" los_grid_calls_per_tick_p50_p99)" "$(val "$RESULTS" los_grid_kept_per_tick_p50_p99)" "$(val "$RESULTS" los_grid_cell_objects_per_tick_p50_p99)" \
        "$(val "$RESULTS" los_grid_rebuilds_per_tick_p50_p99)" "$(val "$RESULTS" los_grid_hook_us_per_tick_p50_p99)" "$(val "$RESULTS" los_grid_passthrough_per_tick_p50_p99)" \
        "$(val "$RESULTS" los_grid_fallbacks)" "$(val "$RESULTS" los_grid_other_thread)" "$(val "$RESULTS" los_grid_nested)" "$(val "$RESULTS" los_grid_no_window)" \
        "$(val "$RESULTS" los_grid_relocated)"
fi
printf 'MMO PROBE | network IDs (IsoObjectID, all maps): allocations=%s, stock ID still live in its map=%s | guard=%s skipped=%s full=%s errors=%s | aim=%s aimed=%s at tick %s, target %s (%s live) -> zombie allocations after aim=%s, of which the stock counter made onto a live ID=%s\n' \
    "$(val "$RESULTS" id_allocations)" "$(val "$RESULTS" id_stock_live_collisions)" "$(val "$RESULTS" id_guard_enabled)" "$(val "$RESULTS" id_guard_skipped)" \
    "$(val "$RESULTS" id_guard_full)" "$(val "$RESULTS" id_errors)" "$(val "$RESULTS" id_aim_enabled)" "$(val "$RESULTS" id_aimed)" "$(val "$RESULTS" id_aim_tick)" \
    "$(val "$RESULTS" id_aim_target)" "$(val "$RESULTS" id_aim_live_ids)" "$(val "$RESULTS" id_after_aim_zombie_allocations)" "$(val "$RESULTS" id_after_aim_stock_live)"
if [ "$(val "$RESULTS" veh_filter_enabled)" = 1 ]; then
    printf 'MMO PROBE | vehicle filter (reach x%s + %s tiles, largest reach %s): isVehicleBetween calls/tick=%s | vehicles tested/tick=%s of %s (summed over calls) | hook us/tick=%s | hits=%s rebuilds=%s fallbacks=%s no-script=%s\n' \
        "$(val "$RESULTS" veh_reach_scale)" "$(val "$RESULTS" veh_slack_tiles)" "$(val "$RESULTS" veh_max_reach_tiles)" \
        "$(val "$RESULTS" veh_calls_per_tick_p50_p99)" "$(val "$RESULTS" veh_tested_per_tick_p50_p99)" "$(val "$RESULTS" veh_cell_vehicles_per_tick_p50_p99)" \
        "$(val "$RESULTS" veh_hook_us_per_tick_p50_p99)" "$(val "$RESULTS" veh_hits)" "$(val "$RESULTS" veh_rebuilds)" "$(val "$RESULTS" veh_fallbacks)" "$(val "$RESULTS" veh_no_script)"
fi
if [ "$HANDOFF" = 1 ]; then
    printf 'MMO PROBE | hand-off (Subset view, one-call snapshot reads and list fills): enabled=%s | LOS grid=%s animal filter=%s packer=%s | fallbacks=%s | verify: elements compared with the JNI reads=%s, differed=%s\n' \
        "$(val "$RESULTS" handoff_enabled)" "$(val "$RESULTS" handoff_los)" "$(val "$RESULTS" handoff_animal)" "$(val "$RESULTS" handoff_packer)" "$(val "$RESULTS" handoff_fallbacks)" \
        "$(val "$RESULTS" handoff_verify_checked)" "$(val "$RESULTS" handoff_verify_mismatch)"
fi
if [ "$(val "$RESULTS" auth_filter_enabled)" = 1 ]; then
    printf 'MMO PROBE | ownership filter (updateAuth, shrink %s): live=%s after %s probe ticks | zombies/tick p50,p99=%s, filtered=%s | candidate connections/tick=%s vs zombies x connections=%s | hook us/tick=%s | passed=%s resynced=%s switch-option ticks=%s fallbacks=%s other-thread=%s nested=%s thrown=%s\n' \
        "$(val "$RESULTS" auth_shrink_tiles)" "$(val "$RESULTS" auth_proven)" "$(val "$RESULTS" auth_probe_ticks)" \
        "$(val "$RESULTS" auth_zombies_per_tick_p50_p99)" "$(val "$RESULTS" auth_filtered_per_tick_p50_p99)" \
        "$(val "$RESULTS" auth_candidates_per_tick_p50_p99)" "$(val "$RESULTS" auth_stock_conns_per_tick_p50_p99)" "$(val "$RESULTS" auth_hook_us_per_tick_p50_p99)" \
        "$(val "$RESULTS" auth_passed)" "$(val "$RESULTS" auth_resynced)" "$(val "$RESULTS" auth_switch_ticks)" "$(val "$RESULTS" auth_fallbacks)" \
        "$(val "$RESULTS" auth_other_thread)" "$(val "$RESULTS" auth_nested)" "$(val "$RESULTS" auth_thrown)"
    [ "$(val "$RESULTS" auth_verify_enabled)" != 1 ] || printf 'MMO PROBE | ownership verify: players of left-out connections asked the stock getRelevantAndDistance=%s, finite (misses)=%s | players of kept connections finite=%s | candidate lists out of order=%s\n' \
        "$(val "$RESULTS" auth_verify_checked)" "$(val "$RESULTS" auth_verify_missed)" "$(val "$RESULTS" auth_verify_kept_relevant)" "$(val "$RESULTS" auth_verify_bad_order)"
fi
if [ "$(val "$RESULTS" entity_index_timed)" = 1 ]; then
    tt=$(val "$RESULTS" entity_index_timed_ticks); tn=$(val "$RESULTS" entity_index_timed_removals); tu=$(val "$RESULTS" entity_index_timed_total_us)
    printf 'MMO PROBE | entity removal time (index %s): over %s measured ticks, %s removals took %s us in all (%s us a tick on average, %s ns a removal) | slowest tick %s us | slowest removal %s us%s\n' \
        "$( [ "$(val "$RESULTS" entity_index_enabled)" = 1 ] && echo on || echo "off: the stock scan")" "$tt" "$tn" "$tu" \
        "$(awk -v u="$tu" -v t="$tt" 'BEGIN{ if (t > 0) printf "%.1f", u / t; else print "-" }')" \
        "$(awk -v u="$tu" -v n="$tn" 'BEGIN{ if (n > 0) printf "%.0f", u * 1000 / n; else print "-" }')" \
        "$(val "$RESULTS" entity_index_timed_max_tick_us)" "$(val "$RESULTS" entity_index_timed_max_call_us)" \
        "$( [ -z "$(val "$RESULTS" entity_index_init_failed_at)" ] || echo " | init failed at $(val "$RESULTS" entity_index_init_failed_at)")"
fi
if [ "$(val "$RESULTS" entity_index_enabled)" = 1 ]; then
    printf 'MMO PROBE | entity index (ECS removals, verify %s, control %s): live=%s | site calls engine add/remove=%s/%s bucket add/remove=%s/%s | removals indexed=%s stock path=%s | missing=%s stale=%s duplicates=%s | rebuilds=%s (elements %s) | other-thread=%s | largest array=%s | verify checked=%s differed=%s | dropped=%s%s\n' \
        "$(val "$RESULTS" entity_index_verify)" "$(val "$RESULTS" entity_index_control)" "$(val "$RESULTS" entity_index_live)" \
        "$(val "$RESULTS" entity_index_calls_engine_add)" "$(val "$RESULTS" entity_index_calls_engine_remove)" \
        "$(val "$RESULTS" entity_index_calls_bucket_add)" "$(val "$RESULTS" entity_index_calls_bucket_remove)" \
        "$(val "$RESULTS" entity_index_indexed)" "$(val "$RESULTS" entity_index_stock_path)" \
        "$(val "$RESULTS" entity_index_missing)" "$(val "$RESULTS" entity_index_stale)" "$(val "$RESULTS" entity_index_duplicates)" \
        "$(val "$RESULTS" entity_index_rebuilds)" "$(val "$RESULTS" entity_index_rebuilt_elements)" "$(val "$RESULTS" entity_index_other_thread)" \
        "$(val "$RESULTS" entity_index_max_array)" "$(val "$RESULTS" entity_index_verify_checked)" "$(val "$RESULTS" entity_index_verify_differed)" \
        "$(val "$RESULTS" entity_index_dropped)" "$( [ -z "$(val "$RESULTS" entity_index_init_failed_at)" ] || echo " | init failed at $(val "$RESULTS" entity_index_init_failed_at)")"
fi
if [ "$REDIRECT" = 1 ]; then
    printf 'MMO PROBE | redirect (getObjectList call sites in updateLOS): set up=%s failed=%s | calls that took the filtered set=%s, got the stock set=%s\n' \
        "$(val "$RESULTS" redirect_enabled)" "$(val "$RESULTS" redirect_failed)" "$(val "$RESULTS" redirect_taken)" "$(val "$RESULTS" redirect_passed)"
fi
if [ "$(val "$RESULTS" animal_filter_enabled)" = 1 ]; then
    printf 'MMO PROBE | animal filter (zombies within %s + margin %s tiles): IsoAnimal.updateLOS calls/tick p50,p99=%s | objects handed to the loop/tick=%s of %s in the cell | rebuilds/tick=%s | hook us/tick=%s | stock set (lastAlerted unsettled)=%s | spottedChr cleared before/after=%s/%s | chr-not-kept=%s raised-in-loop=%s fallbacks=%s errors=%s other-thread=%s nested=%s\n' \
        "$(val "$RESULTS" animal_radius_tiles)" "$(val "$RESULTS" animal_margin_tiles)" \
        "$(val "$RESULTS" animal_calls_per_tick_p50_p99)" "$(val "$RESULTS" animal_kept_per_tick_p50_p99)" "$(val "$RESULTS" animal_cell_objects_per_tick_p50_p99)" \
        "$(val "$RESULTS" animal_rebuilds_per_tick_p50_p99)" "$(val "$RESULTS" animal_hook_us_per_tick_p50_p99)" "$(val "$RESULTS" animal_unsettled)" \
        "$(val "$RESULTS" animal_pre_cleared)" "$(val "$RESULTS" animal_post_cleared)" "$(val "$RESULTS" animal_chr_not_kept)" "$(val "$RESULTS" animal_raised_in_loop)" \
        "$(val "$RESULTS" animal_fallbacks)" "$(val "$RESULTS" animal_errors)" "$(val "$RESULTS" animal_other_thread)" "$(val "$RESULTS" animal_nested)"
fi
if [ "$(val "$RESULTS" animal_verify_enabled)" = 1 ]; then
    printf 'MMO PROBE | animal verify: dropped zombies checked=%s, eligible within 10 tiles (violations)=%s | kept zombies eligible within 10 tiles=%s | stale snapshots=%s\n' \
        "$(val "$RESULTS" animal_verify_checked)" "$(val "$RESULTS" animal_verify_violations)" "$(val "$RESULTS" animal_verify_kept_near)" "$(val "$RESULTS" animal_verify_stale)"
fi
if [ "$(val "$RESULTS" packer_filter_enabled)" = 1 ]; then
    printf 'MMO PROBE | packer filter (shrink %s): getZombieData calls/tick p50,p99=%s | zombie updates handed to the loop/tick=%s of %s in the list | rebuilds/tick=%s | hook us/tick=%s | fallbacks=%s other-thread=%s nested=%s thrown=%s\n' \
        "$(val "$RESULTS" packer_shrink_tiles)" "$(val "$RESULTS" packer_calls_per_tick_p50_p99)" "$(val "$RESULTS" packer_kept_per_tick_p50_p99)" \
        "$(val "$RESULTS" packer_list_zombies_per_tick_p50_p99)" "$(val "$RESULTS" packer_rebuilds_per_tick_p50_p99)" "$(val "$RESULTS" packer_hook_us_per_tick_p50_p99)" \
        "$(val "$RESULTS" packer_fallbacks)" "$(val "$RESULTS" packer_other_thread)" "$(val "$RESULTS" packer_nested)" "$(val "$RESULTS" packer_thrown)"
fi
if [ "$(val "$RESULTS" packer_verify_enabled)" = 1 ]; then
    printf 'MMO PROBE | packer verify: zombie updates left out and checked=%s, of which stock RelevantTo accepted (violations)=%s | kept and accepted=%s\n' \
        "$(val "$RESULTS" packer_verify_checked)" "$(val "$RESULTS" packer_verify_violations)" "$(val "$RESULTS" packer_verify_kept_relevant)"
fi
# The slowest ticks (1%, at least 3): what grew in them (the bridge compares every per-tick
# series with its own median) and any GC or safepoint pause logged inside them.
if [ -n "$(val "$RESULTS" slow_ticks_count)" ]; then
python3 - "$RESULTS" "$RUN/gc.log" <<'PY'
import re, sys
from datetime import datetime
res, gcpath = sys.argv[1], sys.argv[2]
kv = {}
for line in open(res, errors="replace"):
    if "=" in line:
        k, v = line.rstrip("\n").split("=", 1)
        kv[k] = v
n = int(kv.get("slow_ticks_count", "0"))
events = []  # (unix ms at the line, kind, ms)
try:
    for line in open(gcpath, errors="replace"):
        m = re.match(r"\[(\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d\.\d{3}[+-]\d{4})\]", line)
        if not m:
            continue
        t = datetime.strptime(m.group(1), "%Y-%m-%dT%H:%M:%S.%f%z").timestamp() * 1000.0
        s = re.search(r'Safepoint "([^"]+)".*Total: (\d+) ns', line)
        if s:
            events.append((t, "safepoint " + s.group(1), int(s.group(2)) / 1e6))
            continue
        a = re.search(r"Allocation Stall \(([^)]*)\) ([\d.]+)ms", line)
        if a:
            events.append((t, "allocation stall (%s)" % a.group(1), float(a.group(2))))
            continue
        g = re.search(r"\] (GC\(\d+\) .*)$", line)
        if g:
            events.append((t, g.group(1).strip()[:60], 0.0))
except OSError:
    pass
w = kv.get("slow_window_unix_ms", "0,0").split(",")
w0, w1 = float(w[0]), float(w[1])
inwin = [e for e in events if w0 - 1000 <= e[0] <= w1]
sp = [e for e in inwin if e[1].startswith("safepoint")]
st = [e for e in inwin if e[1].startswith("allocation stall")]
gcs = [e for e in inwin if e[1].startswith("GC(")]
print("MMO PROBE | slowest %d ticks (update median %s us) | over the measured ticks: GC cycles logged=%d, allocation stalls=%d (max %.1f ms), safepoints=%d (longest %.2f ms, total %.1f ms)%s"
      % (n, kv.get("slow_update_median_us", "?"), len(gcs), len(st), max([e[2] for e in st] or [0]), len(sp),
         max([e[2] for e in sp] or [0]), sum(e[2] for e in sp), "" if events else " [no gc.log]"))
for i in range(1, n + 1):
    m = re.match(r"tick (\d+) update_us ([\d.]+) end_unix_ms (\d+)", kv.get("slow_tick_%d" % i, ""))
    if not m:
        continue
    tick, upd, end = int(m.group(1)), float(m.group(2)), float(m.group(3))
    start = end - upd / 1000.0
    inside = [e for e in events if start - 2 <= e[0] <= end + 2 and e[2] > 0]
    pauses = ", ".join("%s %.2f ms" % (e[1], e[2]) for e in sorted(inside, key=lambda e: -e[2])[:3]) or "none logged"
    top = ", ".join("%s %+.1f" % (x.rsplit(":", 1)[0], float(x.rsplit(":", 1)[1])) for x in kv.get("slow_tick_%d_top_excess_us" % i, "").split(",") if ":" in x)
    print("MMO PROBE |   tick %d: update %.1f us | above its median: %s | pauses inside: %s" % (tick, upd, top or "-", pauses))
rows = []
for i in range(1, 11):
    m = re.match(r"(\S+) excess_us (-?[\d.]+) median_us ([\d.]+) slow_mean_us ([\d.]+)", kv.get("slow_excess_%d" % i, ""))
    if m:
        rows.append("%s %+.1f (median %s)" % (m.group(1), float(m.group(2)), m.group(3)))
if rows:
    print("MMO PROBE |   mean excess in the slow ticks (us): " + ", ".join(rows[:8]))
PY
fi
[ -z "$(val "$RESULTS" packer_init_failed_at)" ] || echo "MMO PROBE | packer filter init failed at: $(val "$RESULTS" packer_init_failed_at)"
[ -z "$(val "$RESULTS" animal_init_failed_at)" ] || echo "MMO PROBE | animal filter init failed at: $(val "$RESULTS" animal_init_failed_at)"
if [ "$(val "$RESULTS" veh_verify_enabled)" = 1 ]; then
    printf 'MMO PROBE | vehicle verify: calls compared=%s, stock answered true=%s, filtered answer differed=%s\n' \
        "$(val "$RESULTS" veh_verify_calls)" "$(val "$RESULTS" veh_verify_stock_true)" "$(val "$RESULTS" veh_verify_mismatch)"
fi
f=$(val "$RESULTS" veh_init_failed_at); [ -z "$f" ] || echo "MMO PROBE | vehicle filter turned itself off: could not $f"
f=$(val "$RESULTS" los_grid_init_failed_at); [ -z "$f" ] || echo "MMO PROBE | LOS grid turned itself off: could not $f"
if [ "$(val "$RESULTS" los_verify_enabled)" = 1 ]; then
    printf 'MMO PROBE | LOS verify: left-out objects checked=%s, of which ServerLOS.isCouldSee=true (violations)=%s | kept objects with isCouldSee=true=%s | players with playerIndex!=0: %s calls | snapshot length != live size: %s calls\n' \
        "$(val "$RESULTS" los_verify_left_out_checked)" "$(val "$RESULTS" los_verify_violations)" \
        "$(val "$RESULTS" los_verify_kept_could_see)" "$(val "$RESULTS" los_verify_player_index_nonzero)" "$(val "$RESULTS" los_verify_stale_snapshot)"
fi
tail -2 "$RUN/ps.txt" | sed 's/^/MMO PROBE | last sample: /'
[ -z "$INVALID" ] || exit 3
