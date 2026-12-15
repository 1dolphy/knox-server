#!/bin/bash
# engine_ferric.sh — Boot Project Zomboid 42.22.2's REAL headless GameServer in a
# private sandbox with libferric.dylib + libknox_ferric.dylib taking over libPZPopMan.
#
# Safety & Coexistence Guarantees:
#   - Acquires ~/knox-acoustics-rebuild/verify/sandbox/.server-lock before starting
#     GameServer so we never collide with concurrent engine measurements on this host.
#   - Uses private UDP ports 27421/27422 (disjoint from 26261..26282).
#   - Redirects -Duser.home to ./sandbox/home; deletes temporary Saves/db/Logs on exit.
#   - Kills ONLY the exact $SERVER_PID we spawned (never pkill/killall).
#   - Verifies ~/Zomboid, ~/.zombie_buddy, and the Steam game folder are untouched.

set -euo pipefail
cd "$(dirname "$0")"
ROOT="$PWD"

REF_REPO="${KNOX_REF_REPO:-$HOME/knox-acoustics-rebuild}"
GAME="${KNOX_GAME_CONTENTS:-$HOME/Library/Application Support/Steam/steamapps/common/ProjectZomboid/Project Zomboid.app/Contents}"
JRE="$GAME/PlugIns/jre-aarch64/Contents/Home"
AGENT="$REF_REPO/ferric/target/release/libferric.dylib"
FERRIC_CLI="$REF_REPO/ferric/target/release/ferric"
MOD_DYLIB="$ROOT/target/release/libknox_ferric.dylib"
WORLD_BIN="$ROOT/target/world.bin"

SB="$ROOT/sandbox"
HOMEDIR="$SB/home"
RES="$SB/results"
MODS="$SB/mods"
SERVER_NAME="knoxserverprobe"
PORT=27421
WARMUP="${KNOX_FERRIC_WARMUP:-20}"
TICKS="${KNOX_FERRIC_TICKS:-80}"
TIMEOUT="${KNOX_FERRIC_TIMEOUT:-300}"

fail() { printf '\nKNOX FERRIC ENGINE FAILED: %s\n' "$*" >&2; exit 1; }

for req in "$GAME/Java/projectzomboid.jar" "$JRE/bin/java" "$AGENT" "$FERRIC_CLI" "$MOD_DYLIB"; do
    [ -e "$req" ] || fail "missing required artifact: $req"
done

case "$SB" in "$ROOT"/sandbox) ;; *) fail "sandbox path must stay inside $ROOT/sandbox" ;; esac

meta() { if [ -e "$1" ]; then stat -f '%m' "$1"; else echo absent; fi; }
REAL_ZOMBOID_BEFORE=$(meta "$HOME/Zomboid")
REAL_ZB_BEFORE=$(meta "$HOME/.zombie_buddy")

mkdir -p "$HOMEDIR/Zomboid/Server" "$RES" "$MODS" "$SB/tmp"
cp "$MOD_DYLIB" "$MODS/libknox_ferric.dylib"
"$FERRIC_CLI" hash "$MODS/libknox_ferric.dylib" > "$SB/mods.allow"

cat > "$HOMEDIR/Zomboid/Server/$SERVER_NAME.ini" <<INI
Public=false
Open=false
UPnP=false
PauseEmpty=false
SteamVAC=false
Mods=
WorkshopItems=
Map=Muldraugh, KY
DefaultPort=$PORT
UDPPort=$((PORT + 1))
RCONPort=0
RCONPassword=
MaxPlayers=1
INI

SERVER_PID=""
LOCK_DIR="$REF_REPO/verify/sandbox/.server-lock"
LOCK_HELD=""
# The board's purpose file, written while the lock is held (the shared rule; "check": not a timing run).
PURPOSE_FILE="${KNOX_ENGINE_PURPOSE_FILE:-$HOME/Library/Application Support/Claude/side-session-notes/local_2df90d98-e4b5-4dc3-be2a-d3c033f4b20e/server-lock-purpose.txt}"

cleanup() {
    if [ -n "$SERVER_PID" ] && kill -0 "$SERVER_PID" 2>/dev/null; then
        kill -9 "$SERVER_PID" 2>/dev/null || true
    fi
    rm -rf "$HOMEDIR/Zomboid/Saves" "$HOMEDIR/Zomboid/db" "$HOMEDIR/Zomboid/Logs"
    if [ -n "$LOCK_HELD" ]; then
        rm -f "$PURPOSE_FILE"
        rmdir "$LOCK_DIR" 2>/dev/null || true
        LOCK_HELD=""
    fi
}
trap cleanup EXIT
trap 'exit 130' INT TERM HUP

if [ -d "$(dirname "$LOCK_DIR")" ]; then
    . "$ROOT/lock_fair.sh"   # decision 37: this waiter is listed, and the poll is 1 s
    knox_waiter_on "engine_ferric.sh ${KNOX_ENGINE_PURPOSE:-ferric takeover}"
    waited=0
    until mkdir "$LOCK_DIR" 2>/dev/null; do
        [ $waited -lt 2400 ] || { knox_waiter_off; fail "timed out waiting 40m for $LOCK_DIR"; }
        [ $waited -gt 0 ] || echo "[engine_ferric] waiting for shared server lock ($LOCK_DIR) ..."
        sleep 1
        waited=$((waited + 1))
    done
    knox_waiter_off
    LOCK_HELD=1
    [ ! -d "$(dirname "$PURPOSE_FILE")" ] || printf 'check %s %s engine_ferric.sh %s\n' "$$" "$(date -u +%H:%M:%SZ)" "${KNOX_ENGINE_PURPOSE:-ferric takeover}" > "$PURPOSE_FILE"
fi

LOG="$RES/server.log"
FLOG="$RES/ferric.log"
RESULTS="$RES/knox_ferric.results"
STAMP="$RES/run.stamp"
rm -f "$LOG" "$FLOG" "$RESULTS" "$STAMP"
rm -rf "$HOMEDIR/Zomboid/Saves" "$HOMEDIR/Zomboid/db"
touch "$STAMP"

WORLD_ENV=""
[ -f "$WORLD_BIN" ] && WORLD_ENV="$WORLD_BIN"

(
    cd "$GAME/Java" && \
    TMPDIR="$SB/tmp" \
    KNOX_FERRIC_RESULTS="$RESULTS" \
    KNOX_FERRIC_WARMUP="$WARMUP" \
    KNOX_FERRIC_TICKS="$TICKS" \
    KNOX_FERRIC_ZOMBIES="250000" \
    KNOX_FERRIC_PLAYERS="32" \
    KNOX_FERRIC_SIM="1" \
    KNOX_FERRIC_TAKEOVER="1" \
    KNOX_FERRIC_WORLD="$WORLD_ENV" \
    exec "$JRE/bin/java" \
        -Duser.home="$HOMEDIR" \
        -Djava.awt.headless=true \
        -Djava.library.path=. \
        --enable-native-access=ALL-UNNAMED \
        --add-exports=java.base/jdk.internal.misc=ALL-UNNAMED \
        -Dzomboid.steam=0 -Dzomboid.znetlog=1 \
        -Xmx3072m -XX:+UseZGC \
        "-agentpath:$AGENT=mods=$MODS,allow=$SB/mods.allow,log=$FLOG" \
        -classpath .:projectzomboid.jar \
        zombie.network.GameServer -servername "$SERVER_NAME" -adminpassword "knoxprobe$$"
) > "$LOG" 2>&1 &
SERVER_PID=$!

elapsed=0
while [ $elapsed -lt "$TIMEOUT" ]; do
    kill -0 "$SERVER_PID" 2>/dev/null || break
    [ -s "$RESULTS" ] && break
    sleep 1
    elapsed=$((elapsed + 1))
done

alive=no
kill -0 "$SERVER_PID" 2>/dev/null && alive=yes

kill "$SERVER_PID" 2>/dev/null || true
w=0
while kill -0 "$SERVER_PID" 2>/dev/null && [ $w -lt 20 ]; do
    sleep 1
    w=$((w + 1))
done
kill -9 "$SERVER_PID" 2>/dev/null || true
wait "$SERVER_PID" 2>/dev/null || true
SERVER_PID=""

rm -rf "$HOMEDIR/Zomboid/Saves" "$HOMEDIR/Zomboid/db"

[ "$alive" = yes ] || { tail -30 "$LOG" >&2; fail "GameServer exited prematurely"; }
[ -s "$RESULTS" ] || { tail -30 "$LOG" >&2; [ -f "$FLOG" ] && tail -20 "$FLOG" >&2; fail "no telemetry written after ${elapsed}s"; }

touched=$(find "$GAME" -newer "$STAMP" 2>/dev/null | head -5)
[ -z "$touched" ] || fail "files in Steam game folder changed during run: $touched"
[ "$(meta "$HOME/Zomboid")" = "$REAL_ZOMBOID_BEFORE" ] || fail "~/Zomboid mtime changed!"
[ "$(meta "$HOME/.zombie_buddy")" = "$REAL_ZB_BEFORE" ] || fail "~/.zombie_buddy mtime changed!"

if grep -q 'ERROR\|WARN' "$FLOG"; then
    cat "$FLOG" >&2
    fail "errors or warnings reported in ferric.log"
fi

val() { sed -n "s/^$2=//p" "$1"; }
AUDIT_OK=$(val "$RESULTS" knox_audit_ok)
POP_INIT=$(val "$RESULTS" popman_init)
POP_SKIP=$(val "$RESULTS" popman_skipped)
ALLOC_DELTA=$(val "$RESULTS" ferric_agent_alloc_delta)
STEP_MED=$(val "$RESULTS" knox_step_median_us)
STEP_P99=$(val "$RESULTS" knox_step_p99_us)
PRE_CNT=$(val "$RESULTS" pre_ticks)
POST_CNT=$(val "$RESULTS" post_ticks)

[ "$AUDIT_OK" = "1" ] || fail "KnoxSim audit failed inside GameServer ($AUDIT_OK)"
[ "${POP_INIT:-0}" -ge 1 ] || fail "ZombiePopulationManager.n_init never fired"
[ "${POP_SKIP:-0}" -ge 1 ] || fail "ZombiePopulationManager.n_updateMain takeover never fired"
[ "${ALLOC_DELTA:-1}" = "0" ] || fail "ferric agent allocated $ALLOC_DELTA times after warmup"

printf 'FERRIC ENGINE OK | PZ 42.22.2 GameServer | pre=%s post=%s popman_skipped=%s | KnoxSim 250k zombies step median=%s us p99=%s us | audit_ok=%s alloc_delta=%s\n' \
    "$PRE_CNT" "$POST_CNT" "$POP_SKIP" "$STEP_MED" "$STEP_P99" "$AUDIT_OK" "$ALLOC_DELTA"
