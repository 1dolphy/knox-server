#!/bin/bash
# layers.sh — N stock Project Zomboid 42.22.2 dedicated servers ("layers") behind one Knox front
# door (crates/knox-frontdoor), with the Rust load client's players coming in through the door's
# one UDP port. Each server has every Knox fix on, as in the 500-player run (docs/MMO.md, "Rerun
# the 500 run"), and reports its own tick numbers and player count.
#
#   ./layers.sh <servers> <players-per-server>        e.g.  ./layers.sh 2 300
#   KNOX_LAYERS_DIRECT=1 ./layers.sh 1 300             the control: no front door, the load
#                                                      client talks to the one server's own port
#   KNOX_LAYERS_DIRECT=1 ./layers.sh 2 300             the door's control: the same servers, one load
#                                                      client per server on its own port
#   ./layers.sh move                                   can a saved player be copied from one
#                                                      server's save to another's and load there?
#                                                      (docs/FRONTDOOR.md; servers in sandbox/layers/move/)
#   ./layers.sh cross                                  C2: one player moved from server A to B
#                                                      through the door with no disconnect (the
#                                                      door ends RakNet; prepare on B, detach from
#                                                      A, row copy, go)
#   KNOX_LAYERS_CROSS_SWITCH=0 ./layers.sh cross       its control: the same run, no switch
#                                                      (servers in sandbox/layers/cross/)
#
# Ports: the front door 27600; server n (1-based) 27600+2n (and +1 for its UDPPort); move mode
# 27622 and 27624; cross mode: door 27640, servers 27642 and 27644. The cross door's control is
# a Unix socket, sandbox/layers/cross/ctl/door.sock in a mode-700 folder (checklist F4), or UDP
# port 27649 with KNOX_LAYERS_CTL_UDP=1.
# Each server lives in sandbox/layers/<n>/ (home, mods, run logs); the client logs and the
# front door's log go to sandbox/layers/client/ and sandbox/layers/frontdoor.log; the report to
# sandbox/layers/report-<tag>.txt.
#
# Options (environment):
#   KNOX_LAYERS_HEAP=12g          each server's -Xmx (2 x 300 on this 36 GiB machine: 12g; move: 4g)
#   KNOX_LAYERS_WARMUP=2400       server ticks before measuring (the 500 run's)
#   KNOX_LAYERS_TICKS=300         measured ticks
#   KNOX_LAYERS_TIMEOUT=1500      seconds to wait for every server's results
#   KNOX_LAYERS_RULE=least        the front door's pick: least | rr | fixed:N
#   KNOX_LAYERS_DOOR_THREADS=1    the front door's receive threads on its port
#   KNOX_LAYERS_CTL_UDP=0         cross mode: 1 puts the door's control on UDP 127.0.0.1:27649
#                                 (--control-udp) instead of its owner-only Unix socket
#   KNOX_LAYERS_DOOR_BIN=PATH     a front door binary built elsewhere, used as it is (no build)
#   KNOX_LAYERS_DOOR_ARGS=...     more front door flags; e.g. "--poll-threads 0" is the first build's
#                                 blocking thread per client (the default is 2 polling threads)
#   KNOX_LAYERS_JOIN_MS=150       gap between joins
#   KNOX_LAYERS_RSS_LIMIT_GB=28   abort if all of this run's processes together pass this (decimal GB)
#   KNOX_LAYERS_MIN_FREE=65       wait for this much memory free (memory_pressure) before starting
#   KNOX_LAYERS_MOD_DIR=sandbox/layers/pinned-043ddd18   libknox_ferric.dylib + java/ (default:
#                                 layers.sh's own pin of mod 043ddd18, the build the 500 run used;
#                                 PINNED.txt there has the hashes)
#   KNOX_LAYERS_TAG=...           report name suffix
#   KNOX_LAYERS_LOCK_WAIT_S=2400  how long to wait for the shared server lock
#   KNOX_LAYERS_CROSS_WALK_S=40   cross: seconds walked on A in the measured window before the move
#   KNOX_LAYERS_CROSS_AFTER_S=60  cross: seconds the client runs on after it
#   KNOX_LAYERS_CROSS_OVERLAP=1   cross: log in on B while A saves (prepare/go); 0: after the copy
#   KNOX_LAYERS_CROSS_DETACH_NEXT=1  cross: detach right after A's next message to the client (0: at once)
#   KNOX_LAYERS_CROSS_WORLD=shared   cross: A and B start from one world: A generates it with 9
#                                    load clients on a 3x3 grid PREWARM_GRID (100) tiles apart round
#                                    the spawn for PREWARM_S s (60; GRID=0: one standing client), A
#                                    quits and saves, the save is copied to B. separate: two fresh
#                                    worlds (before 17:45Z; the real client then got B's plants and
#                                    vehicles as new: 681 "already an object", vehicle parse errors)
#   KNOX_LAYERS_CROSS_BORDER=1       cross: the walkable border (docs/BORDER.md, step 2): no mover and no
#                                    timed hand-off; the door crosses players itself at the line x =
#                                    KNOX_LAYERS_BORDER_X (7400) from their positions, through the hand-off
#                                    helper (cross-handoff.py --serve). Walkers: KNOX_LAYERS_BORDER_WALKERS
#                                    (24) on circles of KNOX_LAYERS_BORDER_RADIUS (24) through the spawn;
#                                    pacers: KNOX_LAYERS_BORDER_PACERS (12) on 6-tile lines; the border is
#                                    on for KNOX_LAYERS_BORDER_S (180) s. Bands: _PREPARE 6, _CANCEL 10,
#                                    _HYST 3, _DWELL_MS 2000, _KEEP_BOTH 1 (the test arrangement keeping
#                                    online ids in step); KNOX_LAYERS_BORDER_MODE main|out|nohyst names
#                                    the judge (border-judge.py)
#   KNOX_LAYERS_BORDER_REAL=knoxac   the real game client walks across: no load-client walkers; the
#                                    run waits for that player through the door and ends when it leaves
#   KNOX_LAYERS_BORDER_REAL_WATCHERS=0   with _REAL: this many load-client players cross once the
#                                    border is on and stand on B beside the walk (the body check)
#   KNOX_LAYERS_BORDER_MODE=direct   the one-server baseline: the same players join A's own port
#                                    with no door (tools/client-compare.py sets the runs side by side)
#   KNOX_LAYERS_CROSS_CLIENT=load    cross: external = no load client; a real game client joins the
#                                    door itself as KNOX_LAYERS_CROSS_PLAYER (knoxac), the hand-off
#                                    runs 20 + WALK_S s after it is in the world, and the run ends
#                                    when it leaves (JOIN_MAX_S, STAY_MAX_S: the waits for each)
#
# Safety: takes ~/knox-acoustics-rebuild/verify/sandbox/.server-lock for the whole run (purpose
# line "timing <pid> <time> layers.sh ..."; "check" for move), releases it on exit. -Duser.home
# is each server's own sandbox home; ~/Zomboid, ~/.zombie_buddy and the game folder are checked
# unchanged. Kills only the pids it started. Never edits mmo_probe.sh, play-server.sh or
# crates/knox-ferric.

set -euo pipefail
cd "$(dirname "$0")"
ROOT="$PWD"

MODE=layers
if [ "${1:-}" = move ]; then MODE=move; set -- 2 1; fi
if [ "${1:-}" = cross ]; then MODE=cross; set -- 2 1; fi
N="${1:-2}"
M="${2:-300}"
case "$N$M" in ''|*[!0-9]*) echo "usage: $0 <servers> <players-per-server> | $0 move | $0 cross" >&2; exit 2 ;; esac
[ "$N" -ge 1 ] && [ "$N" -le 8 ] && [ "$M" -ge 1 ] && [ "$M" -le 1023 ] || { echo "servers 1..8, players 1..1023" >&2; exit 2; }
DIRECT="${KNOX_LAYERS_DIRECT:-0}"
CLIENTS=$((N * M))
HEAP="${KNOX_LAYERS_HEAP:-12g}"; [ "$MODE" = layers ] || HEAP="${KNOX_LAYERS_HEAP:-4g}"
WARMUP="${KNOX_LAYERS_WARMUP:-2400}"
TICKS="${KNOX_LAYERS_TICKS:-300}"
TIMEOUT="${KNOX_LAYERS_TIMEOUT:-1500}"
RULE="${KNOX_LAYERS_RULE:-least}"
DOOR_THREADS="${KNOX_LAYERS_DOOR_THREADS:-1}"
DOOR_ARGS="${KNOX_LAYERS_DOOR_ARGS:-}"
JOIN_MS="${KNOX_LAYERS_JOIN_MS:-150}"
RSS_LIMIT_KB=$(( ${KNOX_LAYERS_RSS_LIMIT_GB:-28} * 1000000000 / 1024 ))
MIN_FREE="${KNOX_LAYERS_MIN_FREE:-65}"
DOOR_PORT=27600
TAG="${N}x${M}"; [ "$MODE" = layers ] || TAG=$MODE
CROSS_SWITCH="${KNOX_LAYERS_CROSS_SWITCH:-1}"; [ "$MODE" != cross ] || [ "$CROSS_SWITCH" = 1 ] || TAG=cross-control
[ "$MODE" != cross ] || [ "$CROSS_SWITCH" != 1 ] || [ "${KNOX_LAYERS_CROSS_OVERLAP:-1}" = 1 ] || TAG=cross-serial
[ "$MODE" != cross ] || [ "${KNOX_LAYERS_CROSS_CLIENT:-load}" != external ] || TAG="$TAG-real"
[ "$MODE" != cross ] || [ "${KNOX_LAYERS_CROSS_BORDER:-0}" != 1 ] || TAG="cross-border-${KNOX_LAYERS_BORDER_MODE:-main}"
[ "$DIRECT" = 0 ] || TAG="$TAG-direct"; [ -z "$DOOR_ARGS" ] || TAG="$TAG-$(echo "$DOOR_ARGS" | tr -cs 'a-z0-9' '-' | sed 's/^-*//; s/-*$//')"; [ -z "${KNOX_LAYERS_TAG:-}" ] || TAG="$TAG-$KNOX_LAYERS_TAG"

GAME="${KNOX_GAME_CONTENTS:-$HOME/Library/Application Support/Steam/steamapps/common/ProjectZomboid/Project Zomboid.app/Contents}"
JRE="$GAME/PlugIns/jre-aarch64/Contents/Home"
JDK="${KNOX_LAYERS_JDK:-$HOME/knox-acoustics-rebuild/.jdk/home}"   # javac 25 for the knox-ferric jar (read only)
SB="$ROOT/sandbox"
L="$SB/layers"
AGENT_SRC="$SB/pinned-agent-abi4/libferric.dylib"
FERRIC_CLI="$SB/pinned-agent-abi4/ferric"
MOD_DIR="${KNOX_LAYERS_MOD_DIR:-$L/pinned-043ddd18}"
# cross: the knox-ferric build with knox-server's players.db commit (KNOX_FERRIC_PLAYERDB_COMMIT,
# copied from sandbox/play/pinned at 95e14f8d), set on both servers so B's players.db can take
# the moved row while B runs. Other modes keep their pinned build and leave it off.
PLAYERDB_COMMIT=0; SESSION_TICKS=0
SAVE_WAKE=0
# KNOX_LAYERS_BORDER_SLOTS=1 (cross): knox-server's door slot (KNOX_FERRIC_DOOR_SLOT, BORDER.md
# open 1): each server gives a player the slot the door wrote to SLOT_DIR/<hex username>. Needs a
# knox-ferric build with it (KNOX_LAYERS_MOD_DIR).
DOOR_SLOT=0; SLOT_DIR=""
if [ "$MODE" = cross ]; then
    # KNOX_LAYERS_CROSS_SAVE_WAKE=1: knox-server's player-save wake (KNOX_FERRIC_SAVE_WAKE, in
    # pinned-10a08fb6): a departing player is saved at once instead of after up to 500 ms.
    SAVE_WAKE="${KNOX_LAYERS_CROSS_SAVE_WAKE:-0}"
    if [ "$SAVE_WAKE" = 1 ]; then MOD_DIR="${KNOX_LAYERS_MOD_DIR:-$L/pinned-10a08fb6}"; else MOD_DIR="${KNOX_LAYERS_MOD_DIR:-$L/pinned-95e14f8d}"; fi
    PLAYERDB_COMMIT=1
    SESSION_TICKS=6000   # results again at shutdown (knox_ferric.results.exit), with the commit counters
fi
RUST_CLIENT="${KNOX_LAYERS_RUST_CLIENT:-$HOME/knox-loadclient/dist/r4/knox-loadclient}"
# The door is built into its own target directory: a workspace build by another session (no
# `terminate` feature) replaces target/release/knox-frontdoor, and did at 20:04Z, so the border
# control's door started without terminate mode and exited.
DOOR_TARGET="$ROOT/target/knox-frontdoor-terminate"
DOOR_BIN="$DOOR_TARGET/release/knox-frontdoor"
LOCK_DIR="$HOME/knox-acoustics-rebuild/verify/sandbox/.server-lock"
PURPOSE_FILE="${KNOX_LAYERS_PURPOSE_FILE:-$HOME/Library/Application Support/Claude/side-session-notes/local_2df90d98-e4b5-4dc3-be2a-d3c033f4b20e/server-lock-purpose.txt}"
REPORT="$L/report-$TAG.txt"
CL="$L/client"
SDIR="$L"; NAME_PREFIX=knoxlayer; PORT_BASE=$DOOR_PORT     # server n: $SDIR/<n>, knoxlayer<n>, 27600+2n
[ "$MODE" != move ] || { SDIR="$L/move"; NAME_PREFIX=knoxmove; PORT_BASE=27620; }
[ "$MODE" != cross ] || { SDIR="$L/cross"; NAME_PREFIX=knoxcross; PORT_BASE=27640; }   # door 27640, servers 27642/27644, control cross/ctl/door.sock

fail() { printf '\nLAYERS FAILED: %s\n' "$*" >&2; exit 1; }
for req in "$GAME/Java/projectzomboid.jar" "$JRE/bin/java" "$JDK/bin/javac" "$AGENT_SRC" "$FERRIC_CLI" \
           "$MOD_DIR/libknox_ferric.dylib" "$RUST_CLIENT"; do
    [ -e "$req" ] || fail "missing: $req"
done
ls "$MOD_DIR"/java/*.java > /dev/null 2>&1 || fail "no Java sources in $MOD_DIR/java"
case "$RULE" in least|rr|fixed:[0-9]*) ;; *) fail "KNOX_LAYERS_RULE must be least, rr or fixed:N (got $RULE)" ;; esac
port_of() { echo $((PORT_BASE + 2 * $1)); }
for n in $(seq 1 "$N"); do
    p=$(port_of "$n")
    case "$p" in 26261|26262|26273|26274|26281|26282|27421|27422|27441|27442|27500) fail "port $p is another session's" ;; esac
done

meta() { if [ -e "$1" ]; then stat -f '%m' "$1"; else echo absent; fi; }
free_pct() { memory_pressure 2>/dev/null | sed -n 's/.*free percentage: \([0-9]*\)%.*/\1/p'; }
load1() { sysctl -n vm.loadavg | awk '{print int($2)}'; }
REAL_ZOMBOID_BEFORE=$(meta "$HOME/Zomboid")
REAL_ZB_BEFORE=$(meta "$HOME/.zombie_buddy")

SERVER_PIDS=()
DOOR_PID=""
CLIENT_PID=""
KEEP_PIDS=""
LOCK_HELD=""
declare -a CONSOLE   # move mode: server n's console FIFO
stop_pid() {   # TERM, then KILL after 20 s; only pids this script started
    local pid=$1
    [ -n "$pid" ] || return 0
    kill -0 "$pid" 2>/dev/null || return 0
    kill "$pid" 2>/dev/null || true
    local w=0; while kill -0 "$pid" 2>/dev/null && [ $w -lt 20 ]; do sleep 1; w=$((w + 1)); done
    kill -9 "$pid" 2>/dev/null || true
    wait "$pid" 2>/dev/null || true
}
wipe_world() {   # n: the server's save, its account db and its logs
    local H="${SDIR:?}/${1:?}/home/Zomboid"
    rm -rf "${H:?}/Saves" "${H:?}/db" "${H:?}/Logs"
}
cleanup() {
    local rc=$?   # kept, so a failure (set -u, set -e) is not reported as exit 0 after the cleanup
    [ -z "${LOAD_PID:-}" ] || kill "$LOAD_PID" 2>/dev/null || true
    for pid in $CLIENT_PID $KEEP_PIDS; do stop_pid "$pid"; done; CLIENT_PID=""; KEEP_PIDS=""
    stop_pid "$DOOR_PID"; DOOR_PID=""
    for pid in ${SERVER_PIDS[@]+"${SERVER_PIDS[@]}"}; do stop_pid "$pid"; done
    SERVER_PIDS=()
    for n in $(seq 1 "$N"); do wipe_world "$n"; done
    rm -f "$(dirname "$PURPOSE_FILE")/lock-waiters/$$.txt" 2>/dev/null || true
    if [ -n "$LOCK_HELD" ]; then
        rm -f "$PURPOSE_FILE" "$LOCK_DIR/purpose"
        rmdir "$LOCK_DIR" 2>/dev/null || true
        LOCK_HELD=""
    fi
    exit "$rc"
}
trap cleanup EXIT
trap 'exit 130' INT TERM HUP

# The shared server lock, for the whole run.
if [ -d "$(dirname "$LOCK_DIR")" ]; then
    waited=0
    # Lock fairness (the conductor's decision 37, 22:05Z). The lock is a mkdir, so a series that
    # retakes it at once always wins. So: (1) before asking, yield to every live waiter listed in
    # <notes>/lock-waiters/<pid>.txt that is not this script, for at most 120 s (a file whose
    # pid is dead is stale and removed); (2) while waiting, list this script there; (3) ask every
    # second.
    WAITERS="$(dirname "$PURPOSE_FILE")/lock-waiters"; WAIT_FILE="$WAITERS/$$.txt"
    y=0
    while [ $y -lt 120 ]; do
        others=""
        for f in "$WAITERS"/*.txt; do
            [ -f "$f" ] || continue
            wp=$(basename "$f" .txt)
            [ "$wp" != "$$" ] || continue
            case $wp in ''|*[!0-9]*) continue ;; esac
            if kill -0 "$wp" 2>/dev/null; then others="$others $wp"; else rm -f "$f"; fi
        done
        [ -n "$others" ] || break
        [ $y -gt 0 ] || echo "[layers] yielding the server lock to the listed waiters ($others ), at most 120 s"
        sleep 2; y=$((y + 2))
    done
    mkdir -p "$WAITERS" 2>/dev/null || true
    echo "knox-frontdoor: layers.sh $MODE $TAG (pid $$) waiting since $(date -u +%H:%M:%SZ)" > "$WAIT_FILE" 2>/dev/null || true
    until mkdir "$LOCK_DIR" 2>/dev/null; do
        [ $waited -lt "${KNOX_LAYERS_LOCK_WAIT_S:-2400}" ] || { rm -f "$WAIT_FILE"; fail "timed out waiting ${KNOX_LAYERS_LOCK_WAIT_S:-2400} s for $LOCK_DIR"; }
        [ $waited -gt 0 ] || echo "[layers] waiting for the shared server lock ($LOCK_DIR) ..."
        sleep 1; waited=$((waited + 1))
    done
    rm -f "$WAIT_FILE"
    LOCK_HELD=1
    printf '%s %s %s layers.sh %s\n' "$( [ "$MODE" = layers ] && echo timing || echo check)" "$$" "$(date -u +%H:%M:%SZ)" "$TAG" | tee "$LOCK_DIR/purpose" > "$PURPOSE_FILE"
fi

# Gates, as the probe series use: memory free, then the 1-minute load.
waited=0
while [ "$(free_pct)" -lt "$MIN_FREE" ] 2>/dev/null; do
    [ $waited -lt 1800 ] || fail "memory free $(free_pct)% < $MIN_FREE% after 30 min"
    [ $waited -gt 0 ] || echo "[layers] waiting for memory free >= $MIN_FREE% (now $(free_pct)%) ..."
    sleep 15; waited=$((waited + 15))
done
# KNOX_LAYERS_QUIET_S=N, the quiet gate (the conductor, 2026-11-30 16:10Z, for every timing
# cell): before any load of this run's own, wait under the lock until the machine has been
# quiet for N s on end: 1-minute load under 10 and no process above 2 cores (ps %cpu > 200).
# At most KNOX_LAYERS_QUIET_MAX_S (default 1800 s), then the run fails and frees the lock. The
# "quiet:" line it prints is what tools/prio-ab.sh waits for before starting a busy run's loops.
if [ "${KNOX_LAYERS_QUIET_S:-0}" -gt 0 ] 2>/dev/null; then
    q=0; waited=0; QMAX="${KNOX_LAYERS_QUIET_MAX_S:-1800}"
    while [ $q -lt "$KNOX_LAYERS_QUIET_S" ]; do
        top=$(ps -A -o pcpu=,pid=,comm= | sort -rn | head -1)
        if [ "$(load1)" -lt 10 ] && awk -v c="${top%% *}" 'BEGIN{exit !(c + 0 <= 200)}' 2>/dev/null; then
            q=$((q + 5))
        else
            [ $q -eq 0 ] || echo "[layers] $(date -u +%H:%M:%SZ) quiet gate restarted after ${q} s (load $(load1); busiest: $(echo "$top" | cut -c1-120))"
            q=0
        fi
        [ $waited -lt "$QMAX" ] || fail "the machine was not quiet for ${KNOX_LAYERS_QUIET_S} s on end within ${QMAX} s (load $(load1); busiest: $(echo "$top" | cut -c1-120))"
        [ $waited -gt 0 ] || echo "[layers] $(date -u +%H:%M:%SZ) quiet gate: waiting for ${KNOX_LAYERS_QUIET_S} s on end with load < 10 and no process above 2 cores ..."
        sleep 5; waited=$((waited + 5))
    done
    echo "[layers] $(date -u +%H:%M:%SZ) quiet: ${KNOX_LAYERS_QUIET_S} s on end with load < 10 and no process above 2 cores (waited ${waited} s)"
fi
# KNOX_LAYERS_WARM_S=N: a run that brings its own load (a driver's busy loops, started when it
# takes the lock) skips the load gate, which its own loops would hold up, and waits N s under the
# lock with that load on, so every busy run starts warm alike (the conductor, 2026-11-30 10:15Z).
if [ "${KNOX_LAYERS_WARM_S:-0}" -gt 0 ] 2>/dev/null; then
    echo "[layers] $(date -u +%H:%M:%SZ) warm-up: ${KNOX_LAYERS_WARM_S} s under the lock with the driver's load on, no load gate (load $(load1))"
    sleep "$KNOX_LAYERS_WARM_S"
else
    waited=0
    while [ "$(load1)" -ge 10 ]; do
        [ $waited -lt 600 ] || { echo "[layers] load gate given up after 10 min (load $(load1))"; break; }
        sleep 15; waited=$((waited + 15))
    done
fi
echo "[layers] $(date -u +%H:%M:%SZ) start ($MODE): $N server(s) x $M players, $( [ "$DIRECT" = 1 ] && echo "DIRECT (no front door)" || echo "front door 127.0.0.1:$DOOR_PORT rule $RULE"), heap $HEAP | load $(uptime | sed 's/.*averages: //') | memory free $(free_pct)%"

# The front door binary (built here, under the lock, so no one's timing run sees the build).
if [ -n "${KNOX_LAYERS_DOOR_BIN:-}" ]; then
    # A door built elsewhere (a candidate build, tried before it goes into the tree).
    DOOR_BIN="$KNOX_LAYERS_DOOR_BIN"; [ -x "$DOOR_BIN" ] || fail "KNOX_LAYERS_DOOR_BIN $DOOR_BIN is not an executable"
    echo "[layers] the front door: $DOOR_BIN (KNOX_LAYERS_DOOR_BIN, not built here)"
elif [ "$DIRECT" = 0 ] && [ "$MODE" != move ]; then
    # Always through cargo (a no-op when nothing changed), so a change in the load client's
    # RakNet (the `terminate` feature's dependency) is picked up too. The relay path is the
    # same code with or without the feature.
    CARGO_TARGET_DIR="$DOOR_TARGET" cargo build --release --offline -p knox-frontdoor --features terminate --bin knox-frontdoor > "$L/frontdoor-build.txt" 2>&1 || { tail -20 "$L/frontdoor-build.txt" >&2; fail "front door build"; }
fi

# Shared pieces: the agent copy, the pinned knox-ferric mod and its jar.
mkdir -p "$L" "$CL"
cp "$AGENT_SRC" "$L/libferric.dylib.tmp" && mv -f "$L/libferric.dylib.tmp" "$L/libferric.dylib"
AGENT="$L/libferric.dylib"
rm -rf "${L:?}/classes" "${L:?}/stubs" && mkdir -p "$L/classes" "$L/stubs"
# Compile-only stand-ins for package-private game types, when the pinned build has them (never
# put in the jar).
if ls "$MOD_DIR"/stubs/*.java > /dev/null 2>&1; then
    "$JDK/bin/javac" --release 25 -nowarn -d "$L/stubs" "$MOD_DIR"/stubs/*.java || fail "the pinned compile stubs did not compile"
fi
"$JDK/bin/javac" --release 25 -nowarn -cp "$L/stubs:$GAME/Java/projectzomboid.jar" -d "$L/classes" "$MOD_DIR"/java/*.java \
    || fail "knox-ferric's Java classes did not compile"
"$JDK/bin/jar" --create --file "$L/knox-ferric-redirect.jar" -C "$L/classes" . || fail "jar"
MOD_SHA=$(shasum -a 256 "$MOD_DIR/libknox_ferric.dylib" | cut -c1-16)
STAMP="$L/run.stamp"; touch "$STAMP"

start_server() {   # n [keep]: keep = start on the world already saved there
    local n=$1 keep=${2:-} port; port=$(port_of "$n")
    local B="${SDIR:?}/$n" name="$NAME_PREFIX$n"
    local HOMEDIR="$B/home" MODS="$B/mods" RUN="$B/run"
    mkdir -p "$HOMEDIR/Zomboid/Server" "$MODS" "$RUN" "$B/tmp"
    [ -n "$keep" ] || wipe_world "$n"
    if [ -n "$keep" ] && [ -f "$RUN/server.log" ]; then mv -f "$RUN/server.log" "$RUN/server-before-$keep.log"; fi
    rm -f "${RUN:?}/server.log" "${RUN:?}/ferric.log" "${RUN:?}"/knox_ferric.results* "${RUN:?}/gc.log"
    rm -f "${MODS:?}/libknox_ferric.dylib" "${MODS:?}/knox-ferric-redirect.jar"
    cp "$MOD_DIR/libknox_ferric.dylib" "$MODS/libknox_ferric.dylib"
    cp "$L/knox-ferric-redirect.jar" "$MODS/knox-ferric-redirect.jar"
    "$FERRIC_CLI" hash "$MODS"/* > "$B/mods.allow"
    cat > "$HOMEDIR/Zomboid/Server/$name.ini" <<INI
Public=false
Open=true
UPnP=false
PauseEmpty=false
SteamVAC=false
DoLuaChecksum=false
Mods=
WorkshopItems=
Map=Muldraugh, KY
DefaultPort=$port
UDPPort=$((port + 1))
RCONPort=0
RCONPassword=
MaxPlayers=1023
$( [ "$MODE" != cross ] || echo "SpawnPoint=7396,6017,0" )
INI
    # The 500-player run's environment (mmo_probe.sh with every KNOX_PROBE_* fix on, cap 1024,
    # header pools; every verify, control and profile switch at its default, off).
    (
        cd "$GAME/Java" && \
        TMPDIR="$B/tmp" KNOX_FERRIC_RESULTS="$RUN/knox_ferric.results" KNOX_FERRIC_WARMUP="$WARMUP" KNOX_FERRIC_TICKS="$TICKS" \
        KNOX_FERRIC_SIM=0 KNOX_FERRIC_TAKEOVER=0 KNOX_FERRIC_MERGE_CELLS=0 KNOX_FERRIC_PROFILE=0 KNOX_FERRIC_COUNT_LOS=0 \
        KNOX_FERRIC_LOS_GRID=1 KNOX_FERRIC_LOS_VERIFY=0 KNOX_FERRIC_LOS_HALF=49 KNOX_FERRIC_LOS_MARGIN=16 \
        KNOX_FERRIC_ID_GUARD=1 KNOX_FERRIC_ID_AIM=0 \
        KNOX_FERRIC_VEH_FILTER=1 KNOX_FERRIC_VEH_VERIFY=0 KNOX_FERRIC_VEH_SLACK=4 KNOX_FERRIC_VEH_REACH_SCALE=1 \
        KNOX_FERRIC_ANIMAL_FILTER=1 KNOX_FERRIC_ANIMAL_VERIFY=0 KNOX_FERRIC_ANIMAL_RADIUS=10 KNOX_FERRIC_ANIMAL_MARGIN=8 \
        KNOX_FERRIC_PACKER_FILTER=1 KNOX_FERRIC_PACKER_VERIFY=0 KNOX_FERRIC_PACKER_SHRINK=0 \
        KNOX_FERRIC_AUTH_FILTER=1 KNOX_FERRIC_AUTH_VERIFY=0 KNOX_FERRIC_AUTH_SHRINK=0 \
        KNOX_FERRIC_ENTITY_INDEX=1 KNOX_FERRIC_ENTITY_VERIFY=0 KNOX_FERRIC_ENTITY_CONTROL=0 KNOX_FERRIC_ENTITY_TIMED=0 \
        KNOX_FERRIC_REDIRECT=0 KNOX_FERRIC_HANDOFF=1 KNOX_FERRIC_TICK_HZ=10 KNOX_FERRIC_TICK_GATE=0 KNOX_FERRIC_CONN_CAP=1024 \
        KNOX_FERRIC_HEADER_POOL=1 KNOX_FERRIC_HEADER_POOL_REDIRECT=0 \
        KNOX_FERRIC_PLAYERDB_COMMIT="$PLAYERDB_COMMIT" KNOX_FERRIC_SESSION_TICKS="$SESSION_TICKS" KNOX_FERRIC_SAVE_WAKE="$SAVE_WAKE" \
        KNOX_FERRIC_DOOR_SLOT="$DOOR_SLOT" KNOX_FERRIC_DOOR_SLOT_DIR="$SLOT_DIR" \
        exec "$JRE/bin/java" -Duser.home="$HOMEDIR" -Djava.io.tmpdir="$B/tmp" -Djava.awt.headless=true -Djava.library.path=. \
            --enable-native-access=ALL-UNNAMED --add-exports=java.base/jdk.internal.misc=ALL-UNNAMED \
            -Dzomboid.steam=0 -Dzomboid.znetlog=1 "-Xmx$HEAP" -XX:+UseZGC \
            "-Xlog:gc,safepoint:file=\"$RUN/gc.log\":time,uptimemillis,tags" \
            "-agentpath:$AGENT=mods=$MODS,allow=$B/mods.allow,log=$RUN/ferric.log" \
            -classpath .:projectzomboid.jar \
            zombie.network.GameServer -servername "$name" -adminpassword "knoxlayers$$"
    ) < "${CONSOLE[$n]:-/dev/null}" > "$RUN/server.log" 2>&1 &
    SERVER_PIDS[$((n - 1))]=$!
}
wait_started() {   # n
    local n=$1 w=0
    until grep -q 'SERVER STARTED' "$SDIR/$n/run/server.log" 2>/dev/null; do
        kill -0 "${SERVER_PIDS[$((n - 1))]}" 2>/dev/null || { tail -30 "$SDIR/$n/run/server.log" >&2; fail "server $n exited before it started"; }
        [ $w -lt 400 ] || fail "server $n did not start in 400 s"
        sleep 1; w=$((w + 1))
    done
    grep -q "knox-ferric initialized" "$SDIR/$n/run/ferric.log" 2>/dev/null || fail "knox-ferric did not load on server $n"
}
quit_server() {   # n: `quit` on its console (saves the world); wait up to 180 s
    local n=$1; local pid=${SERVER_PIDS[$((n - 1))]} w=0   # n set first: one `local` expands before it assigns
    printf 'quit\n' > "${CONSOLE[$n]}"
    while kill -0 "$pid" 2>/dev/null && [ $w -lt 180 ]; do sleep 1; w=$((w + 1)); done
    if kill -0 "$pid" 2>/dev/null; then echo "[layers] server $n still up ${w}s after quit: killed"; stop_pid "$pid"; else echo "[layers] server $n saved and quit after ${w}s"; fi
    wait "$pid" 2>/dev/null || true
}
check_untouched() {
    local touched; touched=$(find "$GAME" -newer "$STAMP" 2>/dev/null | head -5)
    [ -z "$touched" ] || fail "files in the game folder changed during the run: $touched"
    if [ "$(meta "$HOME/Zomboid")" != "$REAL_ZOMBOID_BEFORE" ]; then
        # The conductor's real-game runs write the real ~/Zomboid (authorised 19:05Z), and stage
        # their files there before they take the server lock (21:47:12Z, during border run 4).
        # This run's servers have their own homes, so a write of ours would be a bug: it fails
        # unless every changed file is plainly the real client's (none carries this run's world
        # or server names) AND that client's script or its marker is there to account for it.
        local changed mark="$(dirname "$PURPOSE_FILE")/real-client-running.txt"
        # (No `| head` and no `grep -q` on a pipe here: either ends the writer with SIGPIPE, and
        # under pipefail that ended the script with 141 after the no-hysteresis run, 22:20Z.)
        changed=$(find "$HOME/Zomboid" -newer "$STAMP" 2>/dev/null | sed -n '1,40p' || true)
        if grep -i "knoxcross\|knoxlayers\|${NAME_PREFIX:-knoxcross}\|/layers/" <<< "$changed" > /dev/null; then
            fail "~/Zomboid changed, and a changed path carries this run's names: $(echo "$changed" | head -5 | tr '\n' ' ')"
        fi
        if [ -s "$mark" ] || pgrep -f 'verify/realgame.sh' > /dev/null 2>&1; then
            echo "[layers] NOTE: ~/Zomboid changed during the run; the real game client's run is up ($( [ -s "$mark" ] && cat "$mark" || echo "verify/realgame.sh is running")). None of the changed paths is this run's: $(echo "$changed" | head -6 | tr '\n' ' ')" | tee -a "${SDIR:-$L}/events.txt"
            REAL_ZOMBOID_BEFORE=$(meta "$HOME/Zomboid")
        else
            fail "~/Zomboid changed, and no real game client run accounts for it: $(echo "$changed" | head -5 | tr '\n' ' ')"
        fi
    fi
    [ "$(meta "$HOME/.zombie_buddy")" = "$REAL_ZB_BEFORE" ] || fail "~/.zombie_buddy changed!"
}

if [ "$MODE" = move ]; then
    # 1. Two fresh servers, A (1) and B (2), each with a console. 2. Player Mover1 plays 60 s on
    # A. 3. Both quit, saving. 4. Mover1's row is copied from A's players.db to B's, its world
    # column set to B's. 5. B restarts on its saved world; Mover1 and Mover2 (never on A: the
    # control) log in. Loaded = B tells Mover1 its character exists, where A saved it.
    command -v sqlite3 > /dev/null || fail "sqlite3 is needed"
    for n in 1 2; do
        mkdir -p "$SDIR/$n"; rm -f "${SDIR:?}/$n/console"; mkfifo "$SDIR/$n/console"; CONSOLE[$n]="$SDIR/$n/console"
    done
    exec 3<>"${CONSOLE[1]}" 4<>"${CONSOLE[2]}"   # held open, so the servers never read end-of-file
    rm -rf "${SDIR:?}/clientA" "${SDIR:?}/clientB"; mkdir -p "$SDIR/clientA" "$SDIR/clientB"
    start_server 1; start_server 2
    wait_started 1; wait_started 2
    echo "[layers] move: A (port $(port_of 1)) and B (port $(port_of 2)) started; Mover1 plays 60 s on A"
    "$RUST_CLIENT" run --server "127.0.0.1:$(port_of 1)" --clients 1 --name-prefix Mover --layout town \
        --seconds 60 --log-dir "$SDIR/clientA" > "$SDIR/clientA/rust-client.txt" 2>&1 || true
    sleep 10
    quit_server 1; quit_server 2
    DB_A=$(find "$SDIR/1/home/Zomboid/Saves" -name players.db | head -1)
    DB_B=$(find "$SDIR/2/home/Zomboid/Saves" -name players.db | head -1)
    [ -n "$DB_A" ] && [ -n "$DB_B" ] || fail "players.db not found (A: ${DB_A:-none}, B: ${DB_B:-none})"
    Q="SELECT world, username, playerIndex, name, round(x,2), round(y,2), round(z,2), worldversion, isDead, length(data) FROM networkPlayers"
    ROW_A=$(sqlite3 -separator ' | ' "$DB_A" "$Q WHERE username='Mover1'")
    [ -n "$ROW_A" ] || fail "no row for Mover1 in A's players.db ($DB_A)"
    WORLD_A=$(sqlite3 "$DB_A" "SELECT world FROM networkPlayers WHERE username='Mover1'")
    WORLD_B="${WORLD_A/${NAME_PREFIX}1/${NAME_PREFIX}2}"
    cp "$DB_A" "$SDIR/players-A.db"; cp "$DB_B" "$SDIR/players-B-before.db"
    sqlite3 "$DB_B" "ATTACH '$DB_A' AS a; INSERT INTO networkPlayers(world,username,steamid,playerIndex,name,x,y,z,worldversion,isDead,splitUsername,data) SELECT '$WORLD_B',username,steamid,playerIndex,name,x,y,z,worldversion,isDead,splitUsername,data FROM a.networkPlayers WHERE username='Mover1';"
    echo "[layers] move: copied Mover1 from A ($WORLD_A) to B ($WORLD_B): $ROW_A"
    start_server 2 1; wait_started 2
    "$RUST_CLIENT" run --server "127.0.0.1:$(port_of 2)" --clients 2 --name-prefix Mover --layout town \
        --seconds 40 --log-dir "$SDIR/clientB" > "$SDIR/clientB/rust-client.txt" 2>&1 || true
    sleep 10
    quit_server 2
    cp "$DB_B" "$SDIR/players-B-after.db"
    check_untouched
    lines() { grep -E 'Creating a character|Character of|connected as' "$1" 2>/dev/null | sed 's/^.*> //' | tr '\n' ';'; }
    {
        echo "LAYERS MOVE | $(date -u +%Y-%m-%dT%H:%M:%SZ) | a saved player copied between two stock PZ 42.22.2 servers' saves (every fix on, mod $MOD_SHA)"
        echo "LAYERS MOVE | A's row after Mover1 played 60 s and A quit: $ROW_A"
        echo "LAYERS MOVE | A's client log (Mover1): $(lines "$SDIR/clientA/fake-1.log")"
        echo "LAYERS MOVE | B's client log, Mover1 (copied): $(lines "$SDIR/clientB/fake-1.log")"
        echo "LAYERS MOVE | B's client log, Mover2 (the control, never on A): $(lines "$SDIR/clientB/fake-2.log")"
        echo "LAYERS MOVE | B's rows after B quit:"; sqlite3 -separator ' | ' "$DB_B" "$Q" | sed 's/^/LAYERS MOVE |   /'
        echo "LAYERS MOVE | B's server log: 'cannot load player data' lines $(grep -c 'cannot load player data' "$SDIR/2/run/server.log" || true), Exception lines $(grep -c Exception "$SDIR/2/run/server.log" || true) (B's first run $(grep -c Exception "$SDIR/2/run/server-before-1.log" || true), A's $(grep -c Exception "$SDIR/1/run/server.log" || true))"
        python3 -I - "$SDIR/players-A.db" "$SDIR/players-B-after.db" <<'PY'
import sqlite3, sys
a = sqlite3.connect(sys.argv[1]).execute("SELECT data FROM networkPlayers WHERE username='Mover1'").fetchone()[0]
b = sqlite3.connect(sys.argv[2]).execute("SELECT data FROM networkPlayers WHERE username='Mover1'").fetchone()[0]
same = sum(1 for x, y in zip(a, b) if x == y)
print("LAYERS MOVE | Mover1's character blob: %d bytes on A, %d on B after B loaded and saved it; %d of the first %d bytes equal" % (len(a), len(b), same, min(len(a), len(b))))
PY
        f1=$(grep -c 'Creating a character' "$SDIR/clientB/fake-1.log" || true)
        c1=$(grep -c 'Character of "Mover1" is at' "$SDIR/clientB/fake-1.log" || true)
        f2=$(grep -c 'Creating a character' "$SDIR/clientB/fake-2.log" || true)
        if [ "${f1:-0}" = 0 ] && [ "${c1:-0}" -ge 1 ] && [ "${f2:-0}" -ge 1 ]; then
            echo "LAYERS MOVE | LOADED: B knew Mover1's character from A's save (no new character); the control Mover2 got a new one"
        else
            echo "LAYERS MOVE | NOT LOADED: Mover1 on B: created=$f1 existing=$c1; control Mover2 created=$f2"
        fi
    } | tee "$REPORT"
    exit 0
fi

if [ "$MODE" = cross ]; then
    # C2: one player moved from server A (1) to server B (2) through the front door with no
    # disconnect. The door ends RakNet (--terminate). Once the player has walked on A for a
    # while: `detach` (the door closes A's session, so A saves the player), the row is copied
    # into B's players.db with B's world name, then `switch` (the door logs in on B with the
    # client's own login packets and moves the client's traffic there). The client's own
    # session with the door is never touched. Control: KNOX_LAYERS_CROSS_SWITCH=0, the same run
    # with the player staying on A. Both servers spawn at the same SpawnPoint.
    command -v sqlite3 > /dev/null || fail "sqlite3 is needed"
    CROSS_DOOR=27640; CTL_PORT=27649
    # The door's control (checklist F4): an owner-only Unix socket in a mode-700 folder, or the
    # opt-in loopback UDP port. $CTL is what ctl() and the hand-off helper are given.
    if [ "${KNOX_LAYERS_CTL_UDP:-0}" = 1 ]; then
        CTL="$CTL_PORT"; CTL_ARGS=(--control-udp "127.0.0.1:$CTL_PORT")
    else
        CTL_DIR="$SDIR/ctl"; rm -rf "${CTL_DIR:?}"; mkdir -p "$SDIR"; mkdir -m 700 "$CTL_DIR"
        CTL="$CTL_DIR/door.sock"; CTL_ARGS=(--control "$CTL"); CTL_PORT=""
    fi
    DOOR_SLOT="${KNOX_LAYERS_BORDER_SLOTS:-0}"; SLOT_ARGS=()
    if [ "$DOOR_SLOT" = 1 ]; then
        SLOT_DIR="$SDIR/slots"; rm -rf "${SLOT_DIR:?}"; mkdir -p "$SLOT_DIR"
        # Slots 0 and 1: the keepers, each with its own online id (0 on A, 4 on B), so a
        # copied message that names the wrong player cannot pass for a keeper's (open 7, run 1 of
        # the sitting: both keepers had id 0, and a copy that moved "player 0" moved A's keeper).
        # B's keeper's slot file is written below, before it joins. Door players from slot 2.
        SLOT_ARGS=(--slot-dir "$SLOT_DIR" --slot-first 2)
    fi
    WALK_S="${KNOX_LAYERS_CROSS_WALK_S:-40}"; AFTER_S="${KNOX_LAYERS_CROSS_AFTER_S:-60}"
    CROSS_OVERLAP="${KNOX_LAYERS_CROSS_OVERLAP:-1}"
    CROSS_DETACH_NEXT="${KNOX_LAYERS_CROSS_DETACH_NEXT:-1}"
    # external: no load-client mover; a real game client joins through the door on its own (the
    # conductor's), as $KNOX_LAYERS_CROSS_PLAYER. The hand-off runs WALK_S after it is in the
    # world, and the run ends when it leaves (at most KNOX_LAYERS_CROSS_STAY_MAX_S).
    CROSS_CLIENT="${KNOX_LAYERS_CROSS_CLIENT:-load}"
    if [ "$CROSS_CLIENT" = external ]; then
        PLAYER="${KNOX_LAYERS_CROSS_PLAYER:-knoxac}"
        JOIN_MAX_S="${KNOX_LAYERS_CROSS_JOIN_MAX_S:-1200}"; STAY_MAX_S="${KNOX_LAYERS_CROSS_STAY_MAX_S:-600}"
    else
        PLAYER=Mover1
    fi
    ctl() {
        python3 -I -c 'import socket, sys
t, cmd = sys.argv[1], " ".join(sys.argv[2:])
if t.isdigit():  # --control-udp
    s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM); s.settimeout(4)
    s.sendto(cmd.encode(), ("127.0.0.1", int(t)))
    out = s.recv(65536).decode()
    while out.endswith("\nmore"):  # a long reply comes in pieces (the door: reply_pieces)
        out = out[:-4] + s.recv(65536).decode()
else:  # the Unix socket: one command per connection, the reply to the end of stream
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM); s.settimeout(4); s.connect(t)
    s.sendall(cmd.encode() + b"\n"); s.shutdown(socket.SHUT_WR); got = []
    while True:
        b = s.recv(65536)
        if not b:
            break
        got.append(b)
    out = b"".join(got).decode(errors="replace")
print(out)' "$CTL" "$@" 2>/dev/null || echo "error no reply from the door"
    }
    stamp() { echo "$(date -u +%H:%M:%SZ) $*"; }
    sq() { sqlite3 -cmd ".timeout 5000" "$@"; }
    for p in $CROSS_DOOR $CTL_PORT $(port_of 1) $(port_of 2); do   # CTL_PORT is empty with the Unix socket
        [ -z "$(lsof -nP -iUDP:"$p" 2>/dev/null | tail -n +2)" ] || fail "UDP port $p is in use"
    done
    rm -rf "${SDIR:?}/client" "${SDIR:?}/warm" "${SDIR:?}/keep"; mkdir -p "$SDIR/client" "$SDIR/warm"; rm -f "$SDIR/frontdoor.log" "$SDIR/events.txt" "$SDIR/trace.tsv" "$SDIR/handoff.vars"
    CROSS_WORLD="${KNOX_LAYERS_CROSS_WORLD:-shared}"; PREWARM_S="${KNOX_LAYERS_CROSS_PREWARM_S:-60}"
    # The warm-up's area: 9 load clients on a 3x3 grid PREWARM_GRID tiles apart round the spawn
    # (each loads about +-52 tiles round itself), so about +-150 tiles for 100. One standing client
    # (PREWARM_GRID=0) covered too little at 17:52Z: the real client's area is wider, and B still
    # re-sent 194 global objects.
    PREWARM_GRID="${KNOX_LAYERS_CROSS_PREWARM_GRID:-100}"
    PREWARM_CLIENT="${KNOX_LAYERS_CROSS_PREWARM_CLIENT:-$HOME/knox-loadclient/dist/r9/knox-loadclient}"
    WA="$SDIR/1/home/Zomboid/Saves/Multiplayer/${NAME_PREFIX}1"; WB="$SDIR/2/home/Zomboid/Saves/Multiplayer/${NAME_PREFIX}2"
    if [ "$CROSS_WORLD" = shared ] && [ -n "${KNOX_LAYERS_CROSS_WORLD_FROM:-}" ]; then
        # A world kept by an earlier run (KNOX_LAYERS_CROSS_WORLD_KEEP), so two runs start from
        # the very same save: the same zombies in the same places.
        WF="$KNOX_LAYERS_CROSS_WORLD_FROM"
        [ -f "$WF/vehicles.db" ] && [ -f "$WF/gos_farming.bin" ] || fail "no kept world in $WF"
        wipe_world 1; wipe_world 2; mkdir -p "$(dirname "$WA")" "$(dirname "$WB")"
        cp -R "$WF" "$WA"; cp -R "$WF" "$WB"
        stamp "one world: the kept save $WF ($(du -sh "$WF" | cut -f1)) copied to A and B" | tee -a "$SDIR/events.txt"
        start_server 1 warm; start_server 2 warm
    elif [ "$CROSS_WORLD" = shared ]; then
        # One world for both: the stock server makes a plant's or trough's global object, and
        # sends it to clients as new, only when it first loads a square that has none in its
        # store (media/lua/server/Map/SGlobalObjectSystem.lua, loadIsoObject). Two fresh worlds
        # each did that for the same squares; one world, generated once, does it once, before
        # anyone plays. Vehicles are then the same on both, with the same ids.
        mkdir -p "$SDIR/1"; rm -f "$SDIR/1/console"; mkfifo "$SDIR/1/console"; CONSOLE[1]="$SDIR/1/console"
        exec 3<>"${CONSOLE[1]}"   # held open, so A never reads end-of-file
        start_server 1; wait_started 1
        if [ "$PREWARM_GRID" -gt 0 ]; then
            g=$PREWARM_GRID; AT=""
            for dy in -$g 0 $g; do for dx in -$g 0 $g; do AT="$AT${AT:+;}$((7396 + dx)),$((6017 + dy))"; done; done
            "$PREWARM_CLIENT" run --server "127.0.0.1:$(port_of 1)" --clients 9 --name-prefix Warm --at "$AT" --speed 8 \
                --seconds "$PREWARM_S" --log-dir "$SDIR/warm" > "$SDIR/warm/rust-client.txt" 2>&1 &
            WARM_PID=$!
            # KNOX_LAYERS_CROSS_HORDE=N: zombies in view for the real client (decision 22). A's
            # console spawns N next to Warm5 (the grid's centre, the spawn) before the copy, so the
            # same zombies are in A's and B's save.
            # Spawned 2 s before the warm-up's players leave, KNOX_LAYERS_CROSS_HORDE_AT (dx,dy;
            # default 15,0) tiles from the spawn, so they are saved there and not walked to the
            # spawn after the warm-up players (the real client stands 150 s in the kitchen).
            if [ "${KNOX_LAYERS_CROSS_HORDE:-0}" -gt 0 ]; then
                sleep $((PREWARM_S > 10 ? PREWARM_S - 2 : 1))
                HAT="${KNOX_LAYERS_CROSS_HORDE_AT:-15,0}"; HX=$((7396 + ${HAT%,*})); HY=$((6017 + ${HAT#*,}))
                printf 'createhorde2 -count %s -radius 2 -x %s -y %s -z 0\n' "$KNOX_LAYERS_CROSS_HORDE" "$HX" "$HY" > "${CONSOLE[1]}"
                sleep 2
                stamp "horde: $KNOX_LAYERS_CROSS_HORDE zombies asked for at $HX,$HY (${HAT} from the spawn); A's log: $(grep -o 'created a horde of [0-9]* zombies near [0-9.,]*\|Horde spawned\.' "$SDIR/1/run/server.log" 2>/dev/null | tail -1)" | tee -a "$SDIR/events.txt"
            fi
            wait "$WARM_PID" || true
        else
            "$RUST_CLIENT" run --server "127.0.0.1:$(port_of 1)" --clients 1 --name-prefix Warm --path still \
                --seconds "$PREWARM_S" --log-dir "$SDIR/warm" > "$SDIR/warm/rust-client.txt" 2>&1 || true
        fi
        sleep 5
        quit_server 1
        [ -f "$WA/gos_farming.bin" ] && [ -f "$WA/vehicles.db" ] || fail "A's generated world is missing gos_farming.bin or vehicles.db ($WA)"
        if [ -n "${KNOX_LAYERS_CROSS_WORLD_KEEP:-}" ]; then
            rm -rf "${KNOX_LAYERS_CROSS_WORLD_KEEP:?}"; mkdir -p "$(dirname "$KNOX_LAYERS_CROSS_WORLD_KEEP")"
            cp -R "$WA" "$KNOX_LAYERS_CROSS_WORLD_KEEP"
            stamp "the generated world is kept in $KNOX_LAYERS_CROSS_WORLD_KEEP" | tee -a "$SDIR/events.txt"
        fi
        wipe_world 2; mkdir -p "$(dirname "$WB")"; cp -R "$WA" "$WB"
        stamp "one world: A generated the spawn area ($( [ "$PREWARM_GRID" -gt 0 ] && echo "9 load clients on a 3x3 grid ${PREWARM_GRID} tiles apart" || echo "Warm1 standing"), ${PREWARM_S} s: $(grep -o 'reached_world=[0-9]*' "$SDIR/warm/rust-client.txt" | tail -1), $(grep -o 'chunks_received=[0-9]*' "$SDIR/warm/rust-client.txt" | tail -1)), quit and saved; copied to B ($(du -sh "$WA" | cut -f1), gos_farming.bin $(stat -f %z "$WA/gos_farming.bin") B, vehicles $(sqlite3 "$WA/vehicles.db" 'SELECT count(*) FROM vehicles' 2>/dev/null || echo ?))" | tee -a "$SDIR/events.txt"
        start_server 1 warm; start_server 2 warm
    else
        start_server 1; start_server 2
    fi
    wait_started 1; wait_started 2
    # KNOX_LAYERS_CROSS_KEEPERS=1: one load-client player stands at the spawn on A and one on B
    # (straight to each server, not through the door) for the whole run, so B holds the crossing
    # area in memory before the switch (18:05Z: B took 361 ms on PlayerConnect, idle until then).
    # Both join first, so the crossing player gets the same slot on both. With door slots
    # (KNOX_LAYERS_BORDER_SLOTS=1) B's keeper is given slot 1, online id 4, so no two players in
    # the cluster share an id; A's keeper takes the stock lowest, slot 0.
    if [ "${KNOX_LAYERS_CROSS_KEEPERS:-0}" = 1 ]; then
        mkdir -p "$SDIR/keep"
        if [ "$DOOR_SLOT" = 1 ]; then
            printf '1\n' > "$SLOT_DIR/$(printf 'Keep2-1' | od -An -tx1 | tr -d ' \n')"
        fi
        for n in 1 2; do
            "$PREWARM_CLIENT" run --server "127.0.0.1:$(port_of "$n")" --clients 1 --name-prefix "Keep$n-" --path still \
                --seconds 3600 --log-dir "$SDIR/keep/$n" > "$SDIR/keep/rust-client-$n.txt" 2>&1 &
            KEEP_PIDS="$KEEP_PIDS $!"
        done
        w=0; until [ "$(grep -l 'Character of' "$SDIR"/keep/*/fake-1.log 2>/dev/null | wc -l | tr -d ' ')" = 2 ]; do
            sleep 1; w=$((w + 1)); [ $w -lt 120 ] || fail "the keepers were not both in the world after 120 s"
        done
        stamp "keepers: one load-client player standing at the spawn on A and on B, in the world after $w s" | tee -a "$SDIR/events.txt"
    fi
    CROSS_BORDER="${KNOX_LAYERS_CROSS_BORDER:-0}"; BORDER_ARGS=""; HELPER_PORT=27648
    if [ "$CROSS_BORDER" = 1 ]; then
        BX="${KNOX_LAYERS_BORDER_X:-7400}"; BHYST="${KNOX_LAYERS_BORDER_HYST:-3}"; BDWELL="${KNOX_LAYERS_BORDER_DWELL_MS:-2000}"
        BPREP="${KNOX_LAYERS_BORDER_PREPARE:-6}"; BCANCEL="${KNOX_LAYERS_BORDER_CANCEL:-10}"; BKEEP="${KNOX_LAYERS_BORDER_KEEP_BOTH:-1}"
        BORDER_ARGS="--border $BX --border-helper 127.0.0.1:$HELPER_PORT --border-prepare $BPREP --border-cancel $BCANCEL --border-hyst $BHYST --border-dwell-ms $BDWELL"
        # (An assignment takes the status of its last $(...), so a failed test there ends the
        # script under set -e with no message: 20:44Z and 21:22Z, keep-both off.)
        if [ "$BKEEP" = 1 ]; then BORDER_ARGS="$BORDER_ARGS --border-keep-both"; fi
        # KNOX_LAYERS_BORDER_MIRROR=0: players across the line stay invisible (the control for
        # docs/BORDER.md open 7; the door's mirror is on by default).
        if [ "${KNOX_LAYERS_BORDER_MIRROR:-1}" = 0 ]; then BORDER_ARGS="$BORDER_ARGS --border-no-mirror"; fi
        [ -z "$(lsof -nP -iUDP:"$HELPER_PORT" 2>/dev/null | tail -n +2)" ] || fail "UDP port $HELPER_PORT is in use"
    fi
    # shellcheck disable=SC2086  # BORDER_ARGS and DOOR_ARGS are word lists on purpose
    "$DOOR_BIN" --listen "127.0.0.1:$CROSS_DOOR" --backend "127.0.0.1:$(port_of 1)" --backend "127.0.0.1:$(port_of 2)" \
        --rule fixed:0 --terminate "${CTL_ARGS[@]}" --report-s 10 --trace "$SDIR/trace.tsv" $BORDER_ARGS ${SLOT_ARGS[@]+"${SLOT_ARGS[@]}"} $DOOR_ARGS \
        $([ "${KNOX_LAYERS_CROSS_FORGET_ZOMBIES:-0}" = 1 ] && echo --switch-forget-zombies) > "$SDIR/frontdoor.log" 2>&1 &
    DOOR_PID=$!
    sleep 1; kill -0 "$DOOR_PID" 2>/dev/null || { cat "$SDIR/frontdoor.log" >&2; fail "the front door exited at once"; }
    if [ "$CROSS_BORDER" = 1 ]; then
        # The walkable border (docs/BORDER.md, step 2). Every player joins A through the door;
        # once all are in, `border on`: the door holds a login for each on B (in online-id order
        # with KEEP_BOTH), and crosses a player when it is HYST tiles past the line, through the
        # helper (snapshot, detach-next, A's save, the row copied, go). Walkers circle through the
        # spawn and cross both ways; pacers walk 6-tile lines at the spawn, inside the hysteresis.
        # KNOX_LAYERS_BORDER_REAL=<username>: the real game client walks across (decision 26's last
        # step). No load-client walkers or pacers by default; the run waits for that player to
        # join through the door, turns the border on, and ends when the player has left (or
        # after KNOX_LAYERS_BORDER_STAY_MAX_S).
        # KNOX_LAYERS_BORDER_PARTY=<n>: parties of n players cross together (the conductor's 6.B
        # check: a group walking across within a second or two). The border goes on first; then
        # KNOX_LAYERS_BORDER_PARTY_WAVES (default 3) waves, KNOX_LAYERS_BORDER_PARTY_GAP_S (20)
        # apart, each n new players from the spawn (3.5 tiles west of the line) straight to
        # x = line + 12, side by side on y = 6013.., at the walkers' speed. Wave k is a load-client
        # process of n*k clients whose first n*(k-1) draw the earlier waves' guids and are refused
        # by design. No walkers or pacers by default.
        BPARTY="${KNOX_LAYERS_BORDER_PARTY:-0}"; BWAVES="${KNOX_LAYERS_BORDER_PARTY_WAVES:-3}"; BPGAP="${KNOX_LAYERS_BORDER_PARTY_GAP_S:-20}"
        BREAL="${KNOX_LAYERS_BORDER_REAL:-}"; BDEF_W=24; BDEF_P=12
        # KNOX_LAYERS_BORDER_FLOOR2=1: floor 2 (docs/BORDER.md, open 7), held items, clothes and
        # walk animations across the line, with the load client r15 or later
        # (KNOX_LAYERS_CROSS_PREWARM_CLIENT). Once the border is on, three processes, each with
        # --rx-log: 2 actors (F2Act, dressed, equip every 2 s, clothes every 3 s, walk states,
        # stop-go 2:2) walk slowly from the spawn across the line to x = BX+40 and act on B; 2
        # observers (F2Obs) stand on A at x = BX-4; 1 control (F2Ctl) stands on B at x = BX+20,
        # beside the actors' walk. For KNOX_LAYERS_BORDER_FLOOR2_S (default 110) s; then the
        # judge (r15's floor2_judge.py) by the caller. No walkers or pacers by default.
        BF2="${KNOX_LAYERS_BORDER_FLOOR2:-0}"
        if [ -n "$BREAL" ] || [ "$BPARTY" -gt 0 ] || [ "$BF2" = 1 ]; then BDEF_W=0; BDEF_P=0; fi
        BW="${KNOX_LAYERS_BORDER_WALKERS:-$BDEF_W}"; BR="${KNOX_LAYERS_BORDER_RADIUS:-24}"; BSPEED="${KNOX_LAYERS_BORDER_SPEED:-6}"
        BUPD="${KNOX_LAYERS_BORDER_UPDATE_MS:-250}"; BP="${KNOX_LAYERS_BORDER_PACERS:-$BDEF_P}"; BS="${KNOX_LAYERS_BORDER_S:-180}"
        BMODE="${KNOX_LAYERS_BORDER_MODE:-main}"
        # BMODE=direct (the one-server baseline for NOTE-frontdoor-vs-one-server.md): the same
        # walkers and pacers join A's own port, with no door between; the border stays off.
        BTARGET="127.0.0.1:$CROSS_DOOR"; BVIA="through the door"
        if [ "$BMODE" = direct ]; then BTARGET="127.0.0.1:$(port_of 1)"; BVIA="straight to A's port, no door"; fi
        # How many of a client folder's players are in the world: the door's count, or the
        # clients' own logs when they do not go through the door.
        in_world() { if [ "$BMODE" = direct ]; then grep -l 'Character of' "$SDIR"/client/walk/fake-*.log "$SDIR"/client/pace/fake-*.log 2>/dev/null | wc -l | tr -d ' '; else ctl players | grep -c 'online_id [0-9]'; fi; }
        # CPU seconds a process has used so far (ps prints [[dd-]hh:]mm:ss.cc).
        cpu_s() { ps -o cputime= -p "$1" 2>/dev/null | awk '{n = split($1, a, /[-:]/); s = 0; for (i = 1; i <= n; i++) s = s * 60 + a[i]; printf "%.2f", s}'; }
        DB_A=$(find "$SDIR/1/home/Zomboid/Saves" -name players.db 2>/dev/null | head -1 || true)
        DB_B=$(find "$SDIR/2/home/Zomboid/Saves" -name players.db 2>/dev/null | head -1 || true)
        [ -n "$DB_A" ] && [ -n "$DB_B" ] || fail "players.db not found (A: ${DB_A:-none}, B: ${DB_B:-none})"
        rm -f "$SDIR/handoff.log" "$SDIR/players-end.txt" "$SDIR/border.svg"
        python3 -I "$ROOT/crates/knox-frontdoor/tools/cross-handoff.py" --serve "$HELPER_PORT" --ctl "$CTL" \
            --db "0=$DB_A" --db "1=$DB_B" --world "0=${NAME_PREFIX}1" --world "1=${NAME_PREFIX}2" --log "$SDIR/handoff.log" > "$SDIR/helper.txt" 2>&1 &
        HELPER_PID=$!; KEEP_PIDS="$KEEP_PIDS $HELPER_PID"
        sleep 0.5; kill -0 "$HELPER_PID" 2>/dev/null || { cat "$SDIR/helper.txt" >&2; fail "the hand-off helper exited at once"; }
        STOPF="$SDIR/client/stop"; rm -f "$STOPF"; mkdir -p "$SDIR/client/walk" "$SDIR/client/pace"
        WALK_PID=""; PACE_PID=""
        if [ "$BW" -gt 0 ]; then
            "$PREWARM_CLIENT" run --server "$BTARGET" --clients "$BW" --name-prefix Walk --path circle --radius "$BR" \
                --speed "$BSPEED" --update-ms "$BUPD" --seconds $((BS + 900)) --stop-file "$STOPF" --log-dir "$SDIR/client/walk" > "$SDIR/client/walk.txt" 2>&1 &
            WALK_PID=$!; KEEP_PIDS="$KEEP_PIDS $WALK_PID"
            w=0; until [ "$(in_world)" -ge "$BW" ]; do
                sleep 1; w=$((w + 1)); [ $w -lt 240 ] || fail "the $BW walkers were not all in the world ($BVIA) after 240 s"
            done
            stamp "$BW walkers (circles of $BR tiles through the spawn, $BSPEED tiles/s, an update every $BUPD ms) in the world on A $BVIA after $w s" | tee -a "$SDIR/events.txt"
        fi
        if [ "$BP" -gt 0 ]; then
            # The load client seeds its generator alike in every process, so this process's first
            # BW clients draw the walkers' RakNet guids and the door refuses them ("already
            # connected"); Pace<BW+1>..Pace<BW+BP> join, on their own directions (border-plan-view.py
            # --clients 36: 30, 33 and 35 head east and pass the line by 0.8-2.5 tiles, never 3).
            "$PREWARM_CLIENT" run --server "$BTARGET" --clients $((BW + BP)) --name-prefix Pace --path line --radius "${KNOX_LAYERS_BORDER_PACE_LEN:-6}" \
                --speed "$BSPEED" --update-ms "$BUPD" --seconds $((BS + 900)) --stop-file "$STOPF" --log-dir "$SDIR/client/pace" > "$SDIR/client/pace.txt" 2>&1 &
            PACE_PID=$!; KEEP_PIDS="$KEEP_PIDS $PACE_PID"
            w=0; until [ "$(in_world)" -ge $((BW + BP)) ]; do
                sleep 1; w=$((w + 1)); [ $w -lt 240 ] || fail "the $BP pacers were not all in the world ($BVIA) after 240 s"
            done
            stamp "$BP pacers (Pace$((BW + 1))..Pace$((BW + BP)), ${KNOX_LAYERS_BORDER_PACE_LEN:-6}-tile lines from the spawn; Pace1..Pace$BW refused by design) in the world on A $BVIA after $w s" | tee -a "$SDIR/events.txt"
        fi
        # Players in a server's world so far: its log's CreatePlayerPacket lines (one per entry).
        entered() { grep -c 'CreatePlayerPacket.processServer' "$SDIR/$1/run/server.log" 2>/dev/null || true; }
        if [ -n "$BREAL" ] && [ "$BMODE" = direct ]; then
            # The stock way of changing server, as the status quo: the real client joins A's own
            # port, leaves to the main menu and joins B's own port (its test driver does that, not
            # this script). No door between; the window lasts until the player is in B's world.
            JOIN_MAX_S="${KNOX_LAYERS_BORDER_JOIN_MAX_S:-1200}"; STAY_MAX_S="${KNOX_LAYERS_BORDER_STAY_MAX_S:-600}"
            NA0=$(entered 1); NB0=$(entered 2)
            stamp "SERVERS UP, no door: A 127.0.0.1:$(port_of 1), B 127.0.0.1:$(port_of 2); waiting up to $JOIN_MAX_S s for $BREAL in A's world, then for the reconnect to B" | tee -a "$SDIR/events.txt"
            w=0; until [ "$(entered 1)" -gt "$NA0" ]; do
                sleep 1; w=$((w + 1)); [ $w -lt "$JOIN_MAX_S" ] || fail "nobody entered A's world after $JOIN_MAX_S s"
            done
            stamp "a player entered A's world after $w s (A's log: $(grep 'CreatePlayerPacket.processServer' "$SDIR/1/run/server.log" | tail -1 | sed 's/.*> //'))" | tee -a "$SDIR/events.txt"
        elif [ -n "$BREAL" ]; then
            JOIN_MAX_S="${KNOX_LAYERS_BORDER_JOIN_MAX_S:-1200}"; STAY_MAX_S="${KNOX_LAYERS_BORDER_STAY_MAX_S:-600}"
            stamp "DOOR UP 127.0.0.1:$CROSS_DOOR (A's own port $(port_of 1), B's own port $(port_of 2)); the line is x = $BX; waiting up to $JOIN_MAX_S s for $BREAL to join through the door" | tee -a "$SDIR/events.txt"
            w=0; until ctl players | grep -q "player $BREAL |.* online_id [0-9]"; do
                sleep 1; w=$((w + 1)); [ $w -lt "$JOIN_MAX_S" ] || fail "$BREAL not in the world through the door after $JOIN_MAX_S s"
            done
            stamp "$BREAL in the world on A through the door after $w s" | tee -a "$SDIR/events.txt"
        fi
        sleep 5
        # The measured window: the door's own delay from here (latency reset), and the CPU the
        # door and each server use in it.
        ctl latency reset > /dev/null
        CPU_D0=$(cpu_s "$DOOR_PID"); CPU_A0=$(cpu_s "${SERVER_PIDS[0]}"); CPU_B0=$(cpu_s "${SERVER_PIDS[1]}"); T_W0=$(date +%s)
        # The machine's own load in the window, every second: the 1-minute load average, the
        # cores busy across every process (ps), and the cores busy by this run's own processes:
        # this script's process tree and its caller's, plus any pids listed in
        # $KNOX_LAYERS_OWN_PIDS_FILE (a driver's busy loops, which are parented to launchd). When
        # everything else is above 2 cores, the line names the busiest other process (pid, %CPU,
        # command), so a loaded window says by whom (the conductor's ask, 2026-11-30 10:05Z).
        # The columns: time, load, all, own [| foreign ...].
        ( while :; do
            ps -A -o pid=,ppid=,pcpu=,comm= | awk -v t="$(date +%s)" -v la="$(sysctl -n vm.loadavg | awk '{print $2}')" \
                -v r1="$$" -v r2="$PPID" -v extra="$(tr '\n' ' ' < "${KNOX_LAYERS_OWN_PIDS_FILE:-/dev/null}" 2>/dev/null)" '
                { pp[$1] = $2; cpu[$1] = $3; c = $4; for (i = 5; i <= NF; i++) c = c " " $i; cmd[$1] = c; tot += $3 }
                END {
                    n = split(extra, ex, " "); for (i = 1; i <= n; i++) mine[ex[i]] = 1
                    for (k in pp) {
                        p = k; own = (k in mine)
                        for (d = 0; d < 64 && !own && p > 1; d++) { if (p == r1 || p == r2) own = 1; p = pp[p] }
                        if (own) o += cpu[k]; else if (cpu[k] > best) { best = cpu[k]; bp = k }
                    }
                    line = sprintf("%s %s %.1f %.1f", t, la, tot / 100, o / 100)
                    if ((tot - o) / 100 > 2) line = line sprintf(" | foreign %.1f cores, busiest pid %s %.0f%% %s", (tot - o) / 100, bp, best, cmd[bp])
                    print line
                }'
            sleep 1
        done ) > "$SDIR/load.txt" 2>/dev/null &
        LOAD_PID=$!
        if [ "$BMODE" = direct ]; then
            stamp "window start: the border stays off (direct: no player is on the door)" | tee -a "$SDIR/events.txt"
        else
            stamp "border: $BORDER_ARGS; $(ctl border on)" | tee -a "$SDIR/events.txt"
        fi
        if [ -n "$BREAL" ] && [ "$BMODE" = direct ]; then
            w=0; until [ "$(entered 2)" -gt "$NB0" ]; do
                sleep 1; w=$((w + 1)); [ $w -lt "$STAY_MAX_S" ] || { stamp "nobody entered B's world after $STAY_MAX_S s; ending the window" | tee -a "$SDIR/events.txt"; break; }
            done
            [ "$(entered 2)" -le "$NB0" ] || stamp "a player entered B's world $w s into the window (B's log: $(grep 'CreatePlayerPacket.processServer' "$SDIR/2/run/server.log" | tail -1 | sed 's/.*> //')); the client's own log times the reconnect" | tee -a "$SDIR/events.txt"
            sleep 20
        elif [ -n "$BREAL" ]; then
            # The body check (the conductor's, 2026-11-30): KNOX_LAYERS_BORDER_REAL_WATCHERS load-
            # client players start once the border is on, walk from the spawn across the line and
            # stand on B at x = BX+8, y = 6021 onwards, 4 tiles or more beside the real client's walk
            # on y = 6017 (tools/walk-across.lua). On A's side the real client must see them, through
            # the door's mirror (docs/BORDER.md, open 7). The judge does not count them.
            BWATCH="${KNOX_LAYERS_BORDER_REAL_WATCHERS:-0}"
            if [ "$BWATCH" -gt 0 ]; then
                AT=""; for i in $(seq 1 "$BWATCH"); do AT="$AT${AT:+;}$((BX + 8)),$((6020 + i))"; done
                mkdir -p "$SDIR/client/watch"
                "$PREWARM_CLIENT" run --server "$BTARGET" --clients "$BWATCH" --name-prefix Watch --at "$AT" --speed "$BSPEED" \
                    --update-ms "$BUPD" --seconds $((STAY_MAX_S + 900)) --stop-file "$STOPF" --log-dir "$SDIR/client/watch" > "$SDIR/client/watch.txt" 2>&1 &
                KEEP_PIDS="$KEEP_PIDS $!"
                w=0; until [ "$(ctl players | grep -c '^player Watch[0-9]* |.* backend 1 |')" -ge "$BWATCH" ]; do
                    sleep 1; w=$((w + 1)); [ $w -lt 120 ] || { stamp "body check: only $(ctl players | grep -c '^player Watch[0-9]* |.* backend 1 |') of $BWATCH watchers on B after 120 s" | tee -a "$SDIR/events.txt"; break; }
                done
                stamp "body check: $(ctl players | grep -c '^player Watch[0-9]* |.* backend 1 |') of $BWATCH watchers (Watch1..Watch$BWATCH) standing on B at x = $((BX + 8)), y = 6021..$((6020 + BWATCH)) after $w s; $BREAL must see them from A's side" | tee -a "$SDIR/events.txt"
            fi
            w=0; while ctl players | grep -q "player $BREAL |"; do
                sleep 1; w=$((w + 1)); [ $w -lt "$STAY_MAX_S" ] || { stamp "$BREAL still here after $STAY_MAX_S s; ending the window" | tee -a "$SDIR/events.txt"; break; }
            done
            stamp "$BREAL left the door after $w s of border" | tee -a "$SDIR/events.txt"
        else
            if [ "$BF2" = 1 ]; then
                F2S="${KNOX_LAYERS_BORDER_FLOOR2_S:-110}"
                # KNOX_LAYERS_BORDER_FLOOR2_ACTOR_X / _CONTROL_X: where the actors walk to and the
                # control stands (defaults BX+40, BX+20); KNOX_LAYERS_BORDER_FLOOR2_CHAT_S=S: the
                # actors also chat every S s (load client r17: say and general by turns; say
                # carries 30 tiles, so keep everyone within 30 of the actors).
                F2AX="${KNOX_LAYERS_BORDER_FLOOR2_ACTOR_X:-$((BX + 40))}"; F2CX="${KNOX_LAYERS_BORDER_FLOOR2_CONTROL_X:-$((BX + 20))}"
                F2CHAT=(); [ -z "${KNOX_LAYERS_BORDER_FLOOR2_CHAT_S:-}" ] || F2CHAT=(--chat-every-s "$KNOX_LAYERS_BORDER_FLOOR2_CHAT_S")
                for r in actors observers control; do mkdir -p "$SDIR/client/f2-$r/rx" "$SDIR/client/f2-$r/logs"; done
                "$PREWARM_CLIENT" run --server "$BTARGET" --clients 2 --join-ms 300 --name-prefix F2Act --at "$F2AX,6021;$F2AX,6023" --speed 1 ${F2CHAT[@]+"${F2CHAT[@]}"} \
                    --stop-go 2:2 --walk-states --dressed --clothes-every-s 3 --equip-item-every-s 2 --zombies off \
                    --update-ms "$BUPD" --seconds $((F2S + 900)) --stop-file "$STOPF" --rx-log "$SDIR/client/f2-actors/rx" --log-dir "$SDIR/client/f2-actors/logs" > "$SDIR/client/f2-actors.txt" 2>&1 &
                KEEP_PIDS="$KEEP_PIDS $!"
                "$PREWARM_CLIENT" run --server "$BTARGET" --clients 2 --join-ms 300 --name-prefix F2Obs --at "$((BX - 4)),6013;$((BX - 4)),6011" --speed "$BSPEED" --zombies off \
                    --update-ms "$BUPD" --seconds $((F2S + 900)) --stop-file "$STOPF" --rx-log "$SDIR/client/f2-observers/rx" --log-dir "$SDIR/client/f2-observers/logs" > "$SDIR/client/f2-observers.txt" 2>&1 &
                KEEP_PIDS="$KEEP_PIDS $!"
                "$PREWARM_CLIENT" run --server "$BTARGET" --clients 1 --name-prefix F2Ctl --at "$F2CX,6026" --speed "$BSPEED" --zombies off \
                    --update-ms "$BUPD" --seconds $((F2S + 900)) --stop-file "$STOPF" --rx-log "$SDIR/client/f2-control/rx" --log-dir "$SDIR/client/f2-control/logs" > "$SDIR/client/f2-control.txt" 2>&1 &
                KEEP_PIDS="$KEEP_PIDS $!"
                stamp "floor 2: actors F2Act1-2 (dressed; equip 2 s, clothes 3 s, walk states, stop-go 2:2${F2CHAT[@]+, chat every ${KNOX_LAYERS_BORDER_FLOOR2_CHAT_S} s}) from the spawn at 1 tile/s to x = $F2AX; observers F2Obs1-2 to x = $((BX - 4)) on A; control F2Ctl1 to x = $F2CX on B; $F2S s" | tee -a "$SDIR/events.txt"
                sleep 30
                stamp "floor 2 at 30 s: $(ctl players | grep -E '^player F2' | sed -E 's/^player ([^ ]*) .* backend ([^ ]*) .*/\1 on \2/' | tr '\n' ' ')" | tee -a "$SDIR/events.txt"
                sleep $((F2S - 30))
                stamp "floor 2 at the end: $(ctl players | grep -E '^player F2' | sed -E 's/^player ([^ ]*) .* backend ([^ ]*) .*/\1 on \2/' | tr '\n' ' ')" | tee -a "$SDIR/events.txt"
                touch "$STOPF"; sleep 5
            elif [ "$BPARTY" -gt 0 ]; then
                for k in $(seq 1 "$BWAVES"); do
                    AT=""; for i in $(seq 1 $((BPARTY * k))); do AT="$AT${AT:+;}$((BX + 12)),$((6013 + (i - 1) % BPARTY))"; done
                    mkdir -p "$SDIR/client/party$k"
                    "$PREWARM_CLIENT" run --server "$BTARGET" --clients $((BPARTY * k)) --name-prefix Party --at "$AT" --speed "$BSPEED" \
                        --update-ms "$BUPD" --seconds $((BS + 900)) --stop-file "$STOPF" --log-dir "$SDIR/client/party$k" > "$SDIR/client/party$k.txt" 2>&1 &
                    KEEP_PIDS="$KEEP_PIDS $!"
                    stamp "party wave $k: $BPARTY new players (Party$((BPARTY * (k - 1) + 1))..Party$((BPARTY * k))) from the spawn to x = $((BX + 12)), side by side, at $BSPEED tiles/s" | tee -a "$SDIR/events.txt"
                    sleep "$BPGAP"
                done
                sleep 10
            else
                sleep "$BS"
            fi
        fi
        [ "$BMODE" = direct ] || stamp "$(ctl border off)" | tee -a "$SDIR/events.txt"
        T_W=$(( $(date +%s) - T_W0 ))
        kill "$LOAD_PID" 2>/dev/null || true; wait "$LOAD_PID" 2>/dev/null || true
        load_med() { sort -n | awk '{v[NR] = $1} END {if (NR == 0) print "none"; else printf "median %s, max %s", v[int((NR + 1) / 2)], v[NR]}'; }
        stamp "machine in the window ($(sysctl -n hw.ncpu) cores): load average 1 min $(awk '{print $2}' "$SDIR/load.txt" | load_med); cores busy across all processes $(awk '{print $3}' "$SDIR/load.txt" | load_med); by this run's own processes $(awk '{print $4}' "$SDIR/load.txt" | load_med)" | tee -a "$SDIR/events.txt"
        FOREIGN_S=$(grep -c '| foreign' "$SDIR/load.txt" 2>/dev/null || true); FOREIGN_S=${FOREIGN_S:-0}  # grep -c exits 1 on a count of 0: under set -e that ended the run, 10:38Z
        if [ "$FOREIGN_S" -gt 0 ]; then
            stamp "machine in the window: other processes above 2 cores in $FOREIGN_S of $(wc -l < "$SDIR/load.txt" | tr -d ' ') seconds; the busiest most often: $(sed -n 's/.*busiest pid [0-9]* [0-9]*% //p' "$SDIR/load.txt" | sort | uniq -c | sort -rn | head -1 | sed 's/^ *//')" | tee -a "$SDIR/events.txt"
        else
            stamp "machine in the window: no other process load above 2 cores" | tee -a "$SDIR/events.txt"
        fi
        stamp "window of $T_W s with $((BW + BP + BPARTY * BWAVES * (BPARTY > 0) + $([ -n "$BREAL" ] && echo 1 || echo 0))) players: CPU seconds used: door $(echo "$(cpu_s "$DOOR_PID") $CPU_D0" | awk '{printf "%.2f", $1 - $2}'), server A $(echo "$(cpu_s "${SERVER_PIDS[0]}") $CPU_A0" | awk '{printf "%.2f", $1 - $2}'), server B $(echo "$(cpu_s "${SERVER_PIDS[1]}") $CPU_B0" | awk '{printf "%.2f", $1 - $2}')" | tee -a "$SDIR/events.txt"
        stamp "door delay in the window: $(ctl latency)" | tee -a "$SDIR/events.txt"
        sleep 4
        ctl players > "$SDIR/players-end.txt"
        stamp "players at the end: on A $(grep -c '| backend 0 |' "$SDIR/players-end.txt"), on B $(grep -c '| backend 1 |' "$SDIR/players-end.txt"), detached $(grep -c '| backend none |' "$SDIR/players-end.txt")" | tee -a "$SDIR/events.txt"
        touch "$STOPF"
        for pid in $WALK_PID $PACE_PID; do
            w=0; while kill -0 "$pid" 2>/dev/null; do sleep 1; w=$((w + 1)); [ $w -lt 60 ] || { stop_pid "$pid"; break; }; done
        done
        stamp "the load clients left" | tee -a "$SDIR/events.txt"
        sleep 4
        python3 -I -c 'import socket,sys; socket.socket(socket.AF_INET, socket.SOCK_DGRAM).sendto(b"quit", ("127.0.0.1", int(sys.argv[1])))' "$HELPER_PORT" 2>/dev/null || true
        sleep 0.5; stop_pid "$HELPER_PID"
        stop_pid "$DOOR_PID"; DOOR_PID=""
        # check_untouched comes after the keep below: a failed check ends the script, and the
        # exit cleanup removes the servers' saves, so run 4's end rows could not be judged.
        {
            echo "LAYERS CROSS BORDER | $(date -u +%Y-%m-%dT%H:%M:%SZ) | $BW walkers and $BP pacers (load client r9) through the front door on two stock PZ 42.22.2 servers, mod $MOD_SHA; save wake $SAVE_WAKE, world ${CROSS_WORLD:-?}, keepers ${KNOX_LAYERS_CROSS_KEEPERS:-0}, forget zombies ${KNOX_LAYERS_CROSS_FORGET_ZOMBIES:-0}, door slots $DOOR_SLOT; $BORDER_ARGS; on for $BS s"
            sed 's/^/LAYERS CROSS BORDER | event /' "$SDIR/events.txt"
            echo "LAYERS CROSS BORDER | hand-off helper: crossings ok $(grep -c ' ok |' "$SDIR/handoff.log" 2>/dev/null || true), FAILED $(grep -c 'FAILED' "$SDIR/handoff.log" 2>/dev/null || true), saves seen as a changed row $(grep -c 'row changed' "$SDIR/handoff.log" 2>/dev/null || true), timeouts $(grep -c 'timeout 2 s' "$SDIR/handoff.log" 2>/dev/null || true)"
            echo "LAYERS CROSS BORDER | Exception lines: A $(grep -c Exception "$SDIR/1/run/server.log" || true), B $(grep -c Exception "$SDIR/2/run/server.log" || true); 'Connected new client' A $(grep -c 'Connected new client' "$SDIR/1/run/server.log" || true), B $(grep -c 'Connected new client' "$SDIR/2/run/server.log" || true)"
            [ "$BMODE" != direct ] || echo "LAYERS CROSS BORDER | DIRECT BASELINE: the players joined A's own port; the door carried nobody, so no border verdict"
            # The party waves' log folders, as an array: the paths hold a space ("Knox Server").
            PARTY_DIRS=(); for k in $(seq 1 "$BWAVES"); do [ ! -d "$SDIR/client/party$k" ] || PARTY_DIRS+=("$SDIR/client/party$k"); done
            [ "$BMODE" = direct ] || python3 -I "$ROOT/crates/knox-frontdoor/tools/border-judge.py" --trace "$SDIR/trace.tsv" --door-log "$SDIR/frontdoor.log" \
                --players "$SDIR/players-end.txt" --handoff "$SDIR/handoff.log" --db-a "$DB_A" --db-b "$DB_B" \
                --clients "$SDIR/client/walk" "$SDIR/client/pace" ${PARTY_DIRS[@]+"${PARTY_DIRS[@]}"} --line "$BX" --hyst "$BHYST" --mode "$BMODE" \
                --server-logs "$SDIR/1/run/server.log" "$SDIR/2/run/server.log" \
                --svg "$SDIR/border.svg" --title "C2 border $BMODE, $(date -u +%H:%MZ): $BW walkers + $BP pacers through the door, line x = $BX, hyst $BHYST, dwell $BDWELL ms$([ "$BKEEP" = 1 ] && echo ", keep-both")" 2>&1 | sed 's/^BORDER | /LAYERS CROSS BORDER | /'
        } | tee "$REPORT"
        for pid in ${SERVER_PIDS[@]+"${SERVER_PIDS[@]}"}; do stop_pid "$pid"; done; SERVER_PIDS=()
        for n in 1 2; do
            d=A; [ $n = 1 ] || d=B
            c=$(grep '^playerdb_commit\|^save_wake\|^door_slot' "$SDIR/$n/run/knox_ferric.results.exit" 2>/dev/null | tr '\n' ' ' || true)
            echo "LAYERS CROSS BORDER | $d's results at shutdown: ${c:-none written}" | tee -a "$REPORT"
        done
        KEEP="$L/keep-$TAG-$(date -u +%Y%m%dT%H%M%SZ)"; mkdir -p "$KEEP/A" "$KEEP/B"
        cp "$REPORT" "$SDIR/frontdoor.log" "$SDIR/events.txt" "$SDIR/handoff.log" "$SDIR/players-end.txt" "$SDIR/load.txt" "$KEEP/" 2>/dev/null || true
        cp -R "$SDIR/client" "$KEEP/client"; cp "$SDIR/trace.tsv" "$KEEP/" 2>/dev/null || true
        cp "$DB_A" "$KEEP/A/players.db" 2>/dev/null || true; cp "$DB_B" "$KEEP/B/players.db" 2>/dev/null || true
        if [ -f "$SDIR/border.svg" ]; then
            cp "$SDIR/border.svg" "$KEEP/border.svg"
            qlmanage -t -s 2000 -o "$KEEP" "$KEEP/border.svg" > /dev/null 2>&1 && mv -f "$KEEP/border.svg.png" "$KEEP/border.png" || true
        fi
        for n in 1 2; do d=A; [ $n = 1 ] || d=B; cp "$SDIR/$n/run/server.log" "$SDIR/$n/run/ferric.log" "$SDIR/$n/run"/knox_ferric.results* "$KEEP/$d/" 2>/dev/null || true; done
        python3 -I "$ROOT/crates/knox-frontdoor/tools/client-compare.py" "$BMODE=$KEEP" 2>&1 | sed 's/^COMPARE | /LAYERS CROSS BORDER | clients | /' | tee -a "$KEEP/$(basename "$REPORT")"
        echo "[layers] cross border: logs kept in $KEEP"
        check_untouched
        exit 0
    fi
    if [ "$CROSS_CLIENT" = external ]; then
        vo() { grep -h '^VoiceEnable=' "$SDIR/$1/home/Zomboid/Server/${NAME_PREFIX}$1.ini" 2>/dev/null | cut -d= -f2; }
        stamp "DOOR UP 127.0.0.1:$CROSS_DOOR (A port $(port_of 1), B port $(port_of 2), control $CTL; VoiceEnable A=$(vo 1) B=$(vo 2)); waiting up to $JOIN_MAX_S s for $PLAYER; the hand-off $((20 + WALK_S)) s after it is in the world" | tee -a "$SDIR/events.txt"
        w=0; until ctl players | grep -q "player $PLAYER |.* online_id [0-9]"; do
            sleep 1; w=$((w + 1)); [ $w -lt "$JOIN_MAX_S" ] || fail "$PLAYER not in the world through the door after $JOIN_MAX_S s"
        done
        stamp "$PLAYER in the world on A through the door after $w s" | tee -a "$SDIR/events.txt"
    else
        CLIENT_S=$((60 + 20 + WALK_S + 30 + AFTER_S))
        # KNOX_LAYERS_CROSS_MOVER_PATH: the mover's walk (default a 200-tile line, as up to
        # 17:00Z; "circle --radius 12" keeps it round the spawn, inside what the keepers hold).
        # shellcheck disable=SC2086
        "$RUST_CLIENT" run --server "127.0.0.1:$CROSS_DOOR" --clients 1 --name-prefix Mover --path ${KNOX_LAYERS_CROSS_MOVER_PATH:-line --radius 200} \
            --seconds "$CLIENT_S" --log-dir "$SDIR/client" > "$SDIR/client/rust-client.txt" 2>&1 &
        CLIENT_PID=$!
        stamp "A port $(port_of 1), B port $(port_of 2), door $CROSS_DOOR (terminate, control $CTL); Mover1 joins A through the door" | tee -a "$SDIR/events.txt"
        w=0; until ctl players | grep -q 'online_id [0-9]'; do
            sleep 1; w=$((w + 1)); [ $w -lt 120 ] || fail "Mover1 not in the world through the door after 120 s"
        done
    fi
    sleep 20
    stamp "$(ctl reset-gaps)" >> "$SDIR/events.txt"
    sleep "$WALK_S"
    BEFORE=$(ctl players); stamp "before: $BEFORE" >> "$SDIR/events.txt"
    DB_A=$(find "$SDIR/1/home/Zomboid/Saves" -name players.db 2>/dev/null | head -1 || true)
    DB_B=$(find "$SDIR/2/home/Zomboid/Saves" -name players.db 2>/dev/null | head -1 || true)
    COPIED=""
    if [ "$CROSS_SWITCH" = 1 ]; then
        [ -n "$DB_A" ] && [ -n "$DB_B" ] || fail "players.db not found (A: ${DB_A:-none}, B: ${DB_B:-none})"
        # The hand-off in one process (crates/knox-frontdoor/tools/cross-handoff.py). overlap:
        # prepare (login on B up to the queue), detach, wait for A's save (10 ms polls), copy the
        # row, go. serial (KNOX_LAYERS_CROSS_OVERLAP=0): detach, save, copy, then switch.
        python3 -I "$ROOT/crates/knox-frontdoor/tools/cross-handoff.py" --ctl "$CTL" --player "$PLAYER" \
            --a-db "$DB_A" --b-db "$DB_B" --world-from "${NAME_PREFIX}1" --world-to "${NAME_PREFIX}2" \
            --mode "$([ "$CROSS_OVERLAP" = 1 ] && echo overlap || echo serial)" --vars "$SDIR/handoff.vars" \
            $([ "$CROSS_DETACH_NEXT" = 1 ] && echo --detach-next) \
            >> "$SDIR/events.txt" 2>&1 || true
        hv() { sed -n "s/^$1=//p" "$SDIR/handoff.vars" 2>/dev/null | head -1; }
        R0=$(hv r0); R1=$(hv r1); RB0=$(hv rb0); [ "$(hv copied)" != 1 ] || COPIED=1
        w=0; until ctl players | grep -q 'switches 1\|switch failed'; do
            sleep 0.2; w=$((w + 1)); [ $w -lt 150 ] || break
        done
    fi
    MID=$(ctl players); stamp "after: $MID" >> "$SDIR/events.txt"
    if [ "$CROSS_CLIENT" = external ]; then
        w=0; while ctl players | grep -q "player $PLAYER |"; do
            sleep 1; w=$((w + 1)); [ $w -lt "$STAY_MAX_S" ] || break
        done
        stamp "$PLAYER $( [ $w -lt "$STAY_MAX_S" ] && echo "left the door $w s after the hand-off" || echo "still there after $STAY_MAX_S s; the run ends anyway")" >> "$SDIR/events.txt"
    else
        wait "$CLIENT_PID" 2>/dev/null || true; CLIENT_PID=""
        stamp "the client's run ended" >> "$SDIR/events.txt"
    fi
    sleep 2
    # Where the player's server saved them once the client left: on B (switch run) the row
    # must have moved on from where it was copied in, so B played the moved character.
    DB_END="$DB_A"; [ "$CROSS_SWITCH" != 1 ] || DB_END="$DB_B"
    w=0; REND=""
    while [ $w -lt 100 ]; do
        REND=$(sq "$DB_END" "SELECT round(x,2)||','||round(y,2)||' world '||world FROM networkPlayers WHERE username='$PLAYER'" 2>/dev/null || true)
        [ -n "$REND" ] && [ "${REND%% world*}" != "${RB0:-}" ] && break
        sleep 0.1; w=$((w + 1))
    done
    stamp "$([ "$CROSS_SWITCH" = 1 ] && echo B || echo A)'s row for $PLAYER after the client left: ${REND:-none}" >> "$SDIR/events.txt"
    FINAL=$(grep 'KNOX FRONTDOOR | removed' "$SDIR/frontdoor.log" | tail -1 || true)
    stop_pid "$DOOR_PID"; DOOR_PID=""
    check_untouched
    FAKE="$SDIR/client/fake-1.log"
    connects=$(grep -c 'Client connected to' "$FAKE" 2>/dev/null || true)
    kicked=$(grep -ciE 'kick|access denied' "$FAKE" 2>/dev/null || true)
    outcome=$(grep 'KNOX LOADCLIENT | done' "$SDIR/client/rust-client.txt" | sed 's/.*outcomes=//' || true)
    # The stock server log names no username; B's joins are its "Connected new client" lines
    # (switch run: the door's login there, so 1; control: 0).
    b_joins=$(grep -c 'Connected new client' "$SDIR/2/run/server.log" 2>/dev/null || true)
    # B's joins: the door's login there, plus B's keeper when KNOX_LAYERS_CROSS_KEEPERS=1.
    B_JOINS_WANT=$((1 + ${KNOX_LAYERS_CROSS_KEEPERS:-0}))
    switched_line=$(grep 'KNOX FRONTDOOR | .*switched' "$SDIR/frontdoor.log" | tail -1 || true)
    had_char=0; echo "$switched_line" | grep -q 'the character was already there' && had_char=1
    moved_on=0; [ -n "$REND" ] && [ "${REND%% world*}" != "${RB0:-}" ] && moved_on=1
    # knox-ferric's players.db commit on B (KNOX_FERRIC_PLAYERDB_COMMIT=1): both hooks bound, a
    # commit after create() and after the load of the moved player, none failed.
    FLB="$SDIR/2/run/ferric.log"
    pdb_bound=$(grep -c 'players.db: commit after its reads, 2 of 2 hooks' "$FLB" 2>/dev/null || true)
    pdb_create=$(grep -c 'players.db: first commit after create' "$FLB" 2>/dev/null || true)
    pdb_load=$(grep -c 'players.db: first commit after serverLoadNetworkCharacter' "$FLB" 2>/dev/null || true)
    pdb_failed=$(grep -c 'players.db: FAILED commit' "$FLB" 2>/dev/null || true)
    id_before=$(echo "$BEFORE" | sed -n 's/.*online_id \([0-9-]*\).*/\1/p')
    # The client's own sessions with the door (trace `connect` lines) and how the door last saw
    # it go: for the external client, the door's side of the evidence.
    door_connects=$(awk -F'\t' '$2 == "connect"' "$SDIR/trace.tsv" 2>/dev/null | wc -l | tr -d ' ')
    # What B sent the client in the 5 s after the switch that a fresh login gets as new: global
    # objects (144) and vehicle updates (70). With two worlds, 681 and 13 (17:29Z).
    after_switch=$(awk -F'\t' '$2 == "switch" && !s {s = $1} s && $2 == "down" && $1 < s + 5000000 {if ($5 == 144) g++; if ($5 == 70) v++} END {printf "GlobalObjects %d, VehicleUpdate %d", g, v}' "$SDIR/trace.tsv" 2>/dev/null)
    left_by_client=0; echo "$FINAL" | grep -q 'removed (the client disconnected)' && left_by_client=1
    id_after=$(echo "$FINAL" | sed -n 's/.*online_id \([0-9-]*\).*/\1/p')
    {
        echo "LAYERS CROSS | $(date -u +%Y-%m-%dT%H:%M:%SZ) | $([ "$CROSS_CLIENT" = external ] && echo "the real game client ($PLAYER, joined by the conductor)" || echo "one load-client player") through the front door (RakNet ended at the door) on two stock PZ 42.22.2 servers, every fix on, mod $MOD_SHA; save wake $SAVE_WAKE, world ${CROSS_WORLD:-?}, keepers ${KNOX_LAYERS_CROSS_KEEPERS:-0}, forget zombies ${KNOX_LAYERS_CROSS_FORGET_ZOMBIES:-0}; switch=$CROSS_SWITCH$([ "$CROSS_SWITCH" = 1 ] && echo ", hand-off $([ "$CROSS_OVERLAP" = 1 ] && echo overlap || echo serial)$([ "$CROSS_DETACH_NEXT" = 1 ] && echo ", detach-next")")"
        sed 's/^/LAYERS CROSS | event /' "$SDIR/events.txt"
        echo "LAYERS CROSS | door, at the end: ${FINAL#KNOX FRONTDOOR | }"
        if [ "$CROSS_CLIENT" = external ]; then
            echo "LAYERS CROSS | client (door side): sessions with the door $door_connects, left by the client's own disconnect $left_by_client (the client's own log, view dumps and judge are the conductor's)"
        else
            echo "LAYERS CROSS | client: RakNet connects $connects, kick or access-denied lines $kicked, outcome $outcome"
            echo "LAYERS CROSS | client's last line: $(grep 'KNOX LOADCLIENT | t=' "$SDIR/client/rust-client.txt" | tail -1)"
        fi
        echo "LAYERS CROSS | server B: joins ('Connected new client' lines) $b_joins; at the switch: $(echo "$switched_line" | sed -n 's/.*kept back; //p'); row copied in at ${RB0:-none}, after the client left ${REND:-none}"
        echo "LAYERS CROSS | B's players.db commit (knox-ferric, mod $MOD_SHA): hooks bound $pdb_bound, first commit after create $pdb_create, after the player load $pdb_load, FAILED lines $pdb_failed"
        echo "LAYERS CROSS | Exception lines: A $(grep -c Exception "$SDIR/1/run/server.log" || true), B $(grep -c Exception "$SDIR/2/run/server.log" || true)"
        echo "LAYERS CROSS | online id before $id_before, at the end $id_after"
        echo "LAYERS CROSS | world: $CROSS_WORLD; B to the client in the 5 s after the switch: ${after_switch:-none}"
        if [ "$CROSS_CLIENT" = external ] && [ "$CROSS_SWITCH" = 1 ]; then
            # The player may stand still, so B's later save need not move (moved_on is reported
            # only). The client's side (no connection-lost screen, no second login) is the
            # conductor's half.
            if echo "$FINAL" | grep -q 'switches 1' && [ -n "$COPIED" ] && [ "$door_connects" = 1 ] && [ "$left_by_client" = 1 ] \
               && [ "$id_before" = "$id_after" ] && [ "${b_joins:-0}" = "$B_JOINS_WANT" ] && [ "$had_char" = 1 ]; then
                echo "LAYERS CROSS | CROSSED (door side): $PLAYER moved from A to B with no disconnect seen by the door (1 session with the door, the same online id, B loaded the character A saved, the client left on its own); B's later save $([ "$moved_on" = 1 ] && echo moved on || echo "did not move (the player may have stood still)")"
            else
                echo "LAYERS CROSS | NOT CROSSED (door side)"
            fi
        elif [ "$CROSS_SWITCH" = 1 ]; then
            if echo "$FINAL" | grep -q 'switches 1' && [ -n "$COPIED" ] && [ "${connects:-0}" = 1 ] && [ "${kicked:-0}" = 0 ] \
               && echo "$outcome" | grep -q 'stopped at end of run' && [ "$id_before" = "$id_after" ] \
               && [ "${b_joins:-0}" = "$B_JOINS_WANT" ] && [ "$had_char" = 1 ] && [ "$moved_on" = 1 ] && [ -n "$COPIED" ]; then
                echo "LAYERS CROSS | CROSSED: Mover1 moved from A to B with no disconnect (1 RakNet connect, in the world to the end, the same online id; B loaded the character A saved and saved it on from there)"
            else
                echo "LAYERS CROSS | NOT CROSSED"
            fi
        else
            if [ "${connects:-0}" = 1 ] && [ "${kicked:-0}" = 0 ] && echo "$outcome" | grep -q 'stopped at end of run' && [ "${b_joins:-0}" = "${KNOX_LAYERS_CROSS_KEEPERS:-0}" ]; then
                echo "LAYERS CROSS | STAYED (the control): Mover1 on A to the end"
            else
                echo "LAYERS CROSS | CONTROL FAILED"
            fi
        fi
    } | tee "$REPORT"
    # Keep this run's logs: the next cross run reuses the same folders.
    for pid in ${SERVER_PIDS[@]+"${SERVER_PIDS[@]}"}; do stop_pid "$pid"; done; SERVER_PIDS=()
    for n in 1 2; do
        d=A; [ $n = 1 ] || d=B
        c=$(grep '^playerdb_commit\|^save_wake' "$SDIR/$n/run/knox_ferric.results.exit" 2>/dev/null | tr '\n' ' ' || true)
        echo "LAYERS CROSS | $d's results at shutdown: ${c:-none written}" | tee -a "$REPORT"
    done
    KEEP="$L/keep-$TAG-$(date -u +%Y%m%dT%H%M%SZ)"; mkdir -p "$KEEP/A" "$KEEP/B"
    cp "$REPORT" "$SDIR/frontdoor.log" "$SDIR/events.txt" "$KEEP/"; cp -R "$SDIR/client" "$KEEP/client"
    cp "$SDIR/trace.tsv" "$KEEP/" 2>/dev/null || true
    # The crossing as a timeline (crates/knox-frontdoor/README.md, --trace): every message each way, the
    # login on B, the held replies, the dropped client messages, the longest gap shaded.
    if [ -s "$KEEP/trace.tsv" ]; then
        python3 -I "$ROOT/crates/knox-frontdoor/tools/door-view.py" "$KEEP/trace.tsv" "$KEEP/crossing.svg" \
            --title "C2 $TAG, $(date -u +%H:%MZ): $([ "$CROSS_CLIENT" = external ] && echo "the real game client ($PLAYER)" || echo "one load-client player") through the front door, servers A and B (stock 42.22.2)$([ "$CROSS_DETACH_NEXT" = 1 ] && echo ", detach-next")" \
            --note "$(grep -E 'LAYERS CROSS \| (CROSSED|NOT CROSSED|STAYED|CONTROL FAILED)' "$REPORT" | sed 's/^LAYERS CROSS | //')" \
            --note "$(grep 'LAYERS CROSS | client' "$REPORT" | head -1 | sed 's/^LAYERS CROSS | //')" || true
        [ ! -f "$KEEP/crossing.svg" ] || { qlmanage -t -s 2000 -o "$KEEP" "$KEEP/crossing.svg" > /dev/null 2>&1 && mv -f "$KEEP/crossing.svg.png" "$KEEP/crossing.png"; } || true
    fi
    for n in 1 2; do d=A; [ $n = 1 ] || d=B; cp "$SDIR/$n/run/server.log" "$SDIR/$n/run/ferric.log" "$SDIR/$n/run"/knox_ferric.results* "$KEEP/$d/" 2>/dev/null || true; done
    echo "[layers] cross: logs kept in $KEEP"
    exit 0
fi

rm -rf "${CL:?}"/s[0-9]*; rm -f "${CL:?}"/fake-*.log "$CL"/rust-client*.txt "$L/frontdoor.log" "$L/ps.txt"
for n in $(seq 1 "$N"); do
    p=$(port_of "$n")
    [ -z "$(lsof -nP -iUDP:"$p" 2>/dev/null | tail -n +2)" ] || fail "UDP port $p is in use"
    start_server "$n"
    echo "[layers] server $n: pid ${SERVER_PIDS[$((n - 1))]}, port $p, home $SDIR/$n/home"
done
t0=$(date +%s)
for n in $(seq 1 "$N"); do wait_started "$n"; done
echo "[layers] $(date -u +%H:%M:%SZ) all $N server(s) started after $(( $(date +%s) - t0 ))s | agent $(shasum -a 256 "$AGENT" | cut -c1-16) mod $MOD_SHA"

CLIENT_PORT=$(port_of 1)
if [ "$DIRECT" = 0 ]; then
    BACKS=(); for n in $(seq 1 "$N"); do BACKS+=(--backend "127.0.0.1:$(port_of "$n")"); done
    # shellcheck disable=SC2086  # DOOR_ARGS is a word list on purpose
    "$DOOR_BIN" --listen "127.0.0.1:$DOOR_PORT" "${BACKS[@]}" --rule "$RULE" --in-threads "$DOOR_THREADS" --idle-s 60 --report-s 10 $DOOR_ARGS > "$L/frontdoor.log" 2>&1 &
    DOOR_PID=$!
    sleep 1
    kill -0 "$DOOR_PID" 2>/dev/null || { cat "$L/frontdoor.log" >&2; fail "the front door exited at once"; }
    CLIENT_PORT=$DOOR_PORT
    echo "[layers] front door pid $DOOR_PID: $(head -1 "$L/frontdoor.log")"
fi
if [ "$DIRECT" = 1 ] && [ "$N" -gt 1 ]; then
    # No front door: one load client per server, on that server's own port, M players each.
    for n in $(seq 1 "$N"); do
        mkdir -p "$CL/s$n"
        "$RUST_CLIENT" run --server "127.0.0.1:$(port_of "$n")" --clients "$M" --first-id $(( (n - 1) * M + 1 )) --layout town \
            --join-ms $((JOIN_MS * N)) --seconds $((TIMEOUT + 60)) --log-dir "$CL/s$n" > "$CL/rust-client-$n.txt" 2>&1 &
        CLIENT_PID="$CLIENT_PID $!"
        echo "[layers] load client $n pid $!: $M players -> 127.0.0.1:$(port_of "$n")"
    done
else
    "$RUST_CLIENT" run --server "127.0.0.1:$CLIENT_PORT" --clients "$CLIENTS" --layout town --join-ms "$JOIN_MS" \
        --seconds $((TIMEOUT + 60)) --log-dir "$CL" > "$CL/rust-client.txt" 2>&1 &
    CLIENT_PID=$!
    echo "[layers] load client pid $CLIENT_PID ($(shasum -a 256 "$RUST_CLIENT" | cut -c1-16)): $CLIENTS players -> 127.0.0.1:$CLIENT_PORT"
fi

# Wait for every server's results; sample processes every 15 s; abort past the memory limit.
elapsed=0
ABORT=""
PEAK_TOTAL_KB=0
declare -a PEAK_KB
for n in $(seq 1 "$N"); do PEAK_KB[$n]=0; done
while [ $elapsed -lt "$TIMEOUT" ]; do
    done_all=1
    for n in $(seq 1 "$N"); do
        kill -0 "${SERVER_PIDS[$((n - 1))]}" 2>/dev/null || { ABORT="server $n exited during the run"; break 2; }
        [ -s "$SDIR/$n/run/knox_ferric.results" ] || done_all=0
    done
    [ $done_all = 0 ] || break
    if [ $((elapsed % 15)) -eq 0 ]; then
        total=0
        for n in $(seq 1 "$N"); do
            read -r cpu rss < <(ps -o %cpu=,rss= -p "${SERVER_PIDS[$((n - 1))]}" 2>/dev/null || echo "0 0")
            total=$((total + ${rss:-0})); [ "${rss:-0}" -le "${PEAK_KB[$n]}" ] || PEAK_KB[$n]=$rss
            echo "t=${elapsed}s server$n cpu=$cpu rss_kb=$rss" >> "$L/ps.txt"
        done
        for pid in $DOOR_PID $CLIENT_PID; do
            read -r cpu rss < <(ps -o %cpu=,rss= -p "$pid" 2>/dev/null || echo "0 0")
            total=$((total + ${rss:-0}))
            th=$(ps -M -p "$pid" 2>/dev/null | tail -n +2 | wc -l | tr -d ' ')
            echo "t=${elapsed}s $( [ "$pid" = "$DOOR_PID" ] && echo door || echo client) cpu=$cpu rss_kb=$rss threads=$th" >> "$L/ps.txt"
        done
        [ $total -le $PEAK_TOTAL_KB ] || PEAK_TOTAL_KB=$total
        echo "t=${elapsed}s total rss_kb=$total memory_free=$(free_pct)% load=$(sysctl -n vm.loadavg | tr -d '{}')" >> "$L/ps.txt"
        [ $total -le "$RSS_LIMIT_KB" ] || { ABORT="this run's processes passed ${KNOX_LAYERS_RSS_LIMIT_GB:-28} GB resident ($total KiB) at t=${elapsed}s"; break; }
    fi
    sleep 1; elapsed=$((elapsed + 1))
done

# Read the load client's and the front door's last lines before stopping them.
CLIENT_LAST=$(for f in "$CL"/rust-client*.txt; do grep 'KNOX LOADCLIENT | t=' "$f" 2>/dev/null | tail -1; done | tr '\n' ' ' || true)
DOOR_PS=""; DOOR_THREADS_NOW=""; DOOR_ETIME=""
if [ -n "$DOOR_PID" ]; then
    DOOR_PS=$(ps -o %cpu=,rss=,time= -p "$DOOR_PID" 2>/dev/null || true)
    DOOR_THREADS_NOW=$(ps -M -p "$DOOR_PID" 2>/dev/null | tail -n +2 | wc -l | tr -d ' ')
    DOOR_ETIME=$(ps -o etime= -p "$DOOR_PID" 2>/dev/null | tr -d ' ')
fi
for pid in $CLIENT_PID; do stop_pid "$pid"; done; CLIENT_PID=""
sleep 1
DOOR_LAST=$(grep 'KNOX FRONTDOOR | t=' "$L/frontdoor.log" 2>/dev/null | tail -1 || true)
stop_pid "$DOOR_PID"; DOOR_PID=""
for pid in "${SERVER_PIDS[@]}"; do stop_pid "$pid"; done
SERVER_PIDS=()
check_untouched

# The report.
val() { sed -n "s/^$2=//p" "$1" 2>/dev/null | head -1; }
ms() { awk -v u="$1" 'BEGIN{ if (u == "") print "-"; else printf "%.1f", u / 1000 }'; }
{
    echo "LAYERS | $(date -u +%Y-%m-%dT%H:%M:%SZ) | $N stock PZ 42.22.2 GameServer(s) x $M players = $CLIENTS | $( [ "$DIRECT" = 1 ] && echo "DIRECT: no front door, each server's players on its own port" || echo "through the front door 127.0.0.1:$DOOR_PORT (rule $RULE, $DOOR_THREADS receive thread(s)${DOOR_ARGS:+, $DOOR_ARGS})") | every fix, cap 1024, header pools, mod $MOD_SHA, heap $HEAP, warm-up $WARMUP ticks, $TICKS measured"
    [ -z "$ABORT" ] || echo "LAYERS | ABORTED: $ABORT"
    INVALID=""
    sum_players=0
    for n in $(seq 1 "$N"); do
        R="$SDIR/$n/run/knox_ferric.results"
        if [ ! -s "$R" ]; then
            echo "LAYERS | server $n (port $(port_of "$n")): NO RESULTS"
            INVALID="$INVALID server $n had no results;"
            continue
        fi
        pmin=$(val "$R" server_players_measured_min)
        sum_players=$((sum_players + ${pmin:-0}))
        exc=$(grep -c 'Exception' "$SDIR/$n/run/server.log" 2>/dev/null || true)
        full=$(grep -c 'ServerFull' "$SDIR/$n/run/server.log" 2>/dev/null || true)
        printf 'LAYERS | server %s (port %s) | players in its world (GameServer.getPlayerCount) min/max/last = %s/%s/%s | world update median %s ms, p99 %s, max %s | loop period median %s ms, p99 %s | late (>110 ms) %s of %s | connections most at once %s, refused %s | server-log Exception lines %s, ServerFull %s | peak RSS %s GB | results written %s\n' \
            "$n" "$(port_of "$n")" "$pmin" "$(val "$R" server_players_measured_max)" "$(val "$R" server_players_measured_last)" \
            "$(ms "$(val "$R" server_update_median_us)")" "$(ms "$(val "$R" server_update_p99_us)")" "$(ms "$(val "$R" server_update_max_us)")" \
            "$(ms "$(val "$R" server_period_median_us)")" "$(ms "$(val "$R" server_period_p99_us)")" \
            "$(val "$R" server_ticks_late_over_110ms)" "$(val "$R" server_ticks_measured)" \
            "$(val "$R" conn_max_in_use)" "$(val "$R" conn_refused)" "${exc:-0}" "${full:-0}" \
            "$(awk -v k="${PEAK_KB[$n]}" 'BEGIN{printf "%.1f", k * 1024 / 1e9}')" "$(TZ=UTC stat -f '%Sm' -t '%H:%M:%SZ' "$R")"
        [ "${pmin:-0}" -ge "$M" ] || INVALID="$INVALID server $n had ${pmin:-?} of $M players at some measured tick;"
    done
    if [ "$DIRECT" = 0 ]; then
        echo "LAYERS | front door, last report: ${DOOR_LAST:-none}"
        read -r dcpu drss dtime <<< "${DOOR_PS:-- - -}"
        echo "LAYERS | front door process at the end: CPU time $dtime over $DOOR_ETIME (ps %cpu now $dcpu) | RSS ${drss} KiB | threads $DOOR_THREADS_NOW | per-15-s samples in $L/ps.txt"
    fi
    echo "LAYERS | load client, last report: ${CLIENT_LAST:-none}"
    echo "LAYERS | total: players in the servers' worlds (sum of each server's minimum) $sum_players of $CLIENTS | peak RSS of all this run's processes $(awk -v k="$PEAK_TOTAL_KB" 'BEGIN{printf "%.1f", k * 1024 / 1e9}') GB"
    if [ -n "$INVALID$ABORT" ]; then echo "LAYERS | INVALID:$INVALID ${ABORT}"; else echo "LAYERS | VALID: every server held all its players over its measured ticks"; fi
} | tee "$REPORT"
echo "[layers] report: $REPORT"
grep -q 'LAYERS | VALID' "$REPORT" || exit 3
